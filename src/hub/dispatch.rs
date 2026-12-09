//! The one request dispatcher (DESIGN 8, 9.1): every method declares the authority it needs and
//! whether it mutates; mutating calls may carry a caller request ID for dedupe.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::Hub;
use crate::jobs::JobsError;
use crate::proto::{
    self, EventBodyParams, Events, EventsParams, Incoming, JobList, JobParams, Mutation, PrList,
    Response, StatusArea, StatusParams, TargetParams, TextPage, WorkerList, code, method,
};
use crate::sys::ErrorClass;

/// Who is calling (DESIGN 8, 9.1). A control connection is the owner unless its process is, or
/// descends from, the OMP process of a session the hub runs: then it has that session's role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Authority {
    Owner,
    /// A process of the lead's session.
    Lead,
    /// A process of a lane's session, with the lane's key.
    Lane(String),
    /// A process that carries a session's launch token but whose session the hub cannot place
    /// (its ancestry is unknown or leads to no session): it is never the owner.
    Unplaced,
}

impl Authority {
    /// The role's name in `whoami` and refusals.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Lead => "lead",
            Self::Lane(_) => "lane",
            Self::Unplaced => "unplaced",
        }
    }
}

/// What a method needs from its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Needs {
    /// `Owner` only: the method changes, sends, answers or authorises something.
    Owner,
    /// `Owner`, `Lead`, `Lane` or `Unplaced`: the method only reads.
    Any,
}

struct Method {
    name: &'static str,
    needs: Needs,
    mutating: bool,
}

const METHODS: &[Method] = &[
    Method {
        name: method::STATUS,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::EVENTS_SINCE,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::EVENTS_BODY,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::JOB_RUN,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::JOB_ENABLE,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::JOB_DISABLE,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::CONFIG_RELOAD,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::HEALTH,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::PR_FOLLOW,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::PR_UNFOLLOW,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::PR_LIST,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::LEAD_START,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::LEAD_STOP,
        needs: Needs::Owner,
        mutating: true,
    },
    // Its `request_id` is the receipt key with its own digest rule (HOST req. 57), not the
    // dispatcher's reply dedupe.
    Method {
        name: method::LEAD_SEND,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::LEAD_RECEIPT,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::LEAD_INBOX,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::LEAD_INTERRUPT,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::LEAD_MODEL,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::LEAD_ACCEPT_MODEL,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::LEAD_ANSWER,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::LEAD_EVENTS,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::DISCORD_RESET,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::TELEGRAM_RESET,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::SLACK_RESET,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::SLACK_UPLOAD,
        needs: Needs::Owner,
        mutating: true,
    },
    // The hold is lifted only by the owner (VOICE req. 83).
    Method {
        name: method::VOICE_RESTART,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::VOICE_REPLY,
        needs: Needs::Owner,
        mutating: true,
    },
    // A lane open's `request_id` is the lane's own dedupe with its digest rule (LANE req. 10), not
    // the dispatcher's reply dedupe, which would answer other inputs with the earlier reply.
    Method {
        name: method::LANE,
        needs: Needs::Owner,
        mutating: false,
    },
    // The orderly stop the restart option asks for (IR req. 33): refused while a session works.
    Method {
        name: method::HUB_STOP,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::WHOAMI,
        needs: Needs::Any,
        mutating: false,
    },
    Method {
        name: method::WORKER_DOCTOR,
        needs: Needs::Owner,
        mutating: false,
    },
    Method {
        name: method::WORKER_REMOVE,
        needs: Needs::Owner,
        mutating: true,
    },
    Method {
        name: method::WORKER_UPDATE,
        needs: Needs::Owner,
        mutating: true,
    },
];

/// Replies of recent mutating calls, by (method, caller request ID).
pub(crate) struct Dedupe(Mutex<VecDeque<(String, String, Response)>>);

const DEDUPE_KEEP: usize = 256;

impl Dedupe {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    fn get(&self, method: &str, request: &str) -> Option<Response> {
        let seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        seen.iter()
            .find(|(m, r, _)| m == method && r == request)
            .map(|(_, _, reply)| reply.clone())
    }

    fn put(&self, method: &str, request: &str, reply: &Response) {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= DEDUPE_KEEP {
            seen.pop_front();
        }
        seen.push_back((method.to_string(), request.to_string(), reply.clone()));
    }
}

