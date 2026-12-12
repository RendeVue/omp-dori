//! The hub side of the bridge link (DESIGN 3.5, 8; EXT req. 3-5, 10-18, 41): a control connection
//! whose first request is `bridge.hello` becomes a bridge connection. The hub assigns the role by
//! launch token, reconnect key or a known session identity; anything else is told `none` and
//! stays inert. Over an accepted connection the bridge sends events, tool calls and the stop
//! question; the hub sends heartbeats and answers. Headless sessions are never controlled from here.
//!
//! A worker carries its sessions' bridge connections as channels of its stream
//! (docs/design/workers.md 2.5). Such a channel speaks only the bridge, and its hello is accepted
//! only for a lane that runs on that worker: never the lead, never another worker's lane.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::socket::{Line, read_line};
use super::{Hub, shell_rule};
use crate::host::Role;
use crate::host::bridge::{Answer, Begun, Caller, Outcome};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::omp::tools::{LANE_BRIDGE, LANE_BRIDGE_LEGACY, LEAD_BRIDGE, LEAD_BRIDGE_LEGACY};
use crate::params as p;
use crate::proto::{Response, code};
use crate::store::Store;
use crate::store::lead::{LeadDone, LeadWrite, OwedOpen};
use crate::store::relay::OWED_WINDOW_MS;
use crate::sys::now_ms;

/// The bridge protocol this hub speaks (DESIGN 8 "Versioning").
pub(crate) const PROTOCOL: u64 = 1;
/// The first request of a bridge connection.
pub(crate) const HELLO: &str = "bridge.hello";
const HEARTBEAT: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_secs(45);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// The guidance appended to the lead's system prompt (EXT req. 36-37, OPC list).
pub(crate) const LEAD_GUIDANCE: &str = concat!(
    include_str!("../../assets/lead.md"),
    "\n\n",
    include_str!("../../assets/skills/superkit-lead/SKILL.md"),
);
/// Obligations listed in one stop notice (DISC-OUT req. 35).
const STOP_LIST: usize = 5;
/// What the lead sees when rule 0 refuses its shell command (DESIGN 9.2): what, why, what to say.
const LEAD_RULE_ZERO: &str = "No command ran: built-in shell rule 0 refuses `omp usage reset` and \
setting a reset option with `omp config set`, because they spend a saved usage reset and you never \
spend on your own. If a reset is needed, tell the owner why; it is used only on his word.";

