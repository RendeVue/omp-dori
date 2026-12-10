//! An in-process fake of OMP's rpc-ui side for unit tests: answers `get_state` from a mutable state,
//! runs a prompt as one complete turn (and appends its user entry to a session file), and lets a
//! test push any frame or end the stream. Like OMP (`docs/rpc.md`, "While streaming"), a steer or
//! follow-up to a streaming session is queued and listed in `get_state`'s `queuedMessages` until it
//! is taken in: [`Fake::boundary`] takes the oldest steer in, as OMP does at a tool boundary. Its
//! bridge answers the hub's read-only `model.resolve` as OMP's resolver does for a catalogue without
//! literal colon IDs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::struct_excessive_bools,
    clippy::needless_pass_by_value
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use super::bridge::Links;
use super::headless::{Session, Settings};
use super::{Control, Role, Snapshot, StartError, StartSpec, Started};
use crate::omp::launch::Target;
use crate::omp::rpc::Rpc;

/// What the fake reports and does.
#[derive(Debug, Clone)]
pub(crate) struct FakeState {
    pub(crate) session_id: String,
    pub(crate) file: PathBuf,
    pub(crate) streaming: bool,
    pub(crate) model: (String, String),
    pub(crate) upstream: Option<String>,
    /// Exact IDs, including literal separators, and the routes the registry sets by default.
    pub(crate) catalog: BTreeMap<String, Option<String>>,
    /// Whether a resolution reports the unmodified catalog route.
    pub(crate) catalog_proof: bool,
    pub(crate) extra_usage: bool,
    /// Answer prompts at all (false: the line is read and nothing comes back).
    pub(crate) answer_prompts: bool,
    /// Append the prompt's user entry to the session file.
    pub(crate) write_entries: bool,
    /// The goal status `get_state` reports (`active`, `paused`, ...); `None` is no goal.
    pub(crate) goal: Option<&'static str>,
    /// The thinking level `get_state` and the bridge report.
    pub(crate) thinking: Option<String>,
    auto_thinking: bool,
    /// The `model_resolution_version` of the bridge's hello; `None` is a bridge older than it.
    pub(crate) resolution_version: Option<u64>,
    pub(crate) change_proof: bool,
    /// Refuse `set_model`, as OMP refuses a model it cannot run.
    pub(crate) refuse_model: bool,
    /// Refuse this many `goal` commands, as OMP refuses a change before it has restored a resumed
    /// session's goal.
    pub(crate) goal_refusals: u32,
    /// Keep `get_state` replies back until `Fake::release_states`.
    pub(crate) hold_states: bool,
    /// The replies kept back, each answering the state when it was asked.
    pub(crate) held: Vec<Value>,
    /// The turn ended and only background work is pending (`awaitingAsyncWork`): not streaming,
    /// not settled.
    pub(crate) awaiting: bool,
    /// The abort ends the turn while a background job still runs, as OMP does for a user interrupt
    /// (`autoResumeSuppressed`): the reply is followed by `agent_end` with `awaitingAsyncWork`.
    pub(crate) abort_awaits: bool,
    /// OMP's steering and follow-up queues, oldest first.
    pub(crate) steering: Vec<String>,
    pub(crate) follow_ups: Vec<String>,
    /// Answer steering and follow-ups at all (false: the line is read and nothing comes back).
    pub(crate) answer_queued: bool,
}

pub(crate) struct Fake {
    state: Arc<Mutex<FakeState>>,
    seen: Arc<Mutex<Vec<Value>>>,
    push: mpsc::UnboundedSender<Option<Value>>,
    hub: Mutex<Option<(ReadHalf<DuplexStream>, WriteHalf<DuplexStream>)>>,
    /// The session-file directory `start` made; removed when the fake drops.
    dir: Option<crate::sys::fs::tests::Scratch>,
}

pub(crate) fn spec(handle: &str, expected: Option<(&str, PathBuf)>) -> StartSpec {
    StartSpec {
        handle: handle.into(),
        role: Role::Lead,
        cwd: std::env::temp_dir(),
        model: "fake/primary".into(),
        thinking: None,
        target: expected.as_ref().map_or_else(
            || Target::Fresh(std::env::temp_dir()),
            |(_, file)| Target::Resume(file.clone()),
        ),
        expected_id: expected.map(|(id, _)| id.to_string()),
        recovery_deadline: None,
        instructions: None,
        look_only: false,
        worker: None,
        workspace: None,
        quota_blocked: None,
    }
}

