//! The terminal runtime (DESIGN 4.3; HOST-30, HOST-31, EXT-20, EXT-21, EXT-25, EXT-26, EXT-30):
//! OMP runs its own TUI in a Tern block the owner can watch, and the hub controls it through the
//! bridge connection instead of rpc-ui.
//!
//! A start asks `tern new tab` for a block running OMP with the hub socket and single-use token
//! (via `env` on Unix or Cataly's console launcher on Windows) and waits for the bridge hello.
//! From then on the session's [`Port`] holds the connection: events from the bridge move the
//! state, and commands (state, deliver, interrupt, model, goal, form answer, shutdown) go out as
//! numbered items the bridge answers with `bridge.reply`. Dialogs belong to the person at the
//! terminal: approvals block the session and are never answered here; only forms the bridge mirrors
//! may be answered remotely, first answer wins. A link silent for 45 s marks the session lost; the
//! same OMP process reconnecting with the same session restores it.
//!
//! Typed-but-not-submitted text (COORD-14) cannot arise: a delivery is one bridge call into the
//! session it names, never keystrokes on a screen.
//!
//! The state mutex is only ever held for synchronous updates, never across an await.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

use super::dialogs::{
    self, Dialog, DialogKind, Entry, EntryKind, Facts, Goal, GoalStatus, ReadState, RecentOutput,
    Ring, Status,
};
use super::model::{
    ChangeTarget, EffortMode, ModelState, Proof, Resolution, Selection, model_version,
    supports_change_proof,
};
use super::{
    Control, DeliverOutcome, Delivery, EventPage, Role, Runtime, SessionEvent, Snapshot,
    StartError, StartSpec, Started, StopRecord, Timing,
};
use crate::log;
use crate::omp::launch::{Launch, Target};
use crate::omp::superkit;
use crate::proto::Response;
use crate::store::Store;
use crate::sys::command::{self, KILL_GRACE, Output, Spec};
use crate::sys::latency::Latency;
use crate::sys::now_ms;

/// Shown when the terminal runtime is configured but Tern is not installed (HOST req. 92).
pub(crate) const INSTALL_HINT: &str = "the tern runtime is configured but the Tern executable was not \
found; install Tern and put `tern` on PATH, or set [sessions] tern to its absolute path, or set \
[sessions] runtime = \"headless\"";
#[cfg(windows)]
pub(crate) const CONSOLE_ARG: &str = "--internal-tern";
/// A block's launch token is visible in the process list, so it is good for 60 s (DESIGN 4.3).
const TOKEN_LIFE_MS: i64 = 60_000;
/// `tern new` itself.
const TERN_CALL: Duration = Duration::from_secs(10);
/// A command the bridge must answer.
const COMMAND_WAIT: Duration = Duration::from_secs(10);
/// How long a goal create retries OMP's "busy" refusal, and how often.
const GOAL_BUSY_WAIT: Duration = Duration::from_secs(10);
const GOAL_BUSY_STEP: Duration = Duration::from_millis(200);
/// After a shutdown request, how long the hub waits for OMP to go (DESIGN 4.2 close wait).
const CLOSE_WAIT: Duration = Duration::from_secs(15);
/// How long OMP that shut down (or was asked to) has to exit before Tern closes its block.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// A link without any line for this long is lost (DESIGN 4.3, EXT req. 15).
const LOST_AFTER: Duration = Duration::from_secs(45);
/// The bridge takes at most this much text per delivery; longer text goes to a file (EXT req. 25).
const BRIDGE_TEXT_MAX: usize = 64 * 1024;
/// Largest delivery (HOST req. 50).
const TEXT_MAX: usize = 256 * 1024;
/// Kept events (HOST req. 76).
const EVENT_KEEP: usize = 256;
const MESSAGE_CUT: usize = 1536;

/// How the hub opens terminal sessions.
#[derive(Clone)]
pub(crate) struct Tern {
    /// The resolved Tern executable; `None` refuses every start with [`INSTALL_HINT`].
    pub(crate) program: Option<PathBuf>,
    /// The Tern session new blocks open in.
    pub(crate) block_session: Option<String>,
    pub(crate) omp: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) store: Store,
    pub(crate) socket: PathBuf,
    /// Where deliveries over 64 KiB are written for the agent to read.
    pub(crate) spill: PathBuf,
    pub(crate) extra_flags: Vec<String>,
    /// Command sent to the turn's `agent_start` (tern wake latency, hub part).
    pub(crate) agent_start: Latency,
    pub(crate) links: Arc<super::bridge::Links>,
}

impl Tern {
    /// `tern new tab [SESSION] --cwd DIR -- <launcher> CATALY_LAUNCH=.. CATALY_SOCKET=.. omp ..`;
    /// refused when the role's overlay cannot give its pins.
    fn argv(
        &self,
        tern: &Path,
        spec: &StartSpec,
        token: &str,
        package: Option<&Path>,
    ) -> Result<Vec<String>, String> {
        let overlay = crate::omp::launch::overlay_path(&self.state, spec.tool_role());
        let mut pins = crate::omp::launch::policy_env(&overlay)?;
        pins.push(crate::omp::launch::superkit_pin(package.is_some()));
        let omp = Launch {
            exe: &self.omp,
            model: &spec.model,
            thinking: spec.thinking.as_deref(),
            target: &spec.target,
            overlay: &overlay,
            instructions: spec.instructions.as_deref(),
            superkit: package,
            extra: &self.extra_flags,
            role: spec.tool_role(),
        }
        .tui_argv();
        let mut argv = vec![tern.display().to_string(), "new".into(), "tab".into()];
        argv.extend(self.block_session.iter().cloned());
        argv.extend([
            "--json".into(),
            "--cwd".into(),
            spec.cwd.display().to_string(),
            "--".into(),
        ]);
        #[cfg(unix)]
        argv.push("/usr/bin/env".into());
        #[cfg(windows)]
        argv.extend([
            std::env::current_exe()
                .map_err(|e| format!("cannot locate the Tern launcher: {e}"))?
                .display()
                .to_string(),
            CONSOLE_ARG.into(),
        ]);
        argv.extend([
            format!("CATALY_LAUNCH={token}"),
            format!("CATALY_SOCKET={}", self.socket.display()),
        ]);
        // The probe's variables (notifications off, profile overrides), as headless sessions get them,
        // then the overlay's policy pins: the tab inherits the terminal's environment, and OMP ranks
        // a bound variable above `--config` and fills an unset one from `.env` (DESIGN 12.2 A13).
        argv.extend(
            crate::omp::child_env()
                .into_iter()
                .chain(pins)
                .map(|(k, v)| format!("{k}={v}")),
        );
        // Separate the assignments from the executable even if its path contains '='.
        #[cfg(windows)]
        argv.push("--".into());
        argv.extend(omp);
        Ok(argv)
    }

    fn register_port(&self, handle: &str, port: &Arc<Port>) {
        self.links.add_port(handle, Arc::clone(port));
        let links = Arc::clone(&self.links);
        let handle = handle.to_string();
        let mut events = port.events.subscribe();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok((_, SessionEvent::Stopped { .. }))
                    | Err(broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
            links.remove_port(&handle);
        });
    }

    async fn open_block(
        &self,
        tern: &Path,
        spec: &StartSpec,
        token: &str,
        package: Option<&Path>,
    ) -> Result<Option<String>, StartError> {
        // The command may have opened a block before failing to acknowledge it.
        let failed = |detail| StartError::Startup {
            stage: super::startup::StartupStage::Spawn,
            outcome: super::startup::StartupOutcome::Rejected,
            cleanup: super::startup::Cleanup::Unknown,
            detail,
        };
        let argv = self
            .argv(tern, spec, token, package)
            .map_err(StartError::Refused)?;
        let done = command::run(&tern_spec(&argv, Some(&spec.cwd)))
            .await
            .map_err(|error| failed(format!("tern: {error}")))?;
        if done.success() {
            Ok(block_id(&done.stdout))
        } else {
            let error = String::from_utf8_lossy(&done.stderr).trim().to_string();
            Err(failed(format!(
                "tern did not open a block ({:?}): {error}",
                done.exit
            )))
        }
    }
}