/// An error on its way to the wire.
struct Failure {
    code: &'static str,
    message: String,
}

impl From<JobsError> for Failure {
    fn from(e: JobsError) -> Self {
        let code = match &e {
            JobsError::NotFound(_) => code::NOT_FOUND,
            JobsError::Busy(_) => code::BUSY,
            JobsError::Refused(_) => code::REFUSED,
            JobsError::Store(_) | JobsError::Fs(_) | JobsError::Stopped => e.class().as_str(),
        };
        Self {
            code,
            message: e.to_string(),
        }
    }
}

impl From<crate::store::StoreError> for Failure {
    fn from(e: crate::store::StoreError) -> Self {
        Self {
            code: e.class().as_str(),
            message: e.to_string(),
        }
    }
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Failure> {
    let value = if value.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        value
    };
    serde_json::from_value(value).map_err(|e| Failure {
        code: code::BAD_REQUEST,
        message: e.to_string(),
    })
}

fn ok<T: Serialize>(value: &T) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|e| Failure {
        code: code::INTERNAL,
        message: e.to_string(),
    })
}

/// Answers one request.
pub(crate) async fn dispatch(hub: &Hub, request: Incoming, caller: Authority) -> Response {
    let Incoming {
        id,
        method: name,
        params: raw,
        ..
    } = request;
    let Some(spec) = METHODS.iter().find(|m| m.name == name) else {
        return Response::err(id, code::UNKNOWN_METHOD, format!("unknown method '{name}'"));
    };
    if spec.needs == Needs::Owner && caller != Authority::Owner {
        return Response::err(
            id,
            ErrorClass::Rejected.as_str(),
            format!(
                "{name} is the owner's alone; this caller runs inside a Cataly session ({}) and \
                 cannot act with the owner's authority",
                match caller {
                    Authority::Owner => "owner",
                    Authority::Lead => "Cataly",
                    Authority::Lane(_) => "work session",
                    Authority::Unplaced => "unplaced",
                }
            ),
        );
    }
    if spec.name == method::WHOAMI {
        let lane = match &caller {
            Authority::Lane(key) => Some(key.clone()),
            _ => None,
        };
        return Response::ok(
            id,
            serde_json::json!({ "role": caller.name(), "lane": lane }),
        );
    }
    let request_id = spec
        .mutating
        .then(|| {
            raw.get("request_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten();
    if let Some(rid) = &request_id
        && let Some(mut earlier) = hub.dedupe.get(spec.name, rid)
    {
        earlier.id = id;
        return earlier;
    }
    let reply = match handle(hub, spec.name, raw, &caller).await {
        Ok(value) => Response::ok(id, value),
        Err(f) => Response::err(id, f.code, f.message),
    };
    if let Some(rid) = &request_id {
        hub.dedupe.put(spec.name, rid, &reply);
    }
    reply
}

async fn handle(hub: &Hub, name: &str, raw: Value, caller: &Authority) -> Result<Value, Failure> {
    match name {
        method::STATUS => status(hub, params(raw)?, caller).await,
        method::LANE => hub
            .lanes
            .call(crate::lanes::Caller::Owner, &raw)
            .await
            .map_err(refused),
        method::EVENTS_SINCE => events_since(&hub.store, params(raw)?).await,
        method::EVENTS_BODY => ok(&event_body(&hub.store, params(raw)?).await?),
        method::JOB_RUN => {
            let p: JobParams = params(raw)?;
            ok(&Events {
                events: hub.jobs.run_once(&p.name).await?,
                more: None,
            })
        }
        method::JOB_ENABLE => {
            let p: JobParams = params(raw)?;
            hub.jobs.resume(&p.name, p.ack).await?;
            Ok(Value::Object(serde_json::Map::new()))
        }
        method::JOB_DISABLE => {
            let p: JobParams = params(raw)?;
            hub.jobs.hold(&p.name).await?;
            Ok(Value::Object(serde_json::Map::new()))
        }
        method::CONFIG_RELOAD => {
            let _: Mutation = params(raw)?;
            let jobs = hub.jobs.reload().await.map_err(|message| Failure {
                code: code::REFUSED,
                message,
            })?;
            hub.setup_completion().await;
            ok(&proto::Reloaded { jobs })
        }
        method::HEALTH => health(hub).await,
        method::PR_FOLLOW | method::PR_UNFOLLOW => {
            let p: TargetParams = params(raw)?;
            let target = p.target.unwrap_or_default();
            let pr = if name == method::PR_FOLLOW {
                let (lane, thread) = (p.lane.as_deref(), p.thread.as_deref());
                hub.jobs
                    .pr_follow(&target, p.job.as_deref(), lane, thread)
                    .await?
            } else {
                hub.jobs.pr_unfollow(&target, p.job.as_deref()).await?
            };
            ok(&serde_json::json!({ "pr": pr }))
        }
        method::PR_LIST => ok(&PrList {
            prs: hub.jobs.pr_list().await?,
        }),
        chat if chat.starts_with("lead.") => lead_method(hub, chat, raw).await,
        relay
            if relay.starts_with("discord.")
                || relay.starts_with("telegram.")
                || relay.starts_with("slack.") =>
        {
            relay_method(hub, relay, raw).await
        }
        // The stop begins once this acceptance is written (`socket::connection`); the answer says
        // how long a voice call may keep the hub winding down.
        method::HUB_STOP => hub
            .may_stop()
            .map_err(refused)
            .and_then(|()| ok(&hub.stopping())),
        voice if voice.starts_with("voice.") => voice_method(hub, voice, raw).await,
        worker if worker.starts_with("worker.") => worker_method(hub, worker, raw).await,
        _ => Err(Failure {
            code: code::UNKNOWN_METHOD,
            message: format!("unknown method '{name}'"),
        }),
    }
}

async fn status(hub: &Hub, p: StatusParams, caller: &Authority) -> Result<Value, Failure> {
    if (p.key.is_some() || p.all || p.dialog.is_some() || p.offset != 0 || p.revision.is_some())
        && p.area != StatusArea::Lanes
    {
        return Err(Failure {
            code: code::BAD_REQUEST,
            message: "only work status takes key, all, dialog, offset or revision".into(),
        });
    }
    if (p.dialog.is_some() && (p.key.is_none() || p.all))
        || (p.dialog.is_none() && (p.offset != 0 || p.revision.is_some()))
    {
        return Err(Failure {
            code: code::BAD_REQUEST,
            message:
                "dialog lookup requires one work-session key, without all; continuation requires dialog"
                    .into(),
        });
    }
    match p.area {
        StatusArea::Hub => ok(&hub.status(p.summary).await?),
        StatusArea::Lead => lead_status(hub).await,
        StatusArea::Lanes => {
            if *caller != Authority::Owner {
                return Err(Failure {
                    code: ErrorClass::Rejected.as_str(),
                    message: "work status is the owner's alone on the control socket".into(),
                });
            }
            if let (Some(key), Some(dialog)) = (p.key.as_deref(), p.dialog.as_deref()) {
                let body = hub.lanes.dialog(key, dialog).map_err(refused)?;
                return ok(&text_page(&body, p.offset, p.revision.as_deref())?);
            }
            hub.lanes
                .status(p.key.as_deref(), p.all)
                .await
                .map_err(refused)
        }
        StatusArea::Discord => relay_status(hub, "discord", &hub.discord).await,
        StatusArea::Telegram => relay_status(hub, "telegram", &hub.telegram).await,
        StatusArea::Slack => relay_status(hub, "slack", &hub.slack).await,
        StatusArea::Voice => voice_method(hub, method::VOICE_STATUS, Value::Null).await,
        StatusArea::Workers => ok(&WorkerList {
            workers: hub.workers.list(),
        }),
        StatusArea::Jobs => ok(&JobList {
            jobs: hub.jobs.list().await?,
        }),
        StatusArea::Stats => ok(&hub.stats().await),
    }
}

/// Count JSON bytes, including escaping, without allocating a second copy of each event.
struct JsonSize(usize);

impl std::io::Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Leave room for the response envelope (including a full-width request ID) and newline.
const EVENTS_BYTES: usize = proto::MAX_LINE - 1024;

async fn events_since(store: &crate::store::Store, p: EventsParams) -> Result<Value, Failure> {
    let latest = p.after.is_none() && p.since_ms.is_none();
    let limit = p.limit.unwrap_or(20).clamp(1, 1000);
    let mut events = store
        .read(move |r| match (p.after, p.since_ms) {
            (Some(after), _) => r.events_after(after, limit),
            (None, Some(since)) => r.events_since(since, limit),
            (None, None) => r.events_latest(limit),
        })
        .await?;
    let mut size = JsonSize(0);
    let mut keep = 0;
    let mut candidates = events.iter();
    while let Some(event) = if latest {
        candidates.next_back()
    } else {
        candidates.next()
    } {
        serde_json::to_writer(&mut size, event).map_err(|e| Failure {
            code: code::INTERNAL,
            message: e.to_string(),
        })?;
        size.0 += 1; // Array separator; the envelope's brackets are in the headroom.
        if size.0 > EVENTS_BYTES {
            break;
        }
        keep += 1;
    }
    let more = if keep == events.len() {
        None
    } else if latest {
        // Preserve the newest events; the cursor replays the selected range from its old end.
        let after = events.first().map(|e| e.id - 1);
        events.drain(..events.len() - keep);
        after
    } else {
        events.truncate(keep);
        events.last().map(|e| e.id)
    };
    ok(&Events { events, more })
}

/// Six JSON bytes per source byte in the worst case (an escaped ASCII control character).
const BODY_PAGE: usize = EVENTS_BYTES / 6;

async fn event_body(store: &crate::store::Store, p: EventBodyParams) -> Result<TextPage, Failure> {
    let event = store
        .read(move |r| r.event(p.id))
        .await?
        .ok_or_else(|| Failure {
            code: code::NOT_FOUND,
            message: format!("no event with ID {}", p.id),
        })?;
    let body = crate::jobs::event::submitted_proof(&event)
        .or(event.body)
        .ok_or_else(|| Failure {
            code: code::NOT_FOUND,
            message: format!("event {} has no stored body", p.id),
        })?;
    text_page(&body, p.offset, p.revision.as_deref())
}

fn text_page(body: &str, offset: usize, expected: Option<&str>) -> Result<TextPage, Failure> {
    if offset != 0 && expected.is_none() {
        return Err(Failure {
            code: code::BAD_REQUEST,
            message: "a text continuation requires its first page's revision".into(),
        });
    }
    let revision =
        crate::sys::hex(ring::digest::digest(&ring::digest::SHA256, body.as_bytes()).as_ref());
    if expected.is_some_and(|expected| expected != revision) {
        return Err(Failure {
            code: code::REFUSED,
            message: "text changed during the read; start again".into(),
        });
    }
    let remaining = body.get(offset..).ok_or_else(|| Failure {
        code: code::BAD_REQUEST,
        message: format!("text offset {offset} is not at a boundary in the body"),
    })?;
    let end = remaining.floor_char_boundary(BODY_PAGE);
    Ok(TextPage {
        text: remaining[..end].to_string(),
        revision,
        next: (end < remaining.len()).then_some(offset + end),
    })
}

/// `worker.doctor`, `worker.remove` and `worker.update`.
async fn worker_method(hub: &Hub, name: &str, raw: Value) -> Result<Value, Failure> {
    let worker = raw.get("name").and_then(Value::as_str).map(str::to_string);
    match name {
        method::WORKER_DOCTOR => {
            let names: Vec<String> = match worker {
                Some(n) => vec![n],
                None => hub.config().workers.keys().cloned().collect(),
            };
            let mut out = serde_json::Map::new();
            for n in names {
                let checks = hub.workers.doctor(&n).await.map_err(refused)?;
                out.insert(n, serde_json::to_value(checks).unwrap_or_default());
            }
            Ok(serde_json::json!({ "workers": out }))
        }
        method::WORKER_REMOVE => {
            let n = worker.ok_or_else(|| refused("worker.remove needs a name".into()))?;
            let todo = hub
                .workers
                .remove(&n, &hub.paths.config_file)
                .await
                .map_err(refused)?;
            let jobs = hub.jobs.reload().await.map_err(refused)?;
            ok(&serde_json::json!({ "removed": n, "todo": todo, "jobs": jobs }))
        }
        method::WORKER_UPDATE => {
            let tag = match crate::worker::link::hub_tag() {
                Ok(tag) => tag,
                Err(note) => return Ok(serde_json::json!({ "skipped": note })),
            };
            let names: Vec<String> = match worker {
                Some(n) if hub.config().workers.contains_key(&n) => vec![n],
                Some(n) => return Err(refused(format!("no worker named {n}"))),
                None => hub.config().workers.keys().cloned().collect(),
            };
            // Each worker goes on in the background; the answer waits for them a bounded time.
            let mut pass = hub.workers.update_each(names, tag);
            let _ =
                tokio::time::timeout(crate::worker::link::UPDATE_WAIT, pass.wait_for(|p| p.done))
                    .await;
            let pass = pass.borrow().clone();
            ok(&pass)
        }
        _ => Err(Failure {
            code: code::UNKNOWN_METHOD,
            message: format!("unknown method '{name}'"),
        }),
    }
}

#[cfg(feature = "voice")]
async fn voice_method(hub: &Hub, name: &str, raw: Value) -> Result<Value, Failure> {
    hub.voice.call_method(name, raw).await.map_err(refused)
}

/// A build without voice answers status with why voice is off and refuses the rest.
#[cfg(not(feature = "voice"))]
#[allow(clippy::unused_async)]
async fn voice_method(hub: &Hub, name: &str, _raw: Value) -> Result<Value, Failure> {
    let config = hub.config();
    let reason = config.voice.refusal().unwrap_or_else(|| {
        "this build has no voice support (build with the `voice` feature)".into()
    });
    if name == method::VOICE_STATUS {
        return ok(&serde_json::json!({ "state": "off", "reason": reason }));
    }
    Err(refused(format!("voice is off: {reason}")))
}

fn refused(message: String) -> Failure {
    let code = if message.starts_with("busy") {
        code::BUSY
    } else {
        code::REFUSED
    };
    Failure { code, message }
}

async fn lead_status(hub: &Hub) -> Result<Value, Failure> {
    let view = hub.lead.view().await;
    let mut value = ok(&view)?;
    let bridge = view
        .session
        .as_ref()
        .map_or_default(|s| hub.links.view(&s.handle));
    if let Value::Object(map) = &mut value {
        map.insert("bridge".into(), ok(&bridge)?);
        let reports = view
            .session
            .as_ref()
            .map_or_else(Vec::new, |s| hub.links.tool_reports(Some(&s.handle)));
        map.insert("tools".into(), ok(&reports)?);
    }
    Ok(value)
}

/// The `lead.*` methods (COORD-01, COORD-13, COORD-18, HOST-14, HOST-17, HOST-18).
async fn lead_method(hub: &Hub, name: &str, raw: Value) -> Result<Value, Failure> {
    let p: proto::LeadParams = params(raw)?;
    let lead = &hub.lead;
    let done = || Ok(Value::Object(serde_json::Map::new()));
    match name {
        method::LEAD_START => ok(&lead.start(p.fresh).await.map_err(refused)?),
        method::LEAD_STOP => ok(&lead.stop(p.force).await.map_err(refused)?),
        method::LEAD_SEND => {
            let request = crate::host::inbox::Message {
                sender: "owner".into(),
                text: p.text.unwrap_or_default(),
                urgent: !p.quiet,
                owner: true,
                identity: None,
                request_id: p.request_id,
            };
            ok(&lead.deliver(request).await.map_err(refused)?)
        }
        method::LEAD_RECEIPT => {
            let rid = p.request_id.unwrap_or_default();
            match lead.receipt(&rid).await.map_err(refused)? {
                Some(receipt) => ok(&receipt),
                None => Err(Failure {
                    code: code::NOT_FOUND,
                    message: format!("no receipt for request ID '{rid}'"),
                }),
            }
        }
        method::LEAD_INBOX => ok(&lead.inbox().await.map_err(refused)?),
        method::LEAD_INTERRUPT => ok(&lead.interrupt().await.map_err(refused)?),
        method::LEAD_MODEL => ok(&lead
            .set_model(p.model.as_deref().unwrap_or_default())
            .await
            .map_err(refused)?),
        method::LEAD_ACCEPT_MODEL => {
            lead.accept_model().await.map_err(refused)?;
            done()
        }
        method::LEAD_ANSWER => {
            let answer = p.answer.unwrap_or(Value::Null);
            lead.answer(p.dialog.as_deref().unwrap_or_default(), &answer)
                .await
                .map_err(refused)?;
            done()
        }
        method::LEAD_EVENTS => ok(&lead.events(p.after.unwrap_or(0)).map_err(refused)?),
        _ => Err(Failure {
            code: code::UNKNOWN_METHOD,
            message: format!("unknown method '{name}'"),
        }),
    }
}

/// The relay reset of intake state bound to another account or owner, and `slack.upload`.
async fn relay_method(hub: &Hub, name: &str, raw: Value) -> Result<Value, Failure> {
    use crate::store::relay::RelayWrite;
    let p = params(raw)?;
    let (relay, shared) = match name {
        method::DISCORD_RESET => ("discord", &hub.discord),
        method::TELEGRAM_RESET => ("telegram", &hub.telegram),
        method::SLACK_RESET => ("slack", &hub.slack),
        method::SLACK_UPLOAD => return slack_upload(hub, p).await,
        _ => {
            return Err(Failure {
                code: code::UNKNOWN_METHOD,
                message: format!("unknown method '{name}'"),
            });
        }
    };
    let store_failure = |e: crate::store::StoreError| Failure {
        code: code::INTERNAL,
        message: e.to_string(),
    };
    hub.store
        .relay(RelayWrite::Reset {
            relay: relay.into(),
        })
        .await
        .map_err(store_failure)?;
    shared.kick.notify_one();
    Ok(Value::Object(serde_json::Map::new()))
}

async fn relay_status(
    hub: &Hub,
    relay: &'static str,
    shared: &crate::relay::intake::Shared,
) -> Result<Value, Failure> {
    let since = crate::sys::now_ms() - crate::store::relay::OWED_WINDOW_MS;
    let (counts, positions, owed) = hub
        .store
        .read(move |s| {
            Ok((
                s.relay_counts(relay, since)?,
                s.positions(relay)?,
                s.owed(relay, since)?,
            ))
        })
        .await
        .map_err(|e| Failure {
            code: code::INTERNAL,
            message: e.to_string(),
        })?;
    let held: Vec<Value> = positions
        .iter()
        .filter_map(|p| {
            p.held
                .as_ref()
                .map(|why| serde_json::json!({"room": p.room, "reason": why}))
        })
        .collect();
    let rooms: Vec<Value> = positions
        .iter()
        .map(|p| serde_json::json!({"room": p.room, "position": p.position.to_string(), "parent": p.parent}))
        .collect();
    let open: Vec<_> = owed
        .into_iter()
        .filter(|o| o.settled_ms.is_none())
        .collect();
    let health = shared.health();
    let healthy = health.state == "connected" && health.caught_up && counts.queued == 0;
    let lag = shared
        .receive_lag
        .summary()
        .map(proto::LatencySummary::from);
    ok(&serde_json::json!({
        "health": health,
        "healthy": healthy,
        "counts": counts,
        "held": held,
        "rooms": rooms,
        "owed": open,
        "receive_lag": lag,
    }))
}

/// `slack.upload`: one file into a conversation (SLACK req. 47); its file ID.
async fn slack_upload(hub: &Hub, p: proto::DiscordParams) -> Result<Value, Failure> {
    let bad = |message: String| Failure {
        code: code::BAD_REQUEST,
        message,
    };
    let channel = p
        .channel
        .ok_or_else(|| bad("name the conversation".into()))?;
    let file = std::path::PathBuf::from(p.file.ok_or_else(|| bad("name the file".into()))?);
    if !file.is_absolute() {
        return Err(bad("the file path must be absolute".into()));
    }
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| bad("the path names no file".into()))?;
    let read = file.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        let size = std::fs::metadata(&read)?.len();
        if size > crate::relay::slack::UPLOAD_MAX {
            return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
        }
        std::fs::read(&read)
    })
    .await
    .map_err(|e| bad(e.to_string()))?
    .map_err(|e| bad(format!("{}: {}", file.display(), e.kind())))?;
    let config = hub.config();
    let api =
        crate::relay::slack::Api::from_config(&config, &hub.paths.config_file).map_err(bad)?;
    let id = crate::relay::slack::upload(
        &api,
        &hub.store,
        &channel,
        p.thread.as_deref(),
        &name,
        bytes,
    )
    .await
    .map_err(|e| Failure {
        code: code::INTERNAL,
        message: if e.uncertain {
            format!("the upload may or may not have been posted: {e}")
        } else {
            format!("not uploaded: {e}")
        },
    })?;
    ok(&serde_json::json!({ "file": id }))
}