impl Fake {
    pub(crate) fn start() -> Self {
        let dir = crate::sys::fs::tests::scratch("fake-omp");
        let mut fake = Self::with(FakeState {
            session_id: "0b9e7c1a-1111-4222-8333-444455556666".into(),
            file: dir.join("2026-11-25T01-02-03-004Z_0b9e7c1a-1111-4222-8333-444455556666.jsonl"),
            streaming: false,
            model: ("fake".into(), "primary".into()),
            upstream: None,
            catalog: BTreeMap::new(),
            catalog_proof: true,
            extra_usage: false,
            answer_prompts: true,
            write_entries: true,
            goal: None,
            hold_states: false,
            held: Vec::new(),
            awaiting: false,
            abort_awaits: false,
            steering: Vec::new(),
            follow_ups: Vec::new(),
            answer_queued: true,
            thinking: None,
            auto_thinking: false,
            resolution_version: Some(super::model::VERSION),
            change_proof: true,
            refuse_model: false,
            goal_refusals: 0,
        });
        fake.dir = Some(dir);
        fake
    }

    pub(crate) fn with(state: FakeState) -> Self {
        let (hub_side, fake_side) = tokio::io::duplex(1 << 20);
        let state = Arc::new(Mutex::new(state));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (push, pushed) = mpsc::unbounded_channel();
        tokio::spawn(run(
            fake_side,
            Arc::clone(&state),
            Arc::clone(&seen),
            pushed,
        ));
        Self {
            state,
            seen,
            push,
            hub: Mutex::new(Some(tokio::io::split(hub_side))),
            dir: None,
        }
    }

    pub(crate) async fn bind(
        &self,
        spec: StartSpec,
    ) -> Result<(Arc<Session>, Started), StartError> {
        let (reader, writer) = self.hub.lock().unwrap().take().expect("bound once");
        let (tx, rx) = mpsc::channel(4096);
        let rpc = Rpc::connect(reader, writer, Duration::from_secs(5), Some(tx))
            .await
            .unwrap();
        let links = Arc::new(Links::default());
        bridge(&links, &spec.handle, Arc::clone(&self.state));
        let mut settings = Settings::default();
        settings.links = links;
        Session::bind(rpc, rx, super::headless::Proc::Fake, spec, settings).await
    }

    pub(crate) fn session_id(&self) -> String {
        self.state.lock().unwrap().session_id.clone()
    }

    pub(crate) fn file(&self) -> PathBuf {
        self.state.lock().unwrap().file.clone()
    }

    pub(crate) fn set(&self, f: impl FnOnce(&mut FakeState)) {
        f(&mut self.state.lock().unwrap());
    }

    pub(crate) fn push(&self, frame: Value) {
        self.push.send(Some(frame)).unwrap();
    }

    /// Sends the `get_state` replies kept back, in the order they were asked.
    pub(crate) fn release_states(&self) {
        let held = std::mem::take(&mut self.state.lock().unwrap().held);
        for reply in held {
            self.push(reply);
        }
    }

    /// Ends OMP's output, as an exited child would.
    pub(crate) fn exit(&self) {
        let _ = self.push.send(None);
    }

    /// A tool boundary of the streaming turn: OMP takes the oldest queued steer in, appends its user
    /// entry (with `write_entries`) and sends its `message_end`. Returns its text.
    pub(crate) fn boundary(&self) -> Option<String> {
        let text = {
            let mut st = self.state.lock().unwrap();
            if st.steering.is_empty() {
                return None;
            }
            let text = st.steering.remove(0);
            if st.write_entries {
                append_user(&st.file, &text);
            }
            text
        };
        self.push(user_end(&text));
        Some(text)
    }

    pub(crate) fn seen(&self, kind: &str) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == kind)
            .cloned()
            .collect()
    }

    /// Waits for the `n`th frame of a kind (1-based) and returns it.
    pub(crate) async fn wait_seen(&self, kind: &str, n: usize) -> Value {
        for _ in 0..300 {
            if let Some(v) = self.seen(kind).get(n - 1) {
                return v.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no {kind} #{n}");
    }

    pub(crate) async fn wait_for(
        &self,
        session: &Session,
        f: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        for _ in 0..300 {
            let s = session.snapshot();
            if f(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached: {:?}", session.snapshot());
    }
}

fn response(id: &Value, command: &str, data: Value) -> Value {
    json!({"type": "response", "id": id, "command": command, "success": true, "data": data})
}

async fn run(
    side: DuplexStream,
    state: Arc<Mutex<FakeState>>,
    seen: Arc<Mutex<Vec<Value>>>,
    mut pushed: mpsc::UnboundedReceiver<Option<Value>>,
) {
    let (reader, mut writer) = tokio::io::split(side);
    let mut lines = BufReader::new(reader).lines();
    let mut out =
        vec![json!({"type": "ready", "protocolVersion": 1, "supportedProtocolVersions": [1]})];
    loop {
        for frame in out.drain(..) {
            let mut line = frame.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                return;
            }
        }
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { return };
                let Ok(command) = serde_json::from_str::<Value>(&line) else { continue };
                seen.lock().unwrap().push(command.clone());
                out = answer(&command, &state);
            }
            frame = pushed.recv() => match frame {
                Some(Some(frame)) => out.push(frame),
                _ => return,
            },
        }
    }
}