fn tern_spec<'a>(argv: &'a [String], cwd: Option<&'a Path>) -> Spec<'a> {
    Spec {
        argv,
        cwd,
        env: &[],
        timeout: TERN_CALL,
        kill_grace: KILL_GRACE,
        output_cap: 64 * 1024,
        output: Output::Capture,
    }
}

/// The block ID `tern new --json` printed (`{"session": 1, "tab": 2, "block": 3}`), if any.
fn block_id(stdout: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let id = value.get("block")?;
    id.as_u64()
        .map(|n| n.to_string())
        .or_else(|| id.as_str().map(str::to_string))
}

impl Runtime for Tern {
    type Session = Session;

    fn kind(&self) -> &'static str {
        "tern"
    }

    async fn start_supervised(
        &self,
        spec: StartSpec,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<Session>, Started), StartError> {
        if *cancel.borrow() {
            return Err(StartError::Refused(
                "terminal startup cancelled before spawn".into(),
            ));
        }
        let deadline = super::startup::stock_deadline(spec.recovery_deadline)?;
        let Some(tern) = self.program.clone() else {
            return Err(StartError::Refused(INSTALL_HINT.into()));
        };
        let role = spec.tool_role();
        let (package, deadline) = super::startup::outside_stock_budget(
            deadline,
            spec.recovery_deadline,
            superkit::LOCAL_PREPARE_LIMIT,
            superkit::selected_for_omp(&self.store, &self.state, role, &self.omp, &mut cancel),
        )
        .await?;
        super::startup::check_spawn_cancel(&cancel)?;
        crate::sys::fs::ensure_private_dir(&self.spill)
            .map_err(|e| StartError::Refused(e.to_string()))?;
        let ownership = Arc::new(
            super::lead::ownership::Ownership::prepare(&self.state, &spec.handle)
                .map_err(StartError::Refused)?,
        );
        ownership
            .identify(spec.expected_id.as_deref(), None)
            .map_err(StartError::Refused)?;
        let token = super::random_hex(16);
        self.links.issue_for(&token, &spec, TOKEN_LIFE_MS);
        let (port, attached) = Port::new(
            &spec,
            self.spill.clone(),
            self.agent_start.clone(),
            LOST_AFTER,
        );
        *port
            .ownership
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&ownership));
        self.register_port(&spec.handle, &port);
        let package = package.as_ref().map(|p| p.path.as_path());
        let block = match self.open_block(&tern, &spec, &token, package).await {
            Ok(block) => block,
            Err(error) => {
                self.links.remove_port(&spec.handle);
                return Err(error);
            }
        };
        port.block.lock().await.clone_from(&block);
        let recorded = match &block {
            Some(block) => ownership.terminal(&tern, block),
            None => Ok(()),
        };
        let (outcome, bound) = if let Err(error) = recorded {
            (super::startup::StartupOutcome::Rejected, Err(error))
        } else {
            tokio::select! {
                biased;
                () = super::startup::cancelled(&mut cancel) =>
                    (super::startup::StartupOutcome::Cancelled, Err("terminal startup cancelled".into())),
                result = tokio::time::timeout_at(deadline, async {
                    attached.await.map_err(|_| "the terminal bridge closed before binding".to_string())?;
                    let pid = port.lock().pid;
                    ownership.spawned(pid).await?;
                    port.bind(&spec).await.inspect(|_| port.share_resolution(&self.links))
                }) => match result {
                    Ok(result) => (super::startup::StartupOutcome::Rejected, result),
                    Err(_) => (super::startup::StartupOutcome::Timeout,
                        Err("no terminal identity binding within the 60 s startup deadline".into())),
                },
            }
        };
        match bound {
            Ok(started) => Ok((Session::new(port, &self.links), started)),
            Err(reason) => {
                self.links.remove_port(&spec.handle);
                let cleanup = port.confirm_exit(Duration::ZERO).await;
                port.record_stop("failed".into(), Some(reason.clone()));
                Err(StartError::Startup {
                    stage: super::startup::StartupStage::Binding,
                    outcome,
                    cleanup,
                    detail: reason,
                })
            }
        }
    }
}

/// The open bridge connection of a terminal session.
struct Wire {
    key: String,
    tx: mpsc::Sender<Response>,
}

// Independent facts about the link and the session; none implies another.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct State {
    wire: Option<Wire>,
    /// Bumped on every attach, so a stale lost timer does nothing.
    generation: u64,
    last_rx: Option<Instant>,
    lost: bool,
    pid: Option<u32>,
    /// The identity bound at start.
    bound: Option<(String, String)>,
    /// The session the bridge says is current (a user may switch).
    current: Option<(String, String)>,
    /// Changes whenever the bridge moves to a different conversation.
    current_revision: u64,
    /// The bridge reported its state since the link came up.
    known: bool,
    idle: bool,
    /// The hub's own interrupt ended the current turn.
    interrupted: bool,
    /// The last turn ended while OMP still ran background work (`awaiting`): OMP starts a turn for
    /// that work when it completes, so the bridge's `idle` alone does not make the session idle.
    awaiting: bool,
    model: Option<String>,
    upstream: Option<String>,
    thinking: Option<String>,
    goal: Option<Goal>,
    fault: Option<String>,
    held: Option<String>,
    asked_model: Option<String>,
    /// Why the attached bridge cannot answer `model.resolve`, when its hello lacks the capability.
    unresolvable: Option<String>,
    change_proof: bool,
    model_facts: bool,
    /// What OMP resolved the expected selector to, as the bridge proved it.
    resolution: Option<super::model::Resolution>,
    stopping: bool,
    stop: Option<StopRecord>,
    dialogs: Vec<Dialog>,
    /// Dialog IDs that are mirrored forms, the only ones the hub may answer.
    forms: HashSet<String>,
    ring: Ring,
    turn_started_ms: Option<i64>,
    /// When the bridge last reported a turn over.
    turn_ended_ms: Option<i64>,
    /// `agent_start` events seen, so a wake's reply can tell whether its turn already began.
    turns: u64,
    wake_written: Option<std::time::Instant>,
    pending: HashMap<u64, oneshot::Sender<Value>>,
    next: u64,
    seq: u64,
    log: VecDeque<(u64, SessionEvent)>,
    updated_ms: i64,
    attached: Option<oneshot::Sender<()>>,
}

/// A model change belongs to one connection and one conversation, including its file.
#[derive(Clone, Copy)]
struct ModelCommand<'a> {
    current: &'a (String, String),
    revision: u64,
    generation: u64,
    target: Option<ChangeTarget<'a>>,
}

impl State {
    /// The hub's own interrupt ended a turn that still awaits background work: OMP starts no turn
    /// for that work, so the session takes input, while the work is not cut off until OMP settles
    /// (HOST req. 62).
    fn background_pending(&self) -> bool {
        self.awaiting && self.interrupted
    }