/// `health`: the hub's checks, then the configured lead's line, then each worker PC older than
/// this hub (a warning when its lanes are held) or of unknown version.
async fn health(hub: &Hub) -> Result<Value, Failure> {
    use crate::worker::link::Standing;
    let mut checks = hub.jobs.health().await?;
    let config = hub.config();
    if config.lead.is_some() {
        let view = hub.lead.view().await;
        checks.push(crate::jobs::owner::health::lead_check(&view));
    }
    for view in hub.workers.list() {
        let Some((standing, note)) =
            view.standing_note(crate::sys::release::VERSION, config.hub.language)
        else {
            continue;
        };
        let level = match standing {
            Standing::Behind { held: true } => "warn",
            _ => "info",
        };
        checks.push(crate::jobs::owner::health::Check {
            name: format!("worker {}", view.name),
            level: level.into(),
            detail: note,
            next: None,
        });
    }
    let ignored = config.health.ignore.clone();
    let warn = checks
        .iter()
        .any(|c| c.level == "warn" && !ignored.contains(&c.name));
    ok(&proto::Health {
        checks,
        ignored,
        warn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{event, open_temp};

    async fn event_page(store: &crate::store::Store, params: EventsParams) -> Events {
        let value = events_since(store, params)
            .await
            .unwrap_or_else(|f| panic!("{}", f.message));
        let line = Response::ok(u64::MAX, value).to_line();
        assert!(
            line.len() <= proto::MAX_LINE,
            "reply line is {} bytes (limit {})",
            line.len(),
            proto::MAX_LINE
        );
        let response: Response = serde_json::from_str(&line).unwrap();
        serde_json::from_value(response.ok.unwrap()).unwrap()
    }

    async fn assert_latest_pages(
        store: &crate::store::Store,
        stored: &[crate::store::EventRecord],
    ) {
        for limit in [None, Some(19)] {
            let latest = event_page(
                store,
                EventsParams {
                    limit,
                    ..EventsParams::default()
                },
            )
            .await;
            assert!(latest.events.len() < stored.len());
            assert_eq!(
                latest.events.last().map(|e| e.id),
                stored.last().map(|e| e.id),
                "latest event was omitted"
            );
            assert!(
                latest
                    .events
                    .iter()
                    .eq(stored.iter().skip(stored.len() - latest.events.len())),
                "latest page must keep a newest suffix in ID order"
            );
            let selected = usize::from(limit.is_some());
            let after = stored.get(selected).unwrap().id - 1;
            assert_eq!(latest.more, Some(after));
            let omitted = event_page(
                store,
                EventsParams {
                    after: latest.more,
                    ..EventsParams::default()
                },
            )
            .await;
            assert_eq!(omitted.events.first(), stored.get(selected));
        }
        let one = event_page(
            store,
            EventsParams {
                limit: Some(1),
                ..EventsParams::default()
            },
        )
        .await;
        assert_eq!(one.events.len(), 1);
        assert_eq!(one.events.last(), stored.last());
        assert!(
            one.more.is_none(),
            "an uncut page must not advertise a byte cut"
        );
    }

    async fn assert_event_pages(tag: &str, body: &str) {
        let (store, writer, _dir) = open_temp(tag);
        let stored = store
            .append_events(
                (0..20)
                    .map(|_| {
                        let mut event = event("large", "run.done", &[]);
                        event.body = Some(body.to_string());
                        event
                    })
                    .collect(),
            )
            .await
            .unwrap();
        let expected: Vec<_> = stored.iter().map(|e| e.id).collect();
        assert_latest_pages(&store, &stored).await;
        for mut params in [
            EventsParams {
                after: Some(0),
                ..EventsParams::default()
            },
            EventsParams {
                since_ms: Some(1),
                ..EventsParams::default()
            },
            EventsParams {
                after: Some(0),
                limit: Some(1000),
                ..EventsParams::default()
            },
        ] {
            let mut seen = Vec::new();
            let mut pages = 0;
            loop {
                let page = event_page(&store, params.clone()).await;
                let Some(last) = page.events.last() else {
                    assert!(page.more.is_none());
                    break;
                };
                assert_eq!(
                    page.more,
                    (seen.len() + page.events.len() < expected.len()).then_some(last.id),
                    "a cut forward page must name its last ID as the continuation"
                );
                params.after = Some(last.id);
                pages += 1;
                for event in page.events {
                    assert_eq!(event.body.as_deref(), Some(body));
                    seen.push(event.id);
                }
                assert!(seen.len() <= expected.len(), "pagination repeated events");
            }
            assert!(pages > 1, "large events must use more than one reply");
            assert_eq!(seen, expected, "pagination lost or reordered events");
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn events_since_pages_large_bodies_below_line_limit() {
        assert_event_pages("events-large", &"x".repeat(60 * 1024)).await;
    }

    #[tokio::test]
    async fn events_since_pages_escaped_bodies_below_line_limit() {
        assert_event_pages("events-escaped", &"\0".repeat(60 * 1024)).await;
    }

    #[tokio::test]
    async fn event_body_does_not_substitute_a_newer_record_for_a_pruned_id() {
        let (store, writer, dir) = open_temp("event-body-exact");
        let mut older = event("old", "run.done", &[]);
        older.body = Some("older body".into());
        let mut newer = event("new", "run.done", &[]);
        newer.body = Some("newer body".into());
        let records = store.append_events(vec![older, newer]).await.unwrap();
        let id = records[0].id;
        rusqlite::Connection::open(dir.join("cataly.db"))
            .unwrap()
            .execute("DELETE FROM events WHERE id = ?1", [id])
            .unwrap();

        let missing = event_body(
            &store,
            EventBodyParams {
                id,
                offset: 0,
                revision: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code, code::NOT_FOUND);
        assert!(missing.message.contains(&id.to_string()));
        let found = event_body(
            &store,
            EventBodyParams {
                id: records[1].id,
                offset: 0,
                revision: None,
            },
        )
        .await
        .unwrap_or_else(|f| panic!("{}", f.message));
        assert_eq!(found.text, "newer body");
        assert_eq!(found.next, None);
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn event_body_pages_submitted_proof_without_cutting_utf8_or_exceeding_the_frame() {
        let (store, writer, _dir) = open_temp("event-body-pages");
        let proof = format!("{}한글\n最後", "\0".repeat(BODY_PAGE - 1));
        let mut submitted = event(
            "work",
            crate::jobs::event::EventKind::WorkSubmitted.name(),
            &[],
        );
        submitted.fields = Some(serde_json::json!({ "proof": proof }).to_string());
        submitted.body = Some("not the submitted proof".into());
        let records = store.append_events(vec![submitted]).await.unwrap();
        let id = records[0].id;

        let mut offset = 0;
        let mut received = String::new();
        let mut revision = None;
        loop {
            let page = event_body(
                &store,
                EventBodyParams {
                    id,
                    offset,
                    revision,
                },
            )
            .await
            .unwrap_or_else(|f| panic!("{}", f.message));
            let line = Response::ok(u64::MAX, serde_json::to_value(page).unwrap()).to_line();
            assert!(line.len() <= proto::MAX_LINE);
            let response: Response = serde_json::from_str(&line).unwrap();
            let page: TextPage = serde_json::from_value(response.ok.unwrap()).unwrap();
            received.push_str(&page.text);
            revision = Some(page.revision);
            let Some(next) = page.next else {
                break;
            };
            assert_eq!(next, received.len());
            assert!(next > offset && proof.is_char_boundary(next));
            offset = next;
        }
        assert!(offset > 0, "the proof must cross a frame boundary");
        assert_eq!(received, proof);
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn text_continuation_rejects_a_replaced_prompt_even_at_a_valid_offset() {
        let original = "a".repeat(BODY_PAGE + 7);
        let first = text_page(&original, 0, None).unwrap_or_else(|f| panic!("{}", f.message));
        let offset = first.next.unwrap();
        let missing = text_page(&original, offset, None).unwrap_err();
        assert_eq!(missing.code, code::BAD_REQUEST);
        let changed = "b".repeat(original.len());
        let replaced = text_page(&changed, offset, Some(&first.revision)).unwrap_err();
        assert_eq!(replaced.code, code::REFUSED);
        let rest = text_page(&original, offset, Some(&first.revision))
            .unwrap_or_else(|f| panic!("{}", f.message));
        assert_eq!(format!("{}{}", first.text, rest.text), original);
        assert_eq!(rest.next, None);
    }
}