fn answer(command: &Value, state: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    let id = &command["id"];
    let kind = command["type"].as_str().unwrap_or_default();
    let mut st = state.lock().unwrap();
    match kind {
        "get_state" => {
            let queued = st.steering.len() + st.follow_ups.len();
            let mut data = json!({
                "sessionId": st.session_id, "sessionFile": st.file.display().to_string(),
                "isStreaming": st.streaming, "isCompacting": false, "queuedMessageCount": queued,
                "queuedMessages": {"steering": st.steering, "followUp": st.follow_ups},
                "isSettled": !st.streaming && !st.awaiting && queued == 0,
                "goal": st.goal.map(|g| json!({"goal": {"status": g, "objective": "o"}})),
                "model": {"provider": st.model.0, "id": st.model.1},
                "thinkingLevel": st.thinking,
                "configuredThinkingLevel": if st.auto_thinking { Some("auto") } else { st.thinking.as_deref() },
            });
            if let Some(upstream) = &st.upstream {
                data["model"]["compat"] = json!({ "openRouterRouting": { "only": [upstream] } });
            }
            if st.extra_usage {
                data["usageLimit"] = json!({"stage": "wrap_up", "extraUsage": true});
            }
            if st.hold_states {
                st.held.push(response(id, kind, data));
                return Vec::new();
            }
            vec![response(id, kind, data)]
        }
        "prompt" if !st.answer_prompts => Vec::new(),
        "prompt" => {
            let text = command["message"].as_str().unwrap_or_default().to_string();
            if st.write_entries {
                append_user(&st.file, &text);
            }
            // The turn a prompt starts ends here for good, whatever the last one awaited.
            st.awaiting = false;
            vec![
                response(id, kind, json!({})),
                json!({"type": "agent_start"}),
                user_end(&text),
                json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}),
                json!({"type": "agent_end", "isTerminal": true}),
                json!({"type": "prompt_result", "id": id, "agentInvoked": true, "status": "completed", "sessionSettled": true}),
                json!({"type": "session_settled"}),
            ]
        }
        "steer" | "follow_up" if !st.answer_queued => Vec::new(),
        // A streaming run queues it; with nothing streaming OMP starts a run for it at once.
        "steer" | "follow_up" if st.streaming => {
            let text = command["message"].as_str().unwrap_or_default().to_string();
            if kind == "steer" {
                st.steering.push(text);
            } else {
                st.follow_ups.push(text);
            }
            vec![response(id, kind, json!({}))]
        }
        "steer" | "follow_up" => {
            let text = command["message"].as_str().unwrap_or_default().to_string();
            if st.write_entries {
                append_user(&st.file, &text);
            }
            st.awaiting = false;
            vec![
                response(id, kind, json!({})),
                json!({"type": "agent_start"}),
                user_end(&text),
                json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}),
                json!({"type": "agent_end", "isTerminal": true}),
                json!({"type": "session_settled"}),
            ]
        }
        "abort" => abort(id, &mut st),
        "set_model" if st.refuse_model => vec![json!({"type": "response", "id": id,
            "command": kind, "success": false, "error": "model not available"})],
        "goal" => goal(command, &mut st),
        "set_model" => {
            st.model = (
                command["provider"].as_str().unwrap_or_default().into(),
                command["modelId"].as_str().unwrap_or_default().into(),
            );
            let model = format!("{}/{}", st.model.0, st.model.1);
            st.upstream = st.catalog.get(&model).cloned().flatten();
            vec![response(id, kind, json!({}))]
        }
        "set_thinking_level" => {
            let level = command["level"].as_str();
            st.auto_thinking = level == Some("auto");
            st.thinking = if st.auto_thinking {
                Some("medium".into())
            } else {
                level.map(str::to_owned)
            };
            vec![response(id, kind, json!({}))]
        }
        "extension_ui_response" => Vec::new(),
        _ => vec![response(id, kind, json!({}))],
    }
}

/// The abort ends the turn. A user interrupt leaves the running background job awaited, and OMP
/// folds that job's result in later without starting a turn.
fn abort(id: &Value, st: &mut FakeState) -> Vec<Value> {
    st.streaming = false;
    let mut out = vec![response(id, "abort", json!({}))];
    if std::mem::take(&mut st.abort_awaits) {
        st.awaiting = true;
        out.push(json!({"type": "agent_end", "isTerminal": false,
            "yielded": true, "awaitingAsyncWork": true}));
    }
    out
}