    /// What the bridge's `idle` means for the hub: OMP's `isIdle` is true while a turn only awaits
    /// background work it starts a turn for later (#434), so that is idle only after the hub's own
    /// interrupt ended the turn.
    fn idle_from(&self, idle: bool) -> bool {
        idle && (!self.awaiting || self.background_pending())
    }

    fn current_id(&self) -> Option<&str> {
        self.current.as_ref().map(|(id, _)| id.as_str())
    }

    fn set_current(&mut self, current: (String, String)) -> bool {
        if self.current.as_ref() == Some(&current) {
            return false;
        }
        self.current = Some(current);
        self.current_revision = self.current_revision.wrapping_add(1);
        self.model = None;
        self.upstream = None;
        self.thinking = None;
        true
    }

    fn check_model_session(&self, command: ModelCommand<'_>) -> Result<(), String> {
        if self.current.as_ref() == Some(command.current)
            && self.current_revision == command.revision
            && self.generation == command.generation
            && self.wire.is_some()
            && self.fault.is_none()
            && !self.stopping
            && self.stop.is_none()
        {
            Ok(())
        } else {
            Err("the session changed".into())
        }
    }
}

/// How often a session whose interrupted turn left background work running asks the bridge whether
/// that work is gone: OMP folds a finished job's result in without a turn, so no event says it
/// ended (HOST req. 62). Nothing is asked once it is gone.
const SETTLE_TICK: Duration = Duration::from_secs(2);

/// The view token: changes with every start (HOST req. 78).
static VIEWS: AtomicU64 = AtomicU64::new(0);

/// The hub's side of one terminal session: the bridge feeds it, [`Session`] reads and drives it.
pub(crate) struct Port {
    handle: String,
    role: Role,
    cwd: String,
    started_ms: i64,
    requested_model: String,
    view: u64,
    spill: PathBuf,
    agent_start: Latency,
    /// A link silent this long marks the session lost (45 s; shorter in tests).
    lost_after: Duration,
    state: Mutex<State>,
    snapshot: watch::Sender<Arc<Snapshot>>,
    events: broadcast::Sender<(u64, SessionEvent)>,
    busy: AtomicBool,
    /// A task asks the bridge whether the background work is gone after the hub's interrupt.
    settling: AtomicBool,
    block: tokio::sync::Mutex<Option<String>>,
    ownership: Mutex<Option<Arc<super::lead::ownership::Ownership>>>,
}

impl std::fmt::Debug for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Port")
    }
}

fn text_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The goal as the bridge reports it from OMP's session modes.
fn goal_from(v: Option<&Value>) -> Option<Goal> {
    let v = v?;
    let status = match v.get("status").and_then(Value::as_str)? {
        "inactive" | "none" => GoalStatus::None,
        "active" => GoalStatus::Active,
        "paused" => GoalStatus::Paused,
        "complete" => GoalStatus::Complete,
        "dropped" => GoalStatus::Dropped,
        "budget-limited" => GoalStatus::Blocked,
        _ => return None,
    };
    Some(Goal {
        status,
        objective: text_of(v, "objective").map(str::to_string),
    })
}

impl Port {
    fn new(
        spec: &StartSpec,
        spill: PathBuf,
        agent_start: Latency,
        lost_after: Duration,
    ) -> (Arc<Self>, oneshot::Receiver<()>) {
        let now = now_ms();
        let (tx, rx) = oneshot::channel();
        let port = Arc::new(Self {
            handle: spec.handle.clone(),
            role: spec.role,
            cwd: spec.cwd.display().to_string(),
            started_ms: now,
            requested_model: spec.model.clone(),
            view: VIEWS.fetch_add(1, Ordering::Relaxed) + 1,
            spill,
            agent_start,
            lost_after,
            state: Mutex::new(State {
                updated_ms: now,
                attached: Some(tx),
                ..State::default()
            }),
            snapshot: watch::channel(Arc::new(Snapshot {
                handle: spec.handle.clone(),
                role: spec.role,
                runtime: "tern",
                cwd: spec.cwd.display().to_string(),
                started_ms: now,
                updated_ms: now,
                status: Status::Unknown,
                input_blocked: true,
                fresh: false,
                pid: None,
                session_id: None,
                session_file: None,
                goal: None,
                model: None,
                upstream: None,
                thinking: None,
                progress: None,
                requested_model: spec.model.clone(),
                turn_started_ms: None,
                turn_ended_ms: None,
                streaming: false,
                background_pending: false,
                reason: None,
                quota_blocked: None,
                fallback: None,
                dialogs: Vec::new(),
                recent: RecentOutput::default(),
                view: 0,
                stop: None,
                last_event: 0,
            }))
            .0,
            events: broadcast::channel(EVENT_KEEP).0,
            busy: AtomicBool::new(false),
            settling: AtomicBool::new(false),
            block: tokio::sync::Mutex::new(None),
            ownership: Mutex::new(None),
        });
        (port, rx)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn status_of(st: &State) -> (Status, bool) {
        let read = st
            .current
            .as_ref()
            .filter(|_| st.wire.is_some() && st.known)
            .map(|(id, file)| ReadState {
                session_id: id.clone(),
                session_file: file.clone(),
                goal: st.goal.clone().unwrap_or(Goal {
                    status: GoalStatus::None,
                    objective: None,
                }),
                settled: st.idle,
                foreground: !st.idle,
                streaming: !st.idle,
                queued: 0,
                model: st.model.clone(),
                thinking: st.thinking.clone(),
                upstream: st.upstream.clone(),
                configured_thinking: None,
                extra_usage: false,
                progress: None,
            });
        dialogs::status(&Facts {
            bound: st.bound.is_some(),
            state: read.as_ref(),
            fault: st.fault.is_some(),
            held: st.held.is_some(),
            stopping: st.stopping || st.stop.is_some(),
            dialogs: !st.dialogs.is_empty(),
            // The bridge's `idle` already carries this: it stays idle only after the hub's own
            // interrupt ended an awaiting turn (HOST req. 62).
            ended: false,
        })
    }

    fn publish(&self, st: &mut State) {
        st.updated_ms = now_ms();
        let (status, input_blocked) = Self::status_of(st);
        let current = st.current.as_ref().filter(|_| st.fault.is_none());
        let snapshot = Snapshot {
            handle: self.handle.clone(),
            role: self.role,
            runtime: "tern",
            cwd: self.cwd.clone(),
            started_ms: self.started_ms,
            updated_ms: st.updated_ms,
            status,
            input_blocked,
            fresh: st.wire.is_some() && st.known,
            pid: st.pid.filter(|_| st.stop.is_none()),
            session_id: current.map(|(id, _)| id.clone()),
            session_file: current.map(|(_, file)| file.clone()),
            goal: st.goal.clone().filter(|_| current.is_some()),
            model: st.model.clone(),
            upstream: st.upstream.clone().filter(|_| current.is_some()),
            thinking: st.thinking.clone().filter(|_| current.is_some()),
            progress: None,
            requested_model: self.requested_model.clone(),
            turn_started_ms: st.turn_started_ms,
            turn_ended_ms: st.turn_ended_ms,
            // The bridge steers only a turn OMP streams: between its start and its end.
            streaming: !st.idle && st.turn_started_ms.is_some(),
            background_pending: st.background_pending(),
            reason: st.fault.clone().or_else(|| st.held.clone()).or_else(|| {
                st.lost
                    .then(|| "lost: the bridge was silent for 45 s".to_string())
            }),
            quota_blocked: None,
            fallback: None,
            dialogs: st.dialogs.clone(),
            recent: st.ring.recent(),
            view: self.view,
            stop: st.stop.clone(),
            last_event: st.seq,
        };
        self.snapshot.send_replace(Arc::new(snapshot));
    }

    fn emit(&self, st: &mut State, event: SessionEvent) {
        st.seq += 1;
        st.log.push_back((st.seq, event.clone()));
        while st.log.len() > EVENT_KEEP {
            st.log.pop_front();
        }
        let _ = self.events.send((st.seq, event));
    }

    fn notice(st: &mut State, text: String) {
        st.ring.push(Entry {
            kind: EntryKind::Notice,
            text,
        });
    }

    /// Confirms the block's OMP gone, giving it `grace` to exit by itself first.
    async fn confirm_exit(&self, grace: Duration) -> super::startup::Cleanup {
        let owner = self
            .ownership
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(owner) = owner else {
            return super::startup::Cleanup::Unknown;
        };
        match owner.close_terminal(grace).await {
            Ok(cleanup) => {
                if let Some(record) = &mut self.lock().stop {
                    record.cleanup = cleanup;
                }
                cleanup
            }
            Err(error) => {
                log::warn(
                    "terminal exit is unconfirmed",
                    &[("handle", &self.handle), ("error", &error)],
                );
                super::startup::Cleanup::Unknown
            }
        }
    }

    fn record_stop(&self, how: String, detail: Option<String>) -> StopRecord {
        let mut st = self.lock();
        if let Some(record) = st.stop.clone() {
            return record;
        }
        let record = StopRecord {
            cleanup: self
                .ownership
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .map_or(super::startup::Cleanup::Unknown, |owner| owner.cleanup()),
            how,
            detail,
            session_id: st.current.as_ref().map(|(id, _)| id.clone()),
            at_ms: now_ms(),
        };
        st.stop = Some(record.clone());
        st.dialogs.clear();
        st.forms.clear();
        st.wire = None;
        for (_, waiter) in st.pending.drain() {
            drop(waiter);
        }
        self.emit(
            &mut st,
            SessionEvent::Stopped {
                record: record.clone(),
            },
        );
        self.publish(&mut st);
        record
    }

    /// A bridge hello for this session (EXT req. 3-5; HOST req. 94, 97). The first one binds the
    /// identity; a reconnect must come from the same OMP process with the same session, unless
    /// the hub authenticated a pending continuation by its reconnect key. Other session changes
    /// end the old identity.
    pub(crate) fn attach(
        self: &Arc<Self>,
        hello: &Value,
        key: &str,
        tx: mpsc::Sender<Response>,
        continuing: bool,
    ) -> Result<(), String> {
        let pid = hello
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok());
        let session = text_of(hello, "session").unwrap_or_default().to_string();
        let file = text_of(hello, "file").unwrap_or_default().to_string();
        let mut st = self.lock();
        if st.stop.is_some() {
            return Err("this session has ended".into());
        }
        if st.bound.is_some() {
            if pid.is_none() || st.pid != pid {
                return Err("a reconnect from another OMP process".into());
            }
            if !continuing && st.current_id() != Some(session.as_str()) {
                drop(st);
                self.record_stop(
                    "exited".into(),
                    Some(format!(
                        "the bridge came back with another session ({session})"
                    )),
                );
                return Err("a different session: the old identity is ended".into());
            }
        } else {
            st.bound = Some((session.clone(), file.clone()));
        }
        st.pid = pid;
        st.set_current((session, file));
        st.wire = Some(Wire {
            key: key.to_string(),
            tx,
        });
        st.generation += 1;
        st.last_rx = Some(Instant::now());
        // A new link needs its own state facts, even if it replaces a link that has not closed yet.
        st.known = false;
        let version = model_version(hello);
        st.unresolvable = version
            .is_none()
            .then(|| super::model::old_bridge(text_of(hello, "version").unwrap_or_default()));
        st.model_facts = version == Some(super::model::FACTS_VERSION);
        st.change_proof = supports_change_proof(hello);
        // The hub's interrupt and the wait for background work outlive the link: only the hello's
        // `async_pending: false` ends them (in `read_facts`), so a reconnect while the job runs, or
        // a bridge that cannot tell, keeps the session busy (HOST req. 62).
        Self::read_facts(&mut st, hello);
        if std::mem::take(&mut st.lost) {
            Self::notice(&mut st, "the bridge reconnected".into());
            self.emit(&mut st, SessionEvent::LinkRestored);
        }
        if let Some(waiter) = st.attached.take() {
            let _ = waiter.send(());
        }
        self.publish(&mut st);
        let waiting = st.background_pending();
        drop(st);
        if waiting {
            self.watch_settle();
        }
        Ok(())
    }