/// What a session sees when its `bash` line runs its own tool by name (DESIGN 12.2 A13).
fn own_tool_in_shell(tool: &str) -> String {
    format!(
        "No command ran: {tool} is a tool, not a shell command. Call {tool} directly as a tool call, \
one op per call; its result needs no redirection, `head` or separators. This is not a blocker."
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Hello {
    ext: u64,
    token: Option<String>,
    #[serde(rename = "hello_id")]
    nonce: String,
    key: Option<String>,
    session: String,
    agent: String,
    marker: bool,
    /// Newer extensions can execute the renamed tools; older peers require their original names.
    renamed_tools: bool,
    /// Prompt hint from the launch environment. Tool authorization does not use it.
    managed_superkit: bool,
    /// A separate-realm subagent names its parent session (EXT req. 9).
    parent: String,
}

/// The guidance appended to a lane's system prompt (EXT req. 36-37, OPC lane part).
pub(crate) const LANE_GUIDANCE: &str = concat!(
    include_str!("../../assets/lane.md"),
    "\n\n",
    include_str!("../../assets/skills/superkit-work/SKILL.md"),
);
/// The guidance appended to a subagent's system prompt, lead's or lane's (EXT req. 36): what it
/// never does through any tool. Its parent's guidance never reaches it.
pub(crate) const SUB_GUIDANCE: &str = include_str!("../../assets/sub.md");
/// The lane's tool (EVR req. 1, 30; LANE req. 53, 61).
fn lane_tool(name: &str) -> Value {
    json!({
        "name": name,
        "legacy_name": LANE_BRIDGE_LEGACY,
        "label": "Cataly work session",
        "timeout_ms": 10_000,
        "description": "Report to Cataly from this work session. op report: text, needs? (owner or cataly), attach? (up to 10 files \
    from your working directory shown in your Discord thread with the post, images inline). \
    op submit: run the agreed proof, with optional shareable evidence. op worktree: path (a worktree you created).",
        "parameters": crate::params::parameters(crate::params::Tool::Lane),
    })
}

/// Who the hello is, if anyone: the session handle and role, and whether the hub launched it on a
/// new conversation. A reconnect, a resume and a resume by hand continue one.
async fn decide(
    hub: &Hub,
    hello: &Hello,
    raw: &Value,
    worker: Option<&str>,
) -> Result<(String, Role, bool), String> {
    if hello.ext != PROTOCOL {
        return Err(format!(
            "bridge protocol {} where this hub speaks {PROTOCOL}; install the matching bridge",
            hello.ext
        ));
    }
    if hello.agent == "sub" {
        // A worker takes its parent session's role for shell rules only (EXT req. 9).
        let parent = root_session(&hello.parent);
        if let Some(handle) = hub.lanes.handle_of_session(parent).await {
            return Ok((handle, Role::Lane, false));
        }
        return match hub.lead.snapshot() {
            Some(s) if !parent.is_empty() && s.session_id.as_deref() == Some(parent) => {
                Ok((s.handle.clone(), Role::Lead, false))
            }
            _ => Err("unknown parent".into()),
        };
    }
    if let Some(token) = hello.token.as_deref().filter(|t| !t.is_empty()) {
        return hub
            .links
            .redeem(token, &hello.session, &hello.nonce)
            .ok_or_else(|| "a used or unknown launch token".into());
    }
    if let Some(found) = hello.key.as_deref().and_then(|k| hub.links.by_key(k)) {
        return Ok((found.0, found.1, false));
    }
    // A resume by hand carries the marker; the hub decides by the session's identity (EXT-02).
    if hello.marker
        && let Some((handle, role)) = switched(hub, raw, worker).await
    {
        return Ok((handle, role, false));
    }
    Err("not a session of this hub".into())
}

/// A resume or tree move carries no authority from the previous conversation (EXT req. 8).
/// Match both the ID and transcript before forwarding the transition to the terminal port.
async fn switched(hub: &Hub, params: &Value, worker: Option<&str>) -> Option<(String, Role)> {
    let id = params.get("session")?.as_str()?;
    let raw_file = params.get("file")?.as_str()?;
    if id.is_empty() || raw_file.is_empty() {
        return None;
    }
    let session = id.to_string();
    let from = worker.map(str::to_owned);
    let local = worker.is_none();
    let file = if local {
        crate::sys::fs::canonical_file(std::path::Path::new(raw_file))
            .ok()?
            .into_os_string()
            .into_string()
            .ok()?
    } else {
        raw_file.to_string()
    };
    let (exact, moves) = hub
        .store
        .read(move |r| {
            let same_file = |stored: &str| {
                if local {
                    crate::sys::fs::canonical_file(std::path::Path::new(stored))
                        .is_ok_and(|path| path.to_str() == Some(file.as_str()))
                } else {
                    stored == file
                }
            };
            let mut moves = Vec::new();
            if local
                && let Some(row) = r.lead_target(None)?.row
                && row.session_id.as_deref() == Some(session.as_str())
                && let Some(previous) = row.session_file
            {
                let known = (row.handle, Role::Lead);
                if same_file(&previous) {
                    return Ok((Some(known), Vec::new()));
                }
                moves.push((known, previous));
            }
            for record in r.open_records_with_session(&session)? {
                let Ok(rec) = serde_json::from_str::<crate::lanes::record::Record>(&record) else {
                    continue;
                };
                if rec.worker.as_deref() == from.as_deref()
                    && rec.session_id.as_deref() == Some(session.as_str())
                    && let (Some(handle), Some(previous)) = (rec.handle, rec.session_file)
                {
                    let known = (handle, Role::Lane);
                    if same_file(&previous) {
                        return Ok((Some(known), Vec::new()));
                    }
                    moves.push((known, previous));
                }
            }
            Ok((None, moves))
        })
        .await
        .ok()?;
    if exact.is_some() {
        return exact;
    }
    // Read headers only after exact matching failed, and only on the session's own machine.
    for ((handle, role), previous) in moves {
        let path = worker.map_or_else(
            || raw_file.into(),
            |w| crate::worker::remote_path(w, raw_file).into(),
        );
        if let Ok(Some(file)) =
            crate::omp::transcript::verify_move(path, id.into(), previous.into()).await
            && continue_session(hub, &handle, role, &json!({"session":id, "file":file})).await
        {
            return Some((handle, role));
        }
    }
    None
}

/// A continuation is acknowledged only once its identity survives reconnects and restarts.
async fn continue_session(hub: &Hub, handle: &str, role: Role, params: &Value) -> bool {
    let (Some(session), Some(file)) = (
        params
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
        params
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    let result = match role {
        Role::Lead => {
            let Ok(file) = crate::sys::fs::canonical_file(std::path::Path::new(file)) else {
                return false;
            };
            let Ok(file) = file.into_os_string().into_string() else {
                return false;
            };
            hub.store
                .host(crate::store::host::HostWrite::ContinueLead(
                    crate::store::host::SessionUpdate {
                        handle: handle.into(),
                        session_id: Some(session.into()),
                        session_file: Some(file),
                        ..crate::store::host::SessionUpdate::default()
                    },
                ))
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        Role::Lane => hub.lanes.continue_session(handle, session, file).await,
    };
    if let Err(error) = &result {
        log::warn(
            "continued session identity not saved",
            &[("handle", &handle), ("error", error)],
        );
    }
    result.is_ok()
}

/// The root session a subagent's `parent` names: a session ID as sent, or (from a worker in its own
/// realm) its header's parent file, whose stamped file or artifact directory carries the ID; OMP keeps
/// nested subagent files below that directory.
fn root_session(parent: &str) -> &str {
    std::path::Path::new(parent)
        .components()
        .find_map(|c| {
            let name = c.as_os_str().to_str()?;
            let stem = name.strip_suffix(".jsonl").unwrap_or(name);
            let id =
                crate::omp::transcript::session_file_id(&format!("{stem}.jsonl")).map(str::len)?;
            stem.get(stem.len().checked_sub(id)?..)
        })
        .unwrap_or(parent)
}

/// Whether a session may say hello where it does (docs/design/workers.md 2.5, 2.9): a lane on a
/// worker only through that worker's stream, anything else only through this machine's socket.
async fn placed(hub: &Hub, handle: &str, role: Role, worker: Option<&str>) -> Result<(), String> {
    let runs_on = match role {
        Role::Lane => hub.lanes.worker_of(handle).await,
        Role::Lead => None,
    };
    match (worker, runs_on.as_deref()) {
        (None, None) => Ok(()),
        (Some(from), Some(on)) if from == on => Ok(()),
        (Some(from), _) => Err(format!("not a work session that runs on {from}")),
        (None, Some(on)) => Err(format!("a work session on {on} connects only through {on}")),
    }
}

/// One bridge connection a worker opened as a channel of its stream: its first line must be the
/// hello; nothing but the bridge is spoken here, and nothing of the control protocol.
pub(crate) async fn from_worker(hub: Arc<Hub>, worker: String, stream: tokio::io::DuplexStream) {
    let (read, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let Ok(Line::Text(line)) = tokio::time::timeout(SILENT, read_line(&mut reader)).await else {
        return;
    };
    match crate::proto::decode(&line) {
        Ok(request) if request.method == HELLO => {
            serve(
                &hub,
                request.id,
                request.params,
                &mut reader,
                writer,
                None,
                Some(&worker),
            )
            .await;
        }
        Ok(request) => {
            let reply = Response::err(
                request.id,
                code::UNKNOWN_METHOD,
                "a worker's channel carries only the bridge",
            );
            let _ = write(&mut writer, &reply).await;
        }
        Err(reply) => {
            let _ = write(&mut writer, &reply).await;
        }
    }
}

async fn write<W: AsyncWrite + Unpin>(writer: &mut W, response: &Response) -> bool {
    let line = response.to_line();
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(line.as_bytes())).await,
        Ok(Ok(()))
    )
}

/// Serves one bridge connection from its hello until it closes or falls silent (EXT req. 15). `pid`
/// is the connecting process (OMP or its Windows pipe helper): once accepted, OMP's descendants
/// act in the session's role.
/// `worker` names the worker whose stream carries the connection, if one does.
#[allow(clippy::too_many_lines)]
pub(crate) async fn serve<R, W>(
    hub: &Arc<Hub>,
    id: u64,
    params: Value,
    reader: &mut R,
    mut writer: W,
    pid: Option<i32>,
    worker: Option<&str>,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let raw = params.clone();
    let mut hello: Hello = serde_json::from_value(params).unwrap_or_default();
    let continuing = matches!(
        raw.get("continuation").and_then(Value::as_str),
        Some("new" | "fork" | "session_branch")
    ) && hello.token.as_deref().is_none_or(str::is_empty)
        && hello.agent != "sub"
        && hello
            .key
            .as_deref()
            .and_then(|key| hub.links.by_key(key))
            .is_some();
    let decided = match decide(hub, &hello, &raw, worker).await {
        Ok((handle, role, fresh)) => placed(hub, &handle, role, worker)
            .await
            .map(|()| (handle, role, fresh)),
        Err(e) => Err(e),
    };
    let lane_pin = match &decided {
        Ok((handle, Role::Lane, _)) => hub.lanes.hello(handle).await,
        _ => None,
    };
    let (key, sub) = (crate::host::random_hex(16), hello.agent == "sub");
    let (tx, rx) = mpsc::channel::<Response>(64);
    // A terminal session is controlled over this connection (DESIGN 4.3): its port takes the hello.
    let decided = match decided {
        Ok((_, Role::Lane, _)) if lane_pin.is_none() => {
            Err("no open work session holds this session".to_string())
        }
        Ok((handle, role, fresh)) => match (!sub).then(|| hub.links.port(&handle)).flatten() {
            Some(port) => port
                .attach(&raw, &key, tx.clone(), continuing)
                .map(|()| (handle, role, fresh, Some(port))),
            None => Ok((handle, role, fresh, None)),
        },
        Err(e) => Err(e),
    };
    let (mut handle, mut role, _fresh, mut port) = match decided {
        Ok(found) => found,
        Err(reason) => return refuse(hub, &mut writer, id, hello.ext != PROTOCOL, reason).await,
    };
    let adopted = session_process(pid, &raw).await;
    let adopted_pid = adopted.as_ref().map(|(pid, _)| *pid);
    if let Some((pid, birth)) = &adopted {
        hub.links.adopt_instance(*pid, birth.clone(), &handle, role);
    }
    if !sub {
        hub.links.connect(&handle, role, &key, &hello.session);
    }
    let mut active = true;
    let mut answer = welcome(&key, &hello, lane_pin.as_ref());
    let memory_version = raw.get("memory_version").and_then(Value::as_u64) == Some(1);
    let mut memory_role = if memory_version && !sub {
        sync_role(hub, role, &handle, worker).await
    } else {
        None
    };
    if let (Some((kind, path)), Some(map)) = (&memory_role, answer.as_object_mut()) {
        map.insert("memory_role".into(), json!(kind));
        map.insert("memory_module".into(), json!(path));
    }
    if let (Some(_), Some(map)) = (&port, answer.as_object_mut()) {
        map.insert("tern".into(), Value::Bool(true));
    }
    if !write(&mut writer, &Response::ok(id, answer)).await {
        hub.links.disconnect(&handle, &key);
        if let Some(port) = &port {
            port.detach(&key);
        }
        return;
    }
    log::info(
        "bridge accepted",
        &[("session", &hello.session), ("handle", &handle)],
    );
    let mut session = hello.session.clone();
    let mut launch_token = if sub { None } else { hello.token.take() };
    if !sub {
        open_query(
            hub,
            &handle,
            &key,
            &raw,
            &hello.session,
            &tx,
            port.is_some(),
        );
    }
    let writer_task = tokio::spawn(pump(writer, rx));
    loop {
        let line = match tokio::time::timeout(SILENT, read_line(reader)).await {
            Ok(Line::Text(line)) => line,
            Ok(Line::TooLong | Line::Closed) | Err(_) => break,
        };
        let Ok(request) = crate::proto::decode(&line) else {
            continue;
        };
        if let Some(token) = launch_token.take() {
            hub.links.confirm(&token);
        }
        if !active {
            let reply = Response::err(request.id, code::BAD_REQUEST, "this session has no role");
            if tx.send(reply).await.is_err() {
                break;
            }
            continue;
        }
        let form = terminal(port.as_ref(), &request);
        let method = request.method.clone();
        match method.as_str() {
            "bridge.reply" if port.is_none() => hub.links.answer(&handle, &key, &request.params),
            "bridge.memory_reply" if !sub && memory_version => {
                hub.links.answer_memory(&handle, &key, &request.params);
            }
            "bridge.ping" | "bridge.memory" => {
                if memory_role
                    .as_ref()
                    .is_some_and(|(role, _)| *role == "source")
                    && let Some(worker) = worker
                    && request.params.get("session").and_then(Value::as_str) == Some(&session)
                    && let Some(latest) = request.params.get("latest").and_then(Value::as_u64)
                {
                    super::memory::announce(hub, &handle, &key, worker, &session, latest);
                }
                // The extension closes a connection it has heard nothing on for its silence window,
                // so a ping is answered: a turn that calls no tool for longer than that keeps its
                // connection.
                if method == "bridge.ping"
                    && tx.send(Response::ok(request.id, json!({}))).await.is_err()
                {
                    break;
                }
            }
            "bridge.reply" | "bridge.memory_reply" => {}
            "bridge.event" => {
                if let Some(current) = request.params.get("session").and_then(Value::as_str) {
                    current.clone_into(&mut session);
                }
                event(hub, &handle, &request.params);
            }
            "bridge.capabilities" => {
                let report =
                    serde_json::from_value::<crate::proto::ToolCapabilities>(request.params);
                let reply = match report {
                    Ok(mut report) if report.session == session => {
                        report.nonstock.sort_unstable();
                        report.nonstock.dedup();
                        hub.links.report_tools(&key, &handle, report);
                        Response::ok(request.id, json!({}))
                    }
                    Ok(_) => Response::err(
                        request.id,
                        code::BAD_REQUEST,
                        "capability session does not match the connection",
                    ),
                    Err(error) => Response::err(request.id, code::BAD_REQUEST, error.to_string()),
                };
                if tx.send(reply).await.is_err() {
                    break;
                }
            }
            "bridge.form" => {
                let reply = form.unwrap_or_else(|| json!({ "mirrored": false }));
                let _ = tx.send(Response::ok(request.id, reply)).await;
            }
            "bridge.switch" => {
                let current = request
                    .params
                    .get("session")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let next = if current.is_empty() {
                    None
                } else if matches!(
                    request.params.get("reason").and_then(Value::as_str),
                    Some("new" | "fork" | "session_branch")
                ) {
                    (sub || continue_session(hub, &handle, role, &request.params).await)
                        .then(|| (handle.clone(), role))
                } else {
                    switched(hub, &request.params, worker).await
                };
                let next = match next {
                    Some((h, r)) if placed(hub, &h, r, worker).await.is_ok() => {
                        let pin = if r == Role::Lane {
                            hub.lanes.hello(&h).await
                        } else {
                            None
                        };
                        if r == Role::Lane && pin.is_none() {
                            None
                        } else {
                            let target =
                                (h != handle && !sub).then(|| hub.links.port(&h)).flatten();
                            let attached = target.as_ref().is_none_or(|port| {
                                let mut hello = raw.clone();
                                if let Some(map) = hello.as_object_mut() {
                                    map.insert("session".into(), json!(current));
                                    if let Some(file) = request.params.get("file") {
                                        map.insert("file".into(), file.clone());
                                    }
                                }
                                port.attach(&hello, &key, tx.clone(), false).is_ok()
                            });
                            attached.then_some((h, r, pin, target))
                        }
                    }
                    _ => None,
                };
                let answer = if let Some((next_handle, next_role, pin, target)) = next {
                    if next_handle != handle {
                        hub.links.revoke(&handle, &key, adopted_pid);
                        if let Some(old) = port.take() {
                            old.detach(&key);
                        }
                        handle = next_handle;
                        role = next_role;
                        port = target;
                        if let Some((pid, birth)) = &adopted {
                            hub.links.adopt_instance(*pid, birth.clone(), &handle, role);
                        }
                        if !sub {
                            hub.links.connect(&handle, role, &key, current);
                            open_query(hub, &handle, &key, &raw, current, &tx, port.is_some());
                        }
                    }
                    current.clone_into(&mut session);
                    hub.links.observe(&handle, 0, Some(&session), 0);
                    if let Some(port) = &port {
                        port.event(&request.params);
                    }
                    let mut answer = welcome(&key, &hello, pin.as_ref());
                    memory_role = if memory_version && !sub {
                        sync_role(hub, role, &handle, worker).await
                    } else {
                        None
                    };
                    if let Some(map) = answer.as_object_mut() {
                        if let Some((kind, path)) = &memory_role {
                            map.insert("memory_role".into(), json!(kind));
                            map.insert("memory_module".into(), json!(path));
                        }
                        map.insert("tern".into(), json!(port.is_some()));
                    }
                    answer
                } else {
                    active = false;
                    hub.links.revoke(&handle, &key, adopted_pid);
                    if let Some(old) = port.take() {
                        old.detach(&key);
                    }
                    json!({ "role": "none" })
                };
                let _ = tx.send(Response::ok(request.id, answer)).await;
            }
            "bridge.shell" | "bridge.model" | "bridge.tool" | "bridge.stop" => {
                answer_later(hub, &tx, (role, &hello), (&handle, &session), request);
            }
            other => {
                let reply = Response::err(
                    request.id,
                    code::UNKNOWN_METHOD,
                    format!("unknown bridge method {other}"),
                );
                let _ = tx.send(reply).await;
            }
        }
    }
    writer_task.abort();
    hub.links.disconnect(&handle, &key);
    if let Some(port) = &port {
        port.detach(&key);
    }
    log::info("bridge closed", &[("handle", &handle)]);
}

async fn session_process(
    peer: Option<i32>,
    #[cfg_attr(unix, allow(unused_variables))] hello: &Value,
) -> Option<(u32, Option<String>)> {
    let peer = u32::try_from(peer?).ok()?;
    #[cfg(unix)]
    let (pid, birth) = (peer, None);
    #[cfg(windows)]
    let (pid, birth) = {
        // The presented PID is only a hint. A native peer's checked immediate parent must
        // actually be the OMP process; neither a string in hello nor a recycled PID proves it.
        let chain = crate::sys::ancestry::chain(peer).await;
        let parent = *chain.pids.get(1)?;
        if hello.get("pid")?.as_u64()? != u64::from(parent) {
            return None;
        }
        (parent, Some(chain.birth(parent)?.to_owned()))
    };
    // An ancestor of the hub is shared by ordinary owner commands, so never place it in a role.
    let ancestors = crate::sys::ancestry::chain(std::process::id()).await;
    (!ancestors.pids.contains(&pid)).then_some((pid, birth))
}

async fn sync_role(
    hub: &Hub,
    role: Role,
    handle: &str,
    worker: Option<&str>,
) -> Option<(&'static str, std::path::PathBuf)> {
    match (role, worker) {
        (Role::Lead, None) if hub.lead.worker_memory_enabled() => {
            let module =
                crate::omp::extension::prepare_worker_memory_module(&hub.paths.state_dir).ok()?;
            Some(("sink", module))
        }
        (Role::Lane, Some(worker)) if hub.lanes.memory_source(handle, worker).await.is_some() => {
            let link = hub.workers.live(worker)?;
            let module =
                crate::omp::extension::worker_memory_module(std::path::Path::new(&link.hello.root));
            Some(("source", module))
        }
        _ => None,
    }
}

fn open_query(
    hub: &Hub,
    handle: &str,
    key: &str,
    raw: &Value,
    session: &str,
    tx: &tokio::sync::mpsc::Sender<Response>,
    tern: bool,
) {
    if tern && raw.get("memory_version").and_then(Value::as_u64) != Some(1) {
        return;
    }
    let mut capabilities = if tern {
        json!({"memory_version": 1})
    } else {
        raw.clone()
    };
    let Some(map) = capabilities.as_object_mut() else {
        return;
    };
    map.insert("session".into(), json!(session));
    hub.links.open_query(handle, key, &capabilities, tx.clone());
}

/// Tells a refused hello `none`; a protocol mismatch is also recorded (EXT req. 4).
async fn refuse<W: AsyncWrite + Unpin>(
    hub: &Hub,
    writer: &mut W,
    id: u64,
    mismatch: bool,
    reason: String,
) {
    if mismatch {
        let emit = Emit::new(EventKind::BridgeRefused, Severity::Warning, false, "bridge")
            .with("reason", &reason);
        let _ = hub.jobs.hub_event(emit).await;
    }
    log::debug("bridge refused", &[("reason", &reason)]);
    let answer = json!({ "role": "none", "reason": reason });
    let _ = write(writer, &Response::ok(id, answer)).await;
}

/// The terminal runtime's part of a bridge line (DESIGN 4.3): every line keeps the link alive,
/// events move the session (switches wait for the role decision), replies answer its commands, and a form is offered for
/// mirroring; returns the form's answer.
fn terminal(
    port: Option<&Arc<crate::host::tern::Port>>,
    request: &crate::proto::Incoming,
) -> Option<Value> {
    let port = port?;
    port.heard();
    match request.method.as_str() {
        "bridge.event" => port.event(&request.params),
        "bridge.reply" => port.reply(&request.params),
        "bridge.form" => return Some(port.form(&request.params)),
        _ => {}
    }
    None
}

/// Writes queued responses to the bridge, with a heartbeat while nothing else is queued.
async fn pump<W: AsyncWrite + Unpin>(mut writer: W, mut rx: mpsc::Receiver<Response>) {
    let mut beat = tokio::time::interval(HEARTBEAT);
    beat.tick().await;
    loop {
        let response = tokio::select! {
            next = rx.recv() => match next { Some(r) => r, None => return },
            _ = beat.tick() => Response::item(0, json!({ "ping": true })),
        };
        if !write(&mut writer, &response).await {
            return;
        }
    }
}

/// The hello answer: the role with its guidance and tools and, for a lane, its pin and shell rules.
/// A subagent, in this realm or a worker's, gets the rules and the subagent guidance, no tool.
fn welcome(key: &str, hello: &Hello, lane: Option<&(String, String)>) -> Value {
    let sub = hello.agent == "sub";
    let (canonical, legacy) = tool_names(lane.is_some());
    let name = if hello.renamed_tools {
        canonical
    } else {
        legacy
    };
    let guidance = if sub {
        SUB_GUIDANCE
    } else if !hello.managed_superkit {
        if lane.is_some() {
            include_str!("../../assets/lane.md")
        } else {
            include_str!("../../assets/lead.md")
        }
    } else if lane.is_some() {
        LANE_GUIDANCE
    } else {
        LEAD_GUIDANCE
    };
    let guidance = if hello.renamed_tools || sub {
        Cow::Borrowed(guidance)
    } else {
        Cow::Owned(guidance.replace(&format!("`{canonical}` tool"), &format!("`{name}` tool")))
    };
    match lane {
        Some((lane_key, pin)) => json!({
            "role": "lane",
            "key": key,
            "lane": lane_key,
            "guidance": guidance.as_ref(),
            "tools": if sub { json!([]) } else { json!([lane_tool(name)]) },
            "pin": pin,
            "shell": true,
            "sub": sub,
            "status": format!("work session {lane_key}"),
        }),
        None => json!({
            "role": "lead",
            "key": key,
            "guidance": guidance.as_ref(),
            "tools": if sub { json!([]) } else { json!([super::tool::definition(name)]) },
            // The hub judges the lead's shell calls by the built-in rule 0 (DESIGN 9.2).
            "shell": true,
            "sub": sub,
            "status": "",
        }),
    }
}

/// The answer to a subagent's tool call: its parent's role covers shell rules only.
const SUB_NO_TOOL: &str = "a subagent has no Cataly tool";

/// Answers a request off the read loop, so a slow lane action never stalls the connection. Shell
/// and spawn calls and the model barrier carry facts the hub judges (EXT req. 32-35, 38-39; the
/// lead has only rule 0 and no pin); tool calls and the stop gate go to their owners. A `bash` line
/// that runs the session's own tool by name is refused with a pointer to the direct call, the only
/// form OMP offers; a subagent has no tool, so the name is judged as usual there.
fn answer_later(
    hub: &Arc<Hub>,
    tx: &mpsc::Sender<Response>,
    (role, hello): (Role, &Hello),
    (handle, session): (&str, &str),
    request: crate::proto::Incoming,
) {
    let (hub, tx) = (Arc::clone(hub), tx.clone());
    let sub = hello.agent == "sub";
    let lane = (role == Role::Lane).then(|| (handle.to_string(), session.to_string()));
    let names = tool_names(lane.is_some());
    let tool_name = if hello.renamed_tools {
        names.0
    } else {
        names.1
    };
    let handle = handle.to_string();
    tokio::spawn(async move {
        let verdict = |(allow, reason): (bool, String)| json!({ "allow": allow, "reason": reason });
        let param = |key: &str| request.params.get(key).and_then(Value::as_str);
        let (canonical, legacy) = names;
        let tool_line = !sub
            && param("tool") == Some("bash")
            && param("command").is_some_and(|c| {
                shell_rule::runs_tool(c, canonical) || shell_rule::runs_tool(c, legacy)
            });
        let reply = match (request.method.as_str(), &lane) {
            ("bridge.model", None) => verdict((true, String::new())),
            ("bridge.shell", _) if tool_line => verdict((false, own_tool_in_shell(tool_name))),
            ("bridge.shell", None) => {
                if param("command").is_some_and(shell_rule::rule_zero) {
                    verdict((false, LEAD_RULE_ZERO.to_string()))
                } else {
                    verdict((true, String::new()))
                }
            }
            ("bridge.shell", Some(_)) => verdict(hub.lanes.veto(&handle, &request.params).await),
            ("bridge.model", Some(_)) => {
                let resolved = hub.links.resolution(&handle);
                verdict(
                    hub.lanes
                        .model_check(&handle, &request.params, resolved)
                        .await,
                )
            }
            // The welcome gives a subagent no tool; the hub runs none for it (EXT req. 9).
            ("bridge.tool", _) if sub => json!({ "text": SUB_NO_TOOL, "error": true }),
            ("bridge.tool", _) => {
                let pair = lane.as_ref().map(|(h, s)| (h.as_str(), s.as_str()));
                // Boxed so this reply's future stays under clippy's large_futures bound next to the
                // lane and model arms; one allocation per tool call, not per token.
                Box::pin(tool(&hub, pair, &request.params)).await
            }
            (_, Some(_)) => json!({}),
            (_, None) => {
                // A final message answers nothing when only `answer` calls post (DISC-OUT req. 21a).
                let answered = request.params.get("answered").and_then(Value::as_bool)
                    == Some(true)
                    && !hub.lead.tool_answers();
                json!({ "context": stop_gate(&hub, answered).await })
            }
        };
        let _ = tx.send(Response::ok(request.id, reply)).await;
    });
}

fn event(hub: &Arc<Hub>, handle: &str, params: &Value) {
    let seq = params.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let session = params.get("session").and_then(Value::as_str);
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let dropped = if kind == "dropped" {
        params.get("count").and_then(Value::as_u64).unwrap_or(0)
    } else {
        0
    };
    hub.links.observe(handle, seq, session, dropped);
}

/// The names belonging to the authenticated role; names never select the role.
fn tool_names(lane: bool) -> (&'static str, &'static str) {
    if lane {
        (LANE_BRIDGE.name, LANE_BRIDGE_LEGACY)
    } else {
        (LEAD_BRIDGE.name, LEAD_BRIDGE_LEGACY)
    }
}

/// One tool call, answered once per call ID (EXT req. 18).
async fn tool(hub: &Arc<Hub>, lane: Option<(&str, &str)>, params: &Value) -> Value {
    let (canonical, legacy) = tool_names(lane.is_some());
    if let Some(name) = params.get("tool").and_then(Value::as_str) {
        if name == legacy {
            p::deprecated(legacy, canonical);
        } else if name != canonical {
            return json!({ "text": format!("this session uses the {canonical} tool"), "error": true });
        }
    }
    let call = params
        .get("call")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let input = params.get("input").cloned().unwrap_or(Value::Null);
    let op = p::OP.text(&input).unwrap_or_default();
    // A lookup is not a call to look up, and a call without an ID cannot be looked up.
    let running = if call.is_empty() || op == super::tool::CALL_RESULT {
        None
    } else {
        let caller = lane.map_or(Caller::Lead, |(handle, _)| Caller::Lane(handle.into()));
        match hub.links.calls().begin(&caller, &call, op) {
            Begun::New(running) => Some(running),
            // The same call ID again runs nothing twice: it gets the first call's answer.
            Begun::Again(seen) => {
                return match seen.wait(None).await {
                    Outcome::Done(Answer { text, error }) => {
                        json!({ "text": text, "error": error })
                    }
                    Outcome::Running | Outcome::Lost => {
                        json!({ "text": super::tool::lost(&call, op), "error": true })
                    }
                };
            }
        }
    };
    let result = match lane {
        Some((handle, session)) => {
            hub.lanes
                .lane_call(handle, session, &input)
                .await
                .map(|v| match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                })
        }
        None => super::tool::call(hub, &input).await,
    };
    let (text, error) = match result {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    if let Some(running) = running {
        running.finish(Answer {
            text: text.clone(),
            error,
        });
    }
    json!({ "text": text, "error": error })
}

/// The stop gate (DISC-OUT req. 35-37, DESIGN 12.2 C8): when the lead stops without a publishable
/// answer and owner messages are still owed, it continues once with a notice; each obligation
/// takes one of its three reminders. A dispatched restart follow-up without its result is reminded
/// even after a final message, which never posts that result. Quota-blocked leads get nothing (OPC-64).
pub(crate) async fn stop_gate(hub: &Hub, answered: bool) -> Option<String> {
    if hub
        .lead
        .snapshot()
        .is_some_and(|s| s.quota_blocked.is_some())
    {
        return None;
    }
    let now = now_ms();
    let owed = if answered {
        None
    } else {
        owed_notice(&hub.store, now, hub.lead.tool_answers()).await
    };
    let restart = restart_notice(&hub.store, now).await;
    match (owed, restart) {
        (Some(owed), Some(restart)) => Some(format!("{owed}\n{restart}")),
        (owed, restart) => owed.or(restart),
    }
}

/// The stop gate's notice of restart follow-ups the lead was given and has posted no result for,
/// each taking one of its reminders. Only `hub.restart.result` posts that result.
async fn restart_notice(store: &Store, now: i64) -> Option<String> {
    let since = now - OWED_WINDOW_MS;
    let owed = store
        .read(move |r| r.restart_results_to_remind(since))
        .await
        .ok()?;
    let mut lines = Vec::new();
    for o in owed.iter().take(STOP_LIST) {
        let took = store
            .lead(LeadWrite::RemindRestart {
                relay: o.relay.clone(),
                room: o.room.clone(),
                message: o.message.clone(),
            })
            .await;
        if matches!(took, Ok(LeadDone::Count(1))) {
            lines.push(format!("- {}:{}/{}", o.relay, o.room, o.message));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "[reminder] The restart follow-up of these owner messages has no posted result yet:\n{}\n\
         Post each result with your registered tool, op hub.restart.result (message: its tag above); \
         a final message does not reach the owner.",
        lines.join("\n")
    ))
}

/// The stop gate's notice: owed messages on every relay, each taking one of its reminders.
/// `tool_answers`: only Cataly's `answer` calls post (`[cataly] answers = "tool"`).
async fn owed_notice(store: &Store, now: i64, tool_answers: bool) -> Option<String> {
    let since = now - OWED_WINDOW_MS;
    let open = store.read(move |r| r.owed_to_remind(since)).await.ok()?;
    let mut lines = Vec::new();
    for o in open.iter().take(STOP_LIST) {
        let took = store
            .lead(LeadWrite::Remind {
                relay: o.relay.clone(),
                room: o.room.clone(),
                message: o.message.clone(),
            })
            .await;
        if matches!(took, Ok(LeadDone::Count(1))) {
            lines.push(owed_line(o));
        }
    }
    if lines.is_empty() {
        return None;
    }
    let more = open.len().saturating_sub(STOP_LIST);
    let mut text = format!(
        "[reminder] These owner messages have no answer yet:\n{}",
        lines.join("\n")
    );
    if more > 0 {
        let _ = write!(text, "\nand {more} more");
    }
    text.push_str(if tool_answers {
        "\nAnswer each with your registered tool, op answer (message: its tag above), or say in one line what happens next the same way."
    } else {
        "\nAnswer each, or say in one line what happens next."
    });
    Some(text)
}

/// One owed message in a reminder. It carries the request's tag, so the answer the reminder brings
/// is captured and posted as the linked reply to that message (with `[cataly] answers = "tool"`,
/// name the tag in the `answer` call).
pub(crate) fn owed_line(o: &OwedOpen) -> String {
    let quoted: String = o.text.chars().take(200).collect();
    format!(
        "- [{} {}/{}] at {}: \"{}\"",
        o.relay,
        o.room,
        o.message,
        crate::jobs::instant_text(o.admitted_ms),
        quoted.replace('\n', " ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::lead::REMINDERS_MAX;

    /// An owed Telegram request keeps the lead from stopping, carries its own tag and takes its
    /// reminder on the Telegram record (OPC req. 8-9 are relay-neutral).
    #[tokio::test]
    async fn the_stop_gate_holds_for_an_owed_telegram_request() {
        use crate::store::relay::RelayWrite;
        let (store, _w, _dir) = crate::store::tests::open_temp("owed-telegram");
        store
            .relay(RelayWrite::Arrive {
                relay: "telegram".into(),
                position_dedupe: true,
                room: "c".into(),
                message: "12".into(),
                seq: 12,
                parent: None,
                raw: "{}".into(),
            })
            .await
            .unwrap();
        store
            .relay(RelayWrite::Handed {
                relay: "telegram".into(),
                room: "c".into(),
                message: "12".into(),
                seq: 12,
                target: "lead".into(),
                request_id: "telegram:c:12".into(),
                digest: "d".into(),
                owed: Some("hi".into()),
            })
            .await
            .unwrap();
        let notice = owed_notice(&store, now_ms() + 120_000, false)
            .await
            .unwrap();
        assert!(notice.contains("- [telegram c/12] at "), "{notice}");
        let reminders = store
            .read(|r| {
                r.0.query_row(
                    "SELECT reminders FROM owed_replies WHERE relay = 'telegram' AND room = 'c' \
                     AND message = '12'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(reminders, 1);
    }

    /// Writes every open lead inbox entry to the lead, as one sent delivery.
    async fn send_lead_inbox(store: &Store, now: i64) {
        use crate::store::host::{DeliveryRow, HostWrite};
        let open = store.read(|r| r.inbox_open("lead")).await.unwrap();
        let delivery = DeliveryRow {
            id: "d1".into(),
            target: "lead".into(),
            handle: "h".into(),
            session_id: "s".into(),
            session_file: "/f".into(),
            kind: "wake".into(),
            text: "[cataly:d1]".into(),
            state: "sent".into(),
            resent: false,
            created_ms: now,
            sent_ms: now,
            detail: None,
        };
        let inbox = open.iter().map(|r| r.id).collect();
        store
            .host(HostWrite::Send { delivery, inbox })
            .await
            .unwrap();
    }

    /// A restart follow-up given to the lead is reminded, naming `hub.restart.result`, until its
    /// result is stored, at most three times; a confirmed result no longer counts as owed.
    #[tokio::test]
    async fn the_stop_gate_reminds_an_unposted_restart_result() {
        use crate::store::Reads;
        use crate::store::relay::RelayWrite;
        let (store, _w, _dir) = crate::store::tests::open_temp("restart-reminder");
        let relay = |w| store.relay(w);
        relay(RelayWrite::Handed {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: "discord:c:12".into(),
            digest: "d".into(),
            owed: Some("restart, then check".into()),
        })
        .await
        .unwrap();
        let out = |source: &str| RelayWrite::Outbox {
            relay: "discord".into(),
            room: "c".into(),
            source: source.into(),
            parts: vec![("n".into(), "text".into(), false)],
            to: None,
            files: None,
        };
        let done = |source: &str| RelayWrite::PartDone {
            relay: "discord".into(),
            room: "c".into(),
            source: source.into(),
            idx: 0,
            remote: format!("r{source}"),
            linked: true,
        };
        relay(out("12")).await.unwrap();
        relay(done("12")).await.unwrap();
        let arm = LeadWrite::ArmRestartFollowUp {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            prompt: "check".into(),
        };
        assert_eq!(store.lead(arm).await.unwrap(), LeadDone::Count(1));
        assert_eq!(
            store
                .lead(LeadWrite::DispatchRestartFollowUps)
                .await
                .unwrap(),
            LeadDone::Count(1)
        );
        let now = now_ms();
        assert_eq!(
            restart_notice(&store, now).await,
            None,
            "not before the lead is given it"
        );
        send_lead_inbox(&store, now).await;
        assert_eq!(
            owed_notice(&store, now, true).await,
            None,
            "the ack is posted"
        );
        for _ in 0..REMINDERS_MAX {
            let notice = restart_notice(&store, now).await.unwrap();
            assert!(
                notice.contains("- discord:c/12") && notice.contains("op hub.restart.result"),
                "{notice}"
            );
        }
        assert_eq!(restart_notice(&store, now).await, None, "three reminders");
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 1);
        relay(out("12~restart")).await.unwrap();
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 1);
        relay(done("12~restart")).await.unwrap();
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 0);
    }

    /// Seed both kinds of obligations with 200 exhausted reminders ahead of one fresh reminder.
    fn seed_reminder_window(db: &mut rusqlite::Connection, now: i64) {
        use rusqlite::params;

        let tx = db.transaction().unwrap();
        for i in 1..=201 {
            let message = i.to_string();
            let at = now - 201 + i;
            let reminders = if i <= 200 { REMINDERS_MAX } else { 0 };
            for (room, answer) in [("ordinary", "waiting"), ("restart", "posted")] {
                tx.execute(
                    "INSERT INTO handoffs (relay, room, message, seq, target, request_id, \
                         digest, state, answer, created_ms, updated_ms) \
                         VALUES ('discord', ?1, ?2, ?3, 'lead', ?4, 'd', 'handed', ?5, ?6, ?6)",
                    params![
                        room,
                        message,
                        i,
                        format!("discord:{room}:{message}"),
                        answer,
                        at
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO owed_replies (relay, room, message, admitted_ms, text, reminders) \
                 VALUES ('discord', 'ordinary', ?1, ?2, 'request', ?3)",
                params![message, at, reminders],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO inbox (id, target, sender, text, urgent, owner, state, created_ms, updated_ms) \
                 VALUES (?1, 'lead', 'hub', 'check', 1, 0, 'delivered', ?2, ?2)",
                params![i, at],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO restart_follow_ups (relay, room, message, prompt, armed_ms, inbox_id, reminders) \
                 VALUES ('discord', 'restart', ?1, 'check', ?2, ?3, ?4)",
                params![message, at, i, reminders],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    /// The 200 oldest open obligations may all have exhausted their reminders. They still belong
    /// in a rollover handoff, but must not hide a newer reminder from the stop or idle gates.
    #[tokio::test]
    async fn exhausted_replies_do_not_hide_new_reminders() {
        use crate::store::relay::RelayWrite;

        let (store, _writer, dir) = crate::store::tests::open_temp("reminder-window");
        let now = now_ms();
        seed_reminder_window(
            &mut rusqlite::Connection::open(dir.join("cataly.db")).unwrap(),
            now,
        );
        let since = now - OWED_WINDOW_MS;
        // The rollover read (#628) keeps exhausted replies, newest first.
        let open = store.read(|r| r.owed_open_recent(201)).await.unwrap();
        assert_eq!(open.len(), 201);
        assert_eq!(open.first().unwrap().message, "201");
        assert_eq!(open.last().unwrap().message, "1");
        let due = store.read(move |r| r.owed_to_remind(since)).await.unwrap();
        assert_eq!(
            due.into_iter().map(|o| o.message).collect::<Vec<_>>(),
            ["201"]
        );

        for _ in 0..REMINDERS_MAX {
            let notice = owed_notice(&store, now, false).await.unwrap();
            assert!(notice.contains("- [discord ordinary/201] at "), "{notice}");
            assert_eq!(
                notice.lines().filter(|line| line.starts_with("- ")).count(),
                1
            );
        }
        assert_eq!(owed_notice(&store, now, false).await, None);
        assert_eq!(
            store
                .read(move |r| r.owed_to_remind(since))
                .await
                .unwrap()
                .into_iter()
                .next(),
            None
        );

        let due = store
            .read(move |r| r.restart_results_to_remind(since))
            .await
            .unwrap();
        assert_eq!(
            due.into_iter().map(|o| o.message).collect::<Vec<_>>(),
            ["201"]
        );
        let notice = restart_notice(&store, now).await.unwrap();
        assert!(notice.contains("- discord:restart/201"), "{notice}");
        assert_eq!(
            notice.lines().filter(|line| line.starts_with("- ")).count(),
            1
        );
        store
            .relay(RelayWrite::Outbox {
                relay: "discord".into(),
                room: "restart".into(),
                source: "201~restart".into(),
                parts: vec![("n".into(), "text".into(), false)],
                to: None,
                files: None,
            })
            .await
            .unwrap();
        assert_eq!(
            restart_notice(&store, now).await,
            None,
            "a stored restart result is no longer reminded even with reminders left"
        );
    }

    /// The lead and lanes address the owner as "주인님" in Korean and "Master" in English.
    #[test]
    fn guidance_addresses_the_owner_as_master() {
        let guidance = |lane| {
            welcome(
                "k",
                &Hello {
                    renamed_tools: true,
                    ..Hello::default()
                },
                lane,
            )["guidance"]
                .as_str()
                .map(str::to_string)
        };
        let lead = guidance(None).unwrap();
        assert!(
            lead.contains("Address the owner as \"주인님\" in Korean and \"Master\" in English.")
        );
        let lane = ("a".to_string(), "pin".to_string());
        let lane = guidance(Some(&lane)).unwrap();
        assert!(lane.contains("Address him as \"주인님\" in Korean and \"Master\" in English."));
    }

    /// A subagent, lead's or lane's, gets the subagent guidance and no tool, whatever its tool names.
    #[test]
    fn a_subagent_gets_the_subagent_guidance_and_no_tool() {
        let lane = ("a".to_string(), "pin".to_string());
        for parent in [None, Some(&lane)] {
            for renamed_tools in [true, false] {
                let hello = Hello {
                    agent: "sub".into(),
                    renamed_tools,
                    ..Hello::default()
                };
                let answer = welcome("k", &hello, parent);
                assert_eq!(
                    answer["guidance"], SUB_GUIDANCE,
                    "{parent:?} {renamed_tools}"
                );
                assert_eq!(answer["tools"], json!([]), "{parent:?} {renamed_tools}");
            }
            let main = welcome("k", &Hello::default(), parent);
            assert_ne!(main["guidance"], SUB_GUIDANCE, "{parent:?}");
        }
    }

    #[test]
    fn a_subagents_parent_resolves_to_its_root_session() {
        let id = "0b5c1d2e-3f40-4a51-8b62-7c83d94ea5f6";
        let file = format!("/h/sessions/--w--/2026-11-25T01-02-03-004Z_{id}.jsonl");
        assert_eq!(root_session(id), id);
        assert_eq!(root_session(&file), id);
        let nested = format!("/h/sessions/--w--/2026-11-25T01-02-03-004Z_{id}/0-Worker.jsonl");
        assert_eq!(root_session(&nested), id);
        assert_eq!(root_session("/h/x/0-Worker.jsonl"), "/h/x/0-Worker.jsonl");
        assert_eq!(root_session(""), "");
    }
}