/// A `goal` command: refused while refusals remain (a readback never is), else pause and resume
/// take effect.
fn goal(command: &Value, st: &mut FakeState) -> Vec<Value> {
    let (id, op) = (&command["id"], command["op"].as_str());
    if st.goal_refusals > 0 && op != Some("get") {
        st.goal_refusals -= 1;
        return vec![
            json!({"type": "response", "id": id, "command": "goal", "success": false,
            "error": "There is no paused goal to resume."}),
        ];
    }
    match op {
        Some("pause") => st.goal = Some("paused"),
        Some("resume") => st.goal = Some("active"),
        _ => {}
    }
    vec![response(id, "goal", json!({}))]
}

/// Appends a user entry with `text` to the session file, as OMP does when it takes input in.
fn append_user(file: &std::path::Path, text: &str) {
    use std::io::Write as _;
    let entry = json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}});
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .unwrap();
    writeln!(f, "{entry}").unwrap();
}

/// The `message_end` OMP sends for user input it took in.
fn user_end(text: &str) -> Value {
    json!({"type": "message_end", "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
}

/// The session's bridge: connected with the fake's capability, answering each `model.resolve`
/// with the selector's base model and suffix level, and the level the fake runs.
fn bridge(links: &Arc<Links>, handle: &str, state: Arc<Mutex<FakeState>>) {
    let (session, version, change_proof) = {
        let st = state.lock().unwrap();
        (
            st.session_id.clone(),
            st.resolution_version,
            st.change_proof,
        )
    };
    let (tx, mut rx) = mpsc::channel(16);
    links.connect(handle, Role::Lead, "fake-key", &session);
    let hello = json!({ "session": session, "version": "fake", "model_resolution_version": version, "model_change_proof": change_proof });
    links.open_query(handle, "fake-key", &hello, tx);
    let links = Arc::clone(links);
    let handle = handle.to_owned();
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let item: crate::proto::Response = item;
            let cmd = item.item.unwrap_or_default()["cmd"].clone();
            let selector = cmd["selector"].as_str().unwrap_or_default().to_string();
            let st = state.lock().unwrap();
            let (base, suffix) = match selector.rsplit_once(':') {
                Some((base, level))
                    if crate::config::session::THINKING.contains(&level)
                        && !st.catalog.contains_key(&selector) =>
                {
                    (base, Some(level))
                }
                _ => (selector.as_str(), None),
            };
            let (provider, id) = base.split_once('/').unwrap_or(("", base));
            let (id, upstream) = match id.rsplit_once('@') {
                Some((id, upstream))
                    if provider == "openrouter" && !st.catalog.contains_key(base) =>
                {
                    (id, Some(upstream))
                }
                _ => (id, None),
            };
            let requested = cmd["thinking"].as_str().or(suffix);
            let catalog = st
                .catalog
                .get(&format!("{provider}/{id}"))
                .and_then(Option::as_deref);
            let upstream = upstream.or(catalog);
            let mut reply = json!({ "n": cmd["n"], "model_resolution": { "version": 1,
                "selector": selector, "provider": provider, "id": id,
                "upstream": upstream, "observed_upstream": st.upstream,
                "thinking": { "requested": requested, "observed": st.thinking,
                    "configured": if st.auto_thinking { Some("auto") } else { st.thinking.as_deref() } } } });
            if st.catalog_proof {
                reply["model_resolution"]["catalog_upstream"] = json!(catalog);
            }
            links.answer(&handle, "fake-key", &reply);
        }
    });
}

/// A bridge registry whose session `handle` has the fake bridge of a session that runs the
/// default `fake/primary`, for tests that drive their own rpc peer.
pub(crate) fn bridged(handle: &str) -> Arc<Links> {
    let links = Arc::new(Links::default());
    let state = FakeState {
        session_id: "A".into(),
        file: PathBuf::new(),
        streaming: false,
        model: ("fake".into(), "primary".into()),
        upstream: None,
        catalog: BTreeMap::new(),
        catalog_proof: true,
        extra_usage: false,
        answer_prompts: true,
        write_entries: false,
        goal: None,
        thinking: None,
        auto_thinking: false,
        resolution_version: Some(super::model::VERSION),
        change_proof: true,
        refuse_model: false,
        goal_refusals: 0,
        hold_states: false,
        held: Vec::new(),
        awaiting: false,
        abort_awaits: false,
        steering: Vec::new(),
        follow_ups: Vec::new(),
        answer_queued: true,
    };
    bridge(&links, handle, Arc::new(Mutex::new(state)));
    links
}