    /// Idle, model, thinking and goal from a hello, snapshot or state answer, and whether the
    /// session's background work is still pending (`async_pending`, from the extension's job
    /// snapshot). A bridge without that answer leaves the wait to the turn events.
    fn read_facts(st: &mut State, v: &Value) {
        if v.get("async_pending").and_then(Value::as_bool) == Some(false) {
            // OMP holds no background work: the turn that waited for it is over for good.
            st.awaiting = false;
            st.interrupted = false;
        }
        if let Some(idle) = v.get("idle").and_then(Value::as_bool) {
            let idle = st.idle_from(idle);
            st.idle = idle;
            st.known = true;
            // A turn whose end the bridge did not report (it ended while the link was down).
            if idle && st.turn_started_ms.take().is_some() {
                st.turn_ended_ms = Some(now_ms());
            }
        }
        if let Some(model) = text_of(v, "model") {
            st.model = Some(model.to_string());
        }
        st.upstream = text_of(v, "upstream").map(str::to_owned);
        st.thinking = text_of(v, "thinking").map(str::to_string);
        if let Some(goal) = goal_from(v.get("goal")) {
            st.goal = Some(goal);
        }
    }

    /// The connection with `key` closed; the session is lost unless the bridge is back within 45 s
    /// of its last line (HOST req. 97).
    pub(crate) fn detach(self: &Arc<Self>, key: &str) {
        let (generation, due) = {
            let mut st = self.lock();
            if st.wire.as_ref().is_none_or(|w| w.key != key) {
                return;
            }
            st.wire = None;
            st.known = false;
            for (_, waiter) in st.pending.drain() {
                drop(waiter);
            }
            self.publish(&mut st);
            (
                st.generation,
                st.last_rx.unwrap_or_else(Instant::now) + self.lost_after,
            )
        };
        let port = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(due).await;
            let owner = port
                .ownership
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let ended = if let Some(owner) = owner {
                match owner.exited().await {
                    Ok(cleanup) if cleanup.confirmed() => match owner.finished(cleanup) {
                        Ok(()) => true,
                        Err(error) => {
                            log::warn("terminal exit receipt not recorded", &[("error", &error)]);
                            false
                        }
                    },
                    Ok(_) => false,
                    Err(error) => {
                        log::warn("terminal process exit is unknown", &[("error", &error)]);
                        false
                    }
                }
            } else {
                false
            };
            let mut st = port.lock();
            if st.generation != generation || st.wire.is_some() || st.stop.is_some() || st.lost {
                return;
            }
            if ended {
                drop(st);
                port.record_stop(
                    "exited".into(),
                    Some("the terminal's recorded OMP process exited".into()),
                );
                return;
            }
            st.lost = true;
            log::warn("tern session lost", &[("handle", &port.handle)]);
            Self::notice(&mut st, "the bridge was silent for 45 s".into());
            port.emit(&mut st, SessionEvent::LinkLost);
            port.publish(&mut st);
        });
    }

    /// One `agent_end`: OMP's flags, and the turn the hub's own interrupt ended, which OMP will
    /// not resume for the background work it waits on (HOST req. 62).
    fn turn_end(&self, st: &mut State, params: &Value) {
        let will_continue = params.get("will_continue").and_then(Value::as_bool) == Some(true);
        let awaiting = params.get("awaiting").and_then(Value::as_bool) == Some(true);
        st.awaiting = awaiting;
        st.idle = !will_continue || st.background_pending();
        st.turn_started_ms = None;
        st.turn_ended_ms = Some(now_ms());
        self.emit(
            st,
            SessionEvent::TurnEnded {
                will_continue,
                awaiting,
                at_ms: now_ms(),
            },
        );
        if st.idle {
            self.emit(st, SessionEvent::Quiet);
        }
    }

    /// Any line from the bridge keeps the link alive.
    pub(crate) fn heard(&self) {
        self.lock().last_rx = Some(Instant::now());
    }

    /// One `bridge.reply` to a numbered command.
    pub(crate) fn reply(&self, params: &Value) {
        let n = params.get("n").and_then(Value::as_u64).unwrap_or(0);
        let waiter = {
            let mut st = self.lock();
            st.last_rx = Some(Instant::now());
            st.pending.remove(&n)
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(params.clone());
        }
    }

    /// One `bridge.event` (or `bridge.switch`) from the session's main agent.
    pub(crate) fn event(self: &Arc<Self>, params: &Value) {
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("session_switch");
        let mut st = self.lock();
        st.last_rx = Some(Instant::now());
        match kind {
            "snapshot" => {
                if text_of(params, "session").is_some_and(|id| st.current_id() != Some(id)) {
                    return;
                }
                Self::read_facts(&mut st, params);
            }
            "agent_start" => {
                st.idle = false;
                // A new turn is OMP's own: neither the hub's interrupt nor a wait for background
                // work says anything about it.
                st.interrupted = false;
                st.awaiting = false;
                st.turns = st.turns.wrapping_add(1);
                st.turn_started_ms = Some(now_ms());
                if let Some(written) = st.wake_written.take() {
                    self.agent_start.record(written.elapsed());
                }
                self.emit(&mut st, SessionEvent::TurnStarted);
            }
            "agent_end" => self.turn_end(&mut st, params),
            "message_end" => self.message(&mut st, params),
            "tool_approval_requested" | "plan_review_requested" => {
                // Belongs to the person at the terminal: blocks, never answerable here (HOST req. 96).
                let id = text_of(params, "call").unwrap_or(kind).to_string();
                let dialog = Dialog {
                    id,
                    title: text_of(params, "tool").map(str::to_string),
                    message: None,
                    kind: DialogKind::Unsupported,
                    options: None,
                    secret: false,
                    questions: None,
                    html: None,
                };
                st.dialogs.retain(|d| d.id != dialog.id);
                st.dialogs.push(dialog.clone());
                self.emit(&mut st, SessionEvent::DialogOpened { dialog });
            }
            "tool_approval_resolved" | "plan_review_resolved" | "form_closed" => {
                let id = text_of(params, "call").unwrap_or(kind).to_string();
                self.close_dialog(&mut st, &id);
            }
            "goal_updated" => {
                st.goal = goal_from(Some(params));
            }
            "session_switch" | "session_branch" | "session_tree" | "session_current" => {
                if let (Some(id), Some(file)) =
                    (text_of(params, "session"), text_of(params, "file"))
                    && st.set_current((id.to_string(), file.to_string()))
                {
                    Self::notice(&mut st, format!("the terminal moved to session {id}"));
                }
            }
            "session_clear" => Self::notice(&mut st, "the transcript was cleared".into()),
            "session_shutdown" => {
                let asked = st.stopping;
                drop(st);
                let how = if asked { "clean" } else { "exited" };
                if self
                    .ownership
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some()
                {
                    let port = Arc::clone(self);
                    tokio::spawn(async move {
                        port.confirm_exit(EXIT_GRACE).await;
                        port.record_stop(
                            how.into(),
                            Some("OMP in the Tern block shut down".into()),
                        );
                    });
                } else {
                    self.record_stop(how.into(), Some("OMP in the Tern block shut down".into()));
                }
                return;
            }
            _ => return,
        }
        let waiting = st.background_pending();
        self.publish(&mut st);
        drop(st);
        if waiting {
            // OMP starts no turn for the work it left running: the bridge is asked until it says
            // the work is gone (HOST req. 62).
            self.watch_settle();
        }
    }

    fn close_dialog(&self, st: &mut State, id: &str) {
        let before = st.dialogs.len();
        st.dialogs.retain(|d| d.id != id);
        st.forms.remove(id);
        if st.dialogs.len() != before {
            self.emit(st, SessionEvent::DialogClosed { id: id.to_string() });
        }
    }

    fn message(&self, st: &mut State, params: &Value) {
        let role = text_of(params, "role").unwrap_or_default().to_string();
        let raw = text_of(params, "text").unwrap_or_default();
        // Masked whole first, so a clip never splits a secret from the marker that identifies it.
        let clean = crate::sys::secrets::mask(&dialogs::clean(raw)).into_owned();
        let kept = dialogs::last_units(&clean, MESSAGE_CUT).to_string();
        let truncated = kept.len() < clean.len()
            || params.get("truncated").and_then(Value::as_bool) == Some(true);
        if role == "assistant" && !kept.trim().is_empty() {
            st.ring.push(Entry {
                kind: EntryKind::Assistant,
                text: kept.clone(),
            });
        }
        self.emit(
            st,
            SessionEvent::Message {
                role,
                text: kept,
                truncated,
            },
        );
    }

    /// A form the bridge offers to mirror (EXT req. 42): the `ask` tool's questions become an ask
    /// dialog the relays may post; anything malformed stays local only.
    pub(crate) fn form(&self, params: &Value) -> Value {
        let Some(call) = text_of(params, "call") else {
            return json!({ "mirrored": false });
        };
        let questions: Vec<_> = params
            .pointer("/input/questions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(dialogs::question_of)
            .collect();
        let mut st = self.lock();
        st.last_rx = Some(Instant::now());
        if questions.is_empty() || st.stop.is_some() {
            return json!({ "mirrored": false });
        }
        let dialog = Dialog {
            id: call.to_string(),
            title: None,
            message: None,
            kind: DialogKind::Ask,
            options: None,
            secret: false,
            questions: Some(questions),
            html: None,
        };
        st.dialogs.retain(|d| d.id != call);
        st.dialogs.push(dialog.clone());
        st.forms.insert(call.to_string());
        self.emit(&mut st, SessionEvent::DialogOpened { dialog });
        self.publish(&mut st);
        json!({ "mirrored": true })
    }

    /// Sends one numbered command and waits for its reply; `Err` when nothing came back.
    async fn command(&self, op: &str, fields: Value) -> Result<Value, String> {
        self.command_for(op, fields, None).await
    }

    /// Reads the bridge's state again: its idle, the model, thinking and goal it reports, and
    /// whether async work is still pending. A late answer for another conversation changes nothing,
    /// and one overtaken by a turn start loses its `idle`.
    async fn poll_state(&self) -> Result<(), String> {
        let (turns, revision, generation) = {
            let st = self.lock();
            (st.turns, st.current_revision, st.generation)
        };
        let mut reply = self.command("state", json!({})).await?;
        let mut st = self.lock();
        if st.current_revision != revision || st.generation != generation {
            return Err("the session changed".into());
        }
        if let Some(reason) = text_of(&reply, "refused").map(str::to_string) {
            return Err(reason);
        }
        if st.turns != turns
            && let Some(fields) = reply.as_object_mut()
        {
            fields.remove("idle");
        }
        if let (Some(id), Some(file)) = (text_of(&reply, "session"), text_of(&reply, "file")) {
            st.set_current((id.to_string(), file.to_string()));
            st.model = text_of(&reply, "model").map(str::to_owned);
        }
        Self::read_facts(&mut st, &reply);
        self.publish(&mut st);
        Ok(())
    }

    /// Asks the bridge, at [`SETTLE_TICK`], whether the background work is gone, until it says so
    /// or the session stops; while the link is down an ask fails at once and the next tick asks
    /// again. One task at a time, and none without work pending (HOST req. 62).
    fn watch_settle(self: &Arc<Self>) {
        if self.settling.swap(true, Ordering::AcqRel) {
            return;
        }
        let port = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SETTLE_TICK).await;
                {
                    let st = port.lock();
                    if !st.background_pending() || st.stop.is_some() {
                        break;
                    }
                }
                let _ = port.poll_state().await;
            }
            port.settling.store(false, Ordering::Release);
        });
    }

    async fn command_for(
        &self,
        op: &str,
        mut fields: Value,
        model: Option<ModelCommand<'_>>,
    ) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let (wire, n) = {
            let mut st = self.lock();
            if let Some(model) = model {
                st.check_model_session(model)?;
            }
            let Some(wire) = st.wire.as_ref().map(|w| w.tx.clone()) else {
                return Err("the bridge is not connected".into());
            };
            st.next += 1;
            let n = st.next;
            st.pending.insert(n, tx);
            if let Some(map) = fields.as_object_mut() {
                map.insert("n".into(), json!(n));
                map.insert("op".into(), json!(op));
                if let Some(model) = model {
                    let (id, file) = model.current;
                    map.insert("session".into(), json!(id));
                    map.insert("file".into(), json!(file));
                } else if let Some(id) = st.current_id() {
                    map.entry("session").or_insert_with(|| json!(id));
                }
            }
            (wire, n)
        };
        let send_error = "the bridge connection did not take the command";
        let sent = timeout(COMMAND_WAIT, async {
            let permit = wire.reserve().await.map_err(|_| send_error.to_string())?;
            // The bridge queue can fill while the selected conversation or authority changes.
            if let Some(model) = model {
                self.lock().check_model_session(model)?;
                if let Some(target) = model.target {
                    target.authorize()?;
                }
            }
            permit.send(Response::item(0, json!({ "cmd": fields })));
            Ok(())
        })
        .await
        .unwrap_or_else(|_| Err(send_error.into()));
        if let Err(reason) = sent {
            self.lock().pending.remove(&n);
            return Err(reason);
        }
        if let Ok(Ok(reply)) = timeout(COMMAND_WAIT, rx).await {
            return Ok(reply);
        }
        self.lock().pending.remove(&n);
        Err(format!("the bridge did not answer {op} within 10 s"))
    }

    /// The identity check of a start (HOST req. 26-27): a resume must bind the session asked for,
    /// and a model other than the one OMP resolves the selector to holds the session, as does a
    /// bridge too old to say (unverified, at once and without a query).
    async fn bind(&self, spec: &StartSpec) -> Result<Started, String> {
        let (id, file) = {
            let st = self.lock();
            let (id, file) = st.bound.clone().ok_or("no identity in the hello")?;
            if id.is_empty() || !Path::new(&file).is_absolute() {
                return Err(
                    "the bridge reported no session ID or no absolute transcript path".into(),
                );
            }
            if let (Some(expected), Target::Resume(want)) = (&spec.expected_id, &spec.target) {
                let same = std::fs::canonicalize(&file).ok() == std::fs::canonicalize(want).ok();
                if &id != expected || !same {
                    return Err(format!(
                        "OMP resumed a different session: expected {expected} at {}, got {id} at {file}",
                        want.display()
                    ));
                }
            }
            (id, file)
        };
        let (proof, reply) = self
            .resolve_model(Selection::Resolve {
                selector: &spec.model,
                thinking: spec.thinking.as_deref(),
            })
            .await?;
        let mut st = self.lock();
        let held = match proof {
            Proof::Resolved(mut r) => {
                let held = if r.reports_facts() {
                    let observed = ModelState::from_bridge(&reply, None);
                    if r.matches_model(observed) {
                        r.launch_mode = r.requested.as_deref().map(EffortMode::from_level);
                    }
                    let live = ModelState::from_bridge(&reply, r.launch_mode);
                    st.model = live.model.map(str::to_owned);
                    st.upstream = live.upstream.map(str::to_owned);
                    st.thinking = live.effective.map(str::to_owned);
                    r.record_readback(live);
                    r.judge(live)
                } else {
                    let mut live = r.bridge_state(st.model.as_deref());
                    if r.requested.as_deref() != Some("auto") {
                        // A legacy bridge can see a restored journal before the launch override.
                        live.configured = None;
                    }
                    r.judge(live)
                };
                st.resolution = Some(r);
                held
            }
            unverified @ Proof::Unverified(_) => unverified.hold(ModelState::default()),
        };
        st.held.clone_from(&held);
        self.publish(&mut st);
        Ok(Started {
            session_id: id,
            file,
            model: st.model.clone(),
            pid: st.pid,
            held,
        })
    }

    /// Hands what the bridge proved about the model to the registry, for the lane barrier.
    fn share_resolution(&self, links: &super::bridge::Links) {
        if let Some(r) = self.lock().resolution.clone() {
            links.resolved(&self.handle, r);
        }
    }

    /// What OMP in this session makes of `selector`, asked with the read-only `model.resolve`;
    /// a bridge whose hello lacks the capability is unverified without a query.
    async fn resolve_model(&self, selection: Selection<'_>) -> Result<(Proof, Value), String> {
        if let Some(why) = self.lock().unresolvable.clone() {
            return Ok((Proof::Unverified(why), Value::Null));
        }
        let (revision, generation) = {
            let st = self.lock();
            (st.current_revision, st.generation)
        };
        let reply = self
            .command("model.resolve", Value::Object(selection.resolve_fields()))
            .await?;
        let st = self.lock();
        if (st.current_revision, st.generation) != (revision, generation) {
            return Err("the session changed".into());
        }
        Ok((selection.proof(&reply)?, reply))
    }

    /// Text for the bridge: at most 64 KiB, the rest written to a file the agent is pointed at.
    fn fit(&self, text: String, id: &str) -> Result<String, String> {
        if text.len() <= BRIDGE_TEXT_MAX {
            return Ok(text);
        }
        let path = self.spill.join(format!("delivery-{id}.txt"));
        crate::sys::fs::write_atomic(&path, text.as_bytes()).map_err(|e| e.to_string())?;
        Ok(format!(
            "[cataly:{id}]\nThis message is over 64 KiB; read it from {}.",
            path.display()
        ))
    }
}

/// A terminal session.
pub(crate) struct Session {
    port: Arc<Port>,
    /// The registry the lane model barrier reads; a confirmed model change is recorded there.
    links: Arc<super::bridge::Links>,
}

/// Clears the busy flag when an operation ends.
struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Session {
    fn new(port: Arc<Port>, links: &Arc<super::bridge::Links>) -> Arc<Self> {
        Arc::new(Self {
            port,
            links: Arc::clone(links),
        })
    }

    fn begin(&self) -> Result<Busy<'_>, String> {
        if self.port.busy.swap(true, Ordering::AcqRel) {
            return Err(super::CHANGE_IN_FLIGHT.into());
        }
        Ok(Busy(&self.port.busy))
    }

    fn refused(reply: &Value) -> Option<String> {
        text_of(reply, "refused").map(str::to_string)
    }

    async fn preflight_model(
        &self,
        selection: Selection<'_>,
        facts_version: bool,
        launch: Option<EffortMode>,
    ) -> Result<Resolution, String> {
        let (proof, facts) = self.port.resolve_model(selection).await?;
        let resolution = proof.require()?;
        if resolution.reports_facts() != facts_version {
            return Err("the bridge did not provide a current model proof".into());
        }
        if facts_version
            && resolution.requested.as_deref() == Some("auto")
            && EffortMode::from_bridge(&facts, launch).is_none()
        {
            return Err("OMP has not recorded the configured thinking setting, so the change cannot be verified".into());
        }
        Ok(resolution)
    }
}

impl Control for Session {
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.port.snapshot.borrow())
    }

    fn states(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.port.snapshot.subscribe()
    }

    fn subscribe(&self) -> broadcast::Receiver<(u64, SessionEvent)> {
        self.port.events.subscribe()
    }

    fn events_after(&self, after: u64, limit: usize) -> EventPage {
        let st = self.port.lock();
        let oldest = st.log.front().map_or(st.seq + 1, |(n, _)| *n);
        EventPage {
            missed: after + 1 < oldest,
            events: st
                .log
                .iter()
                .filter(|(n, _)| *n > after)
                .take(limit.clamp(1, super::headless::EVENT_PAGE))
                .cloned()
                .collect(),
        }
    }

    fn alive(&self) -> bool {
        self.port.lock().stop.is_none()
    }

    async fn refresh(&self) -> Result<(), String> {
        self.port.poll_state().await
    }

    async fn deliver(&self, d: Delivery) -> DeliverOutcome {
        let snapshot = self.snapshot();
        let _busy = match self.begin() {
            Ok(busy) => busy,
            Err(why) => return DeliverOutcome::NotReady(snapshot.status, why),
        };
        let status = snapshot.status;
        let why = if snapshot.input_blocked {
            Some("input is blocked".to_string())
        } else if snapshot.session_id.as_deref() != Some(d.expected_session.as_str()) {
            Some(format!(
                "the session is not the expected {}",
                d.expected_session
            ))
        } else if d.text.trim().is_empty() {
            Some("the text is blank".into())
        } else {
            None
        };
        if let Some(why) = why {
            return DeliverOutcome::NotReady(status, why);
        }
        match snapshot.goal.as_ref().map(|goal| goal.status) {
            Some(GoalStatus::Paused) => {
                return DeliverOutcome::NotReady(status, "the goal is paused".into());
            }
            Some(GoalStatus::Blocked) => {
                return DeliverOutcome::NotReady(
                    status,
                    "the goal is blocked by its budget".into(),
                );
            }
            None
            | Some(
                GoalStatus::None | GoalStatus::Active | GoalStatus::Complete | GoalStatus::Dropped,
            ) => {}
        }
        if d.text.len() > TEXT_MAX {
            return DeliverOutcome::TooLarge("text over 256 KiB".into());
        }
        let timing_ok = match d.timing {
            Timing::Idle => status == Status::Idle,
            Timing::Working => status == Status::Working,
            Timing::Any => matches!(status, Status::Idle | Status::Working),
        };
        if !timing_ok {
            return DeliverOutcome::wrong_timing(status);
        }
        let idle = status == Status::Idle;
        if d.steer && idle {
            return DeliverOutcome::Refused("no running turn to steer".into());
        }
        let id =
            super::inbox::delivery_id(&d.text).map_or_else(|| super::random_hex(8), str::to_string);
        let text = match self.port.fit(d.text, &id) {
            Ok(text) => text,
            Err(e) => return DeliverOutcome::Refused(format!("spill file: {e}")),
        };
        let mode = if d.steer { "steer" } else { "wake" };
        let turn_started = idle && !d.steer;
        let written = std::time::Instant::now();
        let turns = {
            let mut st = self.port.lock();
            st.wake_written = turn_started.then_some(written);
            st.turns
        };
        let fields = json!({ "id": id, "text": text, "mode": mode, "session": d.expected_session });
        let outcome = match self.port.command("deliver", fields).await {
            Ok(reply) => match Self::refused(&reply) {
                // The user is switching or another session is current: kept pending (PATCH-01 rule 7).
                Some(r) if r == "not current" => DeliverOutcome::NotReady(status, r),
                Some(r) => DeliverOutcome::Refused(r),
                None => DeliverOutcome::Delivered {
                    turn_started,
                    written: Some(written),
                },
            },
            Err(e) => DeliverOutcome::InDoubt(format!("delivery unconfirmed, do not resend: {e}")),
        };
        // OMP stores the delivery before its turn starts, so a wake whose `agent_start` has not
        // arrived yet (events and replies share the connection, in order) is working, not idle.
        let mut st = self.port.lock();
        match &outcome {
            DeliverOutcome::Delivered {
                turn_started: true, ..
            } if st.turns == turns => {
                st.idle = false;
                self.port.publish(&mut st);
            }
            DeliverOutcome::Delivered { .. } => {}
            _ => st.wake_written = None,
        }
        drop(st);
        outcome
    }

    async fn interrupt(&self, turn: Option<i64>) -> Result<String, String> {
        // The terminal's bridge takes its commands in a queue and names no turn, so the turn a
        // command would reach cannot be held to the one meant: a named turn is refused here.
        if turn.is_some() {
            return Err(
                "a terminal session's turn cannot be named; stop it at its terminal".into(),
            );
        }
        let _busy = self.begin()?;
        // Set before the command: the turn's `agent_end` may follow the reply, and it must know the
        // hub stopped this turn (HOST req. 62). An earlier interrupt's mark is put back whenever
        // this one aborts nothing: a second interrupt of the same turn must not release it (#486).
        let was = std::mem::replace(&mut self.port.lock().interrupted, true);
        let reply = match self.port.command("interrupt", json!({})).await {
            Ok(reply) => reply,
            Err(e) => {
                self.port.lock().interrupted = was;
                return Err(e);
            }
        };
        if let Some(r) = Self::refused(&reply) {
            self.port.lock().interrupted = was;
            return Err(r);
        }
        if reply.get("idle").and_then(Value::as_bool) == Some(true) {
            // Nothing was aborted. The bridge's idle clears a working state the hub still held (a
            // turn end it never read), unless a turn only awaits background work: OMP starts a turn
            // for that work when it completes, so it stays working (#434).
            let mut st = self.port.lock();
            st.interrupted = was;
            if !st.awaiting {
                st.interrupted = false;
                st.idle = true;
                if st.turn_started_ms.take().is_some() {
                    st.turn_ended_ms = Some(now_ms());
                }
                self.port.publish(&mut st);
            }
            return Ok("idle".into());
        }
        Ok("interrupted".into())
    }

    async fn resolve_model(
        &self,
        selector: &str,
        thinking: Option<&str>,
    ) -> Result<Resolution, String> {
        self.port
            .resolve_model(Selection::Resolve { selector, thinking })
            .await?
            .0
            .require()
    }

    /// Sets the model and requested effort through the terminal extension and uses its readback.
    async fn set_model_for(
        &self,
        selector: &str,
        target: Option<ChangeTarget<'_>>,
    ) -> Result<Resolution, String> {
        let _busy = self.begin()?;
        let exact = target.is_some();
        let selection = Selection::Change { selector, exact };
        let (current, revision, generation, facts, launch) = {
            let st = self.port.lock();
            if let Some(target) = target {
                target.check_session(st.current_id())?;
            }
            if Port::status_of(&st).0 != Status::Idle {
                return Err("refused while a turn is running".into());
            }
            if let Some(why) = &st.unresolvable {
                return Err(format!("model unverified: {why}; nothing was changed"));
            }
            selection.check_bridge(st.change_proof)?;
            (
                st.current.clone().ok_or("the session changed")?,
                st.current_revision,
                st.generation,
                st.model_facts,
                st.resolution.as_ref().and_then(|r| r.launch_mode),
            )
        };
        let command = ModelCommand {
            current: &current,
            revision,
            generation,
            target,
        };
        let mut r = self.preflight_model(selection, facts, launch).await?;
        let fields = if facts {
            r.terminal_command()
        } else {
            json!({ "model": selector, "exact": exact })
        };
        let reply = self
            .port
            .command_for("model", fields, Some(command))
            .await?;
        if let Some(r) = Self::refused(&reply) {
            return Err(r);
        }
        let observed = text_of(&reply, "model");
        if facts {
            if let Some(why) = text_of(&reply, "model_unverified") {
                return Err(format!("model unverified: {why}"));
            }
            r.record_readback(ModelState::from_bridge(&reply, launch));
        } else {
            let reported = Proof::from_reply(&reply)?.require()?;
            r.record_readback(reported.bridge_state(observed));
        }
        let mut st = self.port.lock();
        // The terminal may have switched after the bridge applied and sent the model reply.
        st.check_model_session(command)?;
        st.model = observed.map(str::to_owned);
        st.upstream.clone_from(&r.observed_upstream);
        st.thinking.clone_from(&r.observed);
        st.asked_model = Some(selector.to_string());
        if let Some(model) = observed {
            self.port.emit(
                &mut st,
                SessionEvent::ModelChanged {
                    model: model.to_owned(),
                },
            );
        }
        self.port.publish(&mut st);
        if let Some(reason) = r.judge(r.bridge_state(observed)) {
            return Err(format!("after asking for {selector}: {reason}"));
        }
        if facts && r.requested.is_some() && r.configured.is_none() {
            return Err(
                "model unverified: OMP did not report its configured thinking setting".into(),
            );
        }
        // Only a confirmed change moves the pin the lane barrier holds turns to.
        r.launch_mode = launch;
        st.resolution = Some(r.clone());
        self.links.resolved(&self.port.handle, r.clone());
        Ok(r)
    }

    /// `create` enters OMP's goal mode with the objective, `pause` and `resume` move it (TUI session
    /// modes). OMP refuses a change "busy" while a turn runs or its saved modes are restored after
    /// start; a create, which comes while the session is idle, retries that for up to 10 s.
    async fn goal(&self, op: &str, objective: Option<&str>) -> Result<Goal, String> {
        let action = match op {
            "get" => None,
            "create" => Some("enter"),
            "pause" | "resume" => Some(op),
            _ => {
                return Err(format!(
                    "goal {op}: a terminal session takes create, pause and resume from the hub"
                ));
            }
        };
        if let Some(action) = action {
            let _busy = self.begin()?;
            let fields = json!({ "action": action, "objective": objective });
            let until = Instant::now() + GOAL_BUSY_WAIT;
            let reply = loop {
                let reply = self.port.command("goal", fields.clone()).await?;
                match Self::refused(&reply) {
                    Some(r)
                        if r.starts_with("busy") && op == "create" && Instant::now() < until =>
                    {
                        tokio::time::sleep(GOAL_BUSY_STEP).await;
                    }
                    Some(r) => return Err(r),
                    None => break reply,
                }
            };
            let mut st = self.port.lock();
            if let Some(goal) = goal_from(reply.get("goal")) {
                st.goal = Some(goal);
            }
            self.port.publish(&mut st);
        } else {
            self.refresh().await?;
        }
        self.snapshot()
            .goal
            .clone()
            .ok_or_else(|| "the goal was not reported".into())
    }

    async fn resume_paused_goal(&self, target: &Snapshot) -> Result<Goal, String> {
        let _busy = self.begin()?;
        let (current, revision, generation) = {
            let st = self.port.lock();
            let current = st.current.as_ref().ok_or("the Tern session is not bound")?;
            if self.port.view != target.view
                || Some(current.0.as_str()) != target.session_id.as_deref()
                || Some(current.1.as_str()) != target.session_file.as_deref()
                || Port::status_of(&st) != (Status::Idle, false)
                || !st
                    .goal
                    .as_ref()
                    .is_some_and(|g| g.status == GoalStatus::Paused)
            {
                return Err("the selected Tern goal is no longer idle and paused".into());
            }
            (current.clone(), st.current_revision, st.generation)
        };
        let bound = ModelCommand {
            current: &current,
            revision,
            generation,
            target: None,
        };
        let reply = self
            .port
            .command_for("resume_paused_goal", json!({}), Some(bound))
            .await?;
        if let Some(reason) = Self::refused(&reply) {
            return Err(reason);
        }
        let goal = goal_from(reply.get("goal")).ok_or("the goal was not reported")?;
        let mut st = self.port.lock();
        st.check_model_session(bound)?;
        st.goal = Some(goal.clone());
        self.port.publish(&mut st);
        Ok(goal)
    }

    async fn answer(
        &self,
        session_id: &str,
        dialog_id: &str,
        answer: &Value,
    ) -> Result<(), String> {
        let dialog = {
            let st = self.port.lock();
            if st.current.as_ref().map(|(id, _)| id.as_str()) != Some(session_id) {
                return Err("not the current session".into());
            }
            if !st.forms.contains(dialog_id) {
                return Err(
                    "a dialog in a terminal session belongs to the person at the terminal".into(),
                );
            }
            st.dialogs
                .iter()
                .find(|d| d.id == dialog_id)
                .cloned()
                .ok_or("no such dialog")?
        };
        let frame =
            dialogs::answer_frame(&dialog, answer).ok_or("not a valid answer to this form")?;
        let reply = self
            .port
            .command(
                "form",
                json!({ "call": dialog_id, "answer": frame.to_map() }),
            )
            .await?;
        if let Some(r) = Self::refused(&reply) {
            return Err(r);
        }
        let mut st = self.port.lock();
        self.port.close_dialog(&mut st, dialog_id);
        self.port.publish(&mut st);
        Ok(())
    }

    fn accept_model(&self) -> Result<(), String> {
        let mut st = self.port.lock();
        if st.held.take().is_none() {
            return Err("the session is not held".into());
        }
        self.port.publish(&mut st);
        Ok(())
    }

    async fn close(&self, force: bool) -> Result<StopRecord, String> {
        let stopped = self.port.lock().stop.clone();
        if let Some(mut record) = stopped {
            record.cleanup = self.port.confirm_exit(EXIT_GRACE).await;
            return Ok(record);
        }
        let _busy = self.begin()?;
        let reply = self
            .port
            .command("shutdown", json!({ "force": force }))
            .await;
        match reply {
            Ok(r) => {
                if let Some(why) = Self::refused(&r) {
                    return Err(why);
                }
            }
            Err(e) if self.port.lock().wire.is_some() => return Err(e),
            Err(_) => {}
        }
        self.port.lock().stopping = true;
        let mut states = self.states();
        let gone = timeout(CLOSE_WAIT, async {
            loop {
                if states.borrow_and_update().stop.is_some() {
                    return;
                }
                let detached = self.port.lock().wire.is_none();
                if detached || states.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        let detail = gone
            .is_err()
            .then(|| "OMP did not go within 15 s".to_string());
        self.port.confirm_exit(EXIT_GRACE).await;
        Ok(self.port.record_stop("clean".into(), detail))
    }
}

#[cfg(test)]
mod tests;
