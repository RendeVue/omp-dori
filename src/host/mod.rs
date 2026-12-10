//! The session host (DESIGN 4; HOST-01 to HOST-29): the `Runtime` trait with its headless
//! implementation, the session actor, the per-target inbox with delivery confirmation from session
//! files, and the standing lead.
//!
//! `Runtime::start_supervised` returns a session handle implementing [`Control`]; the terminal runtime of
//! milestone 6 implements the same two traits over the bridge connection instead of rpc-ui.

pub(crate) mod bridge;
pub(crate) mod dialogs;
pub(crate) mod headless;
pub(crate) mod hosted;
pub(crate) mod inbox;
pub(crate) mod lead;
pub(crate) mod model;
#[path = "lead/startup.rs"]
pub(crate) mod startup;
pub(crate) mod tern;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(feature = "voice")]
pub(crate) mod voice;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

pub(crate) use dialogs::{Dialog, Goal, RecentOutput, Status};

/// An interrupt's refusal when no turn runs.
pub(crate) const NOTHING_TO_INTERRUPT: &str = "nothing to interrupt";

/// The turn a session runs (one waiting on a dialog included), named by its start time, so an
/// interrupt can be held to the turn it was meant for; `None` when it runs none or OMP has not
/// reported its start.
pub(crate) fn running_turn(snap: &Snapshot) -> Option<i64> {
    snap.in_turn().then_some(snap.turn_started_ms).flatten()
}

use crate::omp::launch::Target;

/// What a session is for (HOST req. 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    Lead,
    Lane,
}

/// One session start (HOST req. 6, 9).
#[derive(Clone, Debug)]
pub(crate) struct StartSpec {
    pub(crate) handle: String,
    pub(crate) role: Role,
    pub(crate) cwd: PathBuf,
    /// `provider/id`.
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    pub(crate) target: Target,
    /// The OMP session ID a resume must bind (HOST req. 10).
    pub(crate) expected_id: Option<String>,
    /// The current persisted recovery episode's end on the monotonic clock; absent for a fresh start.
    pub(crate) recovery_deadline: Option<tokio::time::Instant>,
    pub(crate) instructions: Option<PathBuf>,
    /// The inspection profile of a review lane (OPC-46), rendered by the hosted-tool policy.
    pub(crate) look_only: bool,
    /// The worker the session runs on (design 2.1); `None` runs it here.
    pub(crate) worker: Option<String>,
    /// Ownership proof the worker must verify before entering an empty workspace.
    pub(crate) workspace: Option<crate::worker::WorkspaceIdentity>,
    /// A quota block the logical session carries over from an earlier process (OPC-58): a
    /// headless session starts blocked with it until a turn completes.
    pub(crate) quota_blocked: Option<String>,
}

impl StartSpec {
    pub(crate) fn tool_role(&self) -> crate::omp::tools::Role {
        match self.role {
            Role::Lead => crate::omp::tools::Role::Lead,
            Role::Lane if self.look_only => crate::omp::tools::Role::LookOnly,
            Role::Lane => crate::omp::tools::Role::Lane,
        }
    }
}

/// A bound session (DESIGN 4.1 `Started`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Started {
    pub(crate) session_id: String,
    pub(crate) file: String,
    pub(crate) model: Option<String>,
    pub(crate) pid: Option<u32>,
    /// Held after binding (model mismatch): no input until the owner acts (HOST req. 27).
    pub(crate) held: Option<String>,
}

/// A start that did not bind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    /// Refused before anything was spawned.
    Refused(String),
    /// Startup failed with phase and process-ownership evidence.
    Startup {
        stage: startup::StartupStage,
        outcome: startup::StartupOutcome,
        cleanup: startup::Cleanup,
        detail: String,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "refused: {r}"),
            Self::Startup {
                stage,
                outcome,
                cleanup,
                detail,
            } => {
                write!(
                    f,
                    "startup {stage:?} {outcome:?}: {detail} (cleanup: {cleanup:?})"
                )
            }
        }
    }
}

impl StartError {
    pub(crate) const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Startup {
                outcome: startup::StartupOutcome::Timeout,
                cleanup: startup::Cleanup::LocalReaped | startup::Cleanup::WorkerReaped,
                ..
            }
        )
    }
}

/// When a delivery may go in (HOST req. 49).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Timing {
    Idle,
    Working,
    Any,
}

/// A managed Superkit workflow selected by the lead, never inferred from delivery text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Workflow {
    Super,
    SuperPlan,
    SuperRun,
    SuperResearch,
    SuperGraph,
    Superstack,
    Orchestrate,
    Workflowz,
    Jevify,
}

impl Workflow {
    pub(crate) const ALL: [Self; 9] = [
        Self::Super,
        Self::SuperPlan,
        Self::SuperRun,
        Self::SuperResearch,
        Self::SuperGraph,
        Self::Superstack,
        Self::Orchestrate,
        Self::Workflowz,
        Self::Jevify,
    ];
    pub(crate) const NAMES: &[&str] = &[
        Self::Super.name(),
        Self::SuperPlan.name(),
        Self::SuperRun.name(),
        Self::SuperResearch.name(),
        Self::SuperGraph.name(),
        Self::Superstack.name(),
        Self::Orchestrate.name(),
        Self::Workflowz.name(),
        Self::Jevify.name(),
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Super => "super",
            Self::SuperPlan => "super-plan",
            Self::SuperRun => "super-run",
            Self::SuperResearch => "super-research",
            Self::SuperGraph => "super-graph",
            Self::Superstack => "superstack",
            Self::Orchestrate => "orchestrate",
            Self::Workflowz => "workflowz",
            Self::Jevify => "jevify",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.name() == name)
    }

    pub(crate) fn requires_skill(self) -> bool {
        !matches!(self, Self::Orchestrate | Self::Workflowz | Self::Jevify)
    }
}

/// One delivery into a session (HOST req. 49-53).
#[derive(Clone, Debug)]
pub(crate) struct Delivery {
    pub(crate) expected_session: String,
    pub(crate) text: String,
    pub(crate) timing: Timing,
    /// Steer the running turn instead of waking or queueing.
    pub(crate) steer: bool,
    /// The caller read the state back ([`Control::refresh`]) after this delivery was asked for; the
    /// checks use that readback unless an event made it stale since (HOST req. 50).
    pub(crate) fresh: bool,
}

/// The result of a delivery (HOST req. 54).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliverOutcome {
    /// OMP admitted it; `written` is when the command line was written.
    Delivered {
        turn_started: bool,
        written: Option<Instant>,
    },
    /// A check of HOST req. 50 failed: the current status and the check that failed, so a record
    /// of it shows the real reason (a paused goal reads Idle).
    NotReady(Status, String),
    Refused(String),
    /// Refused for its size: the text can never be written as it is.
    TooLarge(String),
    /// Written, outcome unknown: never resent automatically.
    InDoubt(String),
}

impl DeliverOutcome {
    /// Not ready because the delivery's timing rule does not match `status` (HOST req. 50).
    pub(crate) fn wrong_timing(status: Status) -> Self {
        let now = format!("{status:?}").to_lowercase();
        Self::NotReady(
            status,
            format!("the session is {now}; the timing rule waits"),
        )
    }
}

/// How a session ended (HOST req. 69).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StopRecord {
    pub(crate) cleanup: startup::Cleanup,
    /// `clean`, `forced`, `term`, `kill`, `exited`, `failed`.
    pub(crate) how: String,
    pub(crate) detail: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) at_ms: i64,
}

/// Session events (HOST req. 77), numbered by a sequence that only increases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SessionEvent {
    TurnStarted,
    TurnEnded {
        will_continue: bool,
        /// The model gave its final message and OMP only waits for background work (an async job,
        /// a child agent) that may start a later turn: the turn's answer is final.
        awaiting: bool,
        /// When the session read the end, on the hub's clock: everything the turn did through the
        /// hub (a report) was recorded before it.
        at_ms: i64,
    },
    Message {
        role: String,
        text: String,
        truncated: bool,
    },
    DialogOpened {
        dialog: Dialog,
    },
    DialogClosed {
        id: String,
    },
    /// A prompt's outcome (`prompt_result`).
    Settled {
        status: String,
        error: Option<String>,
    },
    /// Nothing can wake the session any more (`session_settled`).
    Quiet,
    ModelChanged {
        model: String,
    },
    /// OMP moved to the next model of the owner's fallback chain. `limit`: see [`OnFallback`].
    Fallback {
        from: String,
        to: String,
        reason: String,
        limit: bool,
    },
    /// The requested model is back: OMP returned to it, or the hub did before a turn.
    FallbackRecovered {
        model: String,
    },
    /// A turn ended on a model that is neither the requested one nor a fallback OMP reported.
    ModelUnexpected {
        model: String,
        requested: String,
    },
    /// A spend offer was cancelled (DESIGN 9.2).
    SpendOffer {
        title: String,
        count: usize,
    },
    /// A turn ended with the usage limit exhausted and no fallback left.
    QuotaBlocked {
        message: String,
    },
    /// OMP reached its configured warning threshold without refusing a request.
    CostWarning {
        message: String,
    },
    /// OMP refused a model request at the session's cost cap (`session.maxCost`, `--max-cost`): a
    /// prompt's `cost_cap` result, or the error notice of OMP's cost gate, which also comes in a
    /// goal's own turns, where no prompt is answered. Until the cap is raised OMP sends no request.
    /// Once per session until a model answer shows requests going out again, or the session
    /// starts again.
    CostCapped {
        message: String,
    },
    /// The session is faulted or fenced; nothing more is delivered.
    Fault {
        reason: String,
    },
    InterruptUnconfirmed,
    /// The terminal runtime's bridge was silent for 45 s: the session is lost until the same OMP
    /// process reconnects with the same session (HOST req. 97).
    LinkLost,
    /// The lost bridge came back.
    LinkRestored,
    Stopped {
        record: StopRecord,
    },
}

impl SessionEvent {
    /// The lead's turn is over for the relays: it ended for good, its answer is final while OMP
    /// only waits for background work, the prompt settled, or the session went quiet. A turn the
    /// background work starts later is read as one OMP started by itself.
    pub(crate) fn ends_turn(&self) -> bool {
        matches!(
            self,
            Self::TurnEnded {
                will_continue: false,
                ..
            } | Self::TurnEnded { awaiting: true, .. }
                | Self::Settled { .. }
                | Self::Quiet
        )
    }
}

/// The status snapshot (HOST req. 35-41). Reads never wait for it.
// Independent facts the snapshot reports; none implies another.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) handle: String,
    pub(crate) role: Role,
    pub(crate) runtime: &'static str,
    pub(crate) cwd: String,
    pub(crate) started_ms: i64,
    pub(crate) updated_ms: i64,
    pub(crate) status: Status,
    pub(crate) input_blocked: bool,
    /// False when the status is the last confirmed one rather than a fresh readback.
    pub(crate) fresh: bool,
    pub(crate) pid: Option<u32>,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) goal: Option<Goal>,
    pub(crate) model: Option<String>,
    /// The single upstream OMP reports for a routed model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream: Option<String>,
    /// The latest thinking level reported by OMP for this conversation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thinking: Option<String>,
    /// The todo progress and context use of OMP's latest readback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) progress: Option<dialogs::Progress>,
    pub(crate) requested_model: String,
    pub(crate) turn_started_ms: Option<i64>,
    /// When the last turn was seen over. Delivery confirmation times a follow-up, which waited
    /// behind the running turn, from there (`host::inbox`).
    #[serde(skip)]
    pub(crate) turn_ended_ms: Option<i64>,
    /// A model run streams now (OMP's `isStreaming`): a steer reaches it at its next tool boundary.
    /// A turn that only waits for background work does not stream.
    #[serde(skip)]
    pub(crate) streaming: bool,
    /// The hub's own interrupt ended a turn that still awaits background work: OMP starts no turn
    /// for that work, so the session takes input and its inbox goes out, while stop, update,
    /// idle-sleep, rollover and a work session's close wait for OMP to settle (HOST req. 62).
    pub(crate) background_pending: bool,
    /// Fault or hold reason.
    pub(crate) reason: Option<String>,
    pub(crate) quota_blocked: Option<String>,
    /// The fallback the session runs on instead of the requested model.
    pub(crate) fallback: Option<OnFallback>,
    pub(crate) dialogs: Vec<Dialog>,
    pub(crate) recent: RecentOutput,
    /// Changes with every child start (HOST req. 78).
    pub(crate) view: u64,
    pub(crate) stop: Option<StopRecord>,
    pub(crate) last_event: u64,
}

/// The fallback a session runs on instead of its requested model, as OMP reported it (DESIGN 6.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OnFallback {
    /// The model OMP moved to (`provider/id`).
    pub(crate) model: String,
    /// Why, in OMP's words.
    pub(crate) reason: String,
    /// The requested model hit a usage or rate limit: OMP owns its recovery policy.
    /// Other causes concern the request rather than the model, so the hub returns
    /// to the requested model before the next turn it starts.
    pub(crate) limit: bool,
}

/// A fallback reason in a few words: OMP's wording without its lead-in, up to the first colon
/// (`Request failed: Refusal (cyber): Cyber safeguards…` is `Refusal (cyber)`).
pub(crate) fn fallback_cause(reason: &str) -> &str {
    let reason = ["Request failed: ", "Turn stopped: "]
        .iter()
        .find_map(|lead| reason.strip_prefix(lead))
        .unwrap_or(reason);
    reason.split(':').next().unwrap_or(reason).trim()
}

impl Snapshot {
    pub(crate) fn routed_model(&self) -> Option<String> {
        model::ModelState {
            model: self.model.as_deref(),
            upstream: self.upstream.as_deref(),
            ..Default::default()
        }
        .routed_model()
    }

    /// Why this session may not be stopped now: a running turn, background work the hub's own
    /// interrupt left running, or an open dialog (IR req. 33).
    pub(crate) fn busy(&self) -> Option<Busy> {
        if !self.dialogs.is_empty() {
            Some(Busy::Dialog)
        } else if self.status == Status::Working || self.background_pending {
            Some(Busy::Working)
        } else {
            None
        }
    }

    /// Idle with nothing OMP still runs: no turn, and no background work the hub's own interrupt
    /// left running. Idle-sleep, rollover and a work session's close add their own conditions to
    /// this, so work the hub interrupted is never cut off (HOST req. 62).
    pub(crate) fn settled_idle(&self) -> bool {
        self.status == Status::Idle && !self.background_pending
    }

    /// Whether a turn runs or waits on a dialog, as OMP's events and readbacks show it: a turn start
    /// not read back as idle since (its readback may be stale meanwhile), a working readback, or an
    /// open dialog. A fault or a stop ends it. A status that is merely not idle (a goal blocked by
    /// its budget, no binding, no fresh readback) is none without one of these, however long.
    /// Background work the hub's own interrupt left running is no turn, though [`Snapshot::busy`]
    /// still protects it (HOST req. 62).
    pub(crate) fn in_turn(&self) -> bool {
        self.stop.is_none()
            && self.status != Status::Error
            && (!self.dialogs.is_empty()
                || self.status == Status::Working
                || (self.turn_started_ms.is_some() && self.status != Status::Idle))
    }

    /// Whether the session takes input now, as this snapshot shows it: its input is not blocked (no
    /// hold, fault, dialog, stop, or missing binding or readback) and no goal is paused or blocked
    /// by its budget (HOST req. 38, 50). A delivery to a session that takes none is refused.
    pub(crate) fn takes_input(&self) -> bool {
        !self.input_blocked
            && !self.goal.as_ref().is_some_and(|g| {
                matches!(
                    g.status,
                    dialogs::GoalStatus::Paused | dialogs::GoalStatus::Blocked
                )
            })
    }
}

/// Why a session refuses the hub's orderly stop (IR req. 33).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    /// It waits on a dialog.
    Dialog,
    /// A turn runs, or background work the hub's own interrupt left running still runs in OMP.
    Working,
}

/// A page of numbered events; `missed` when the caller's number is older than the oldest kept.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct EventPage {
    pub(crate) events: Vec<(u64, SessionEvent)>,
    pub(crate) missed: bool,
}

/// Starts sessions of one runtime (DESIGN 4.1).
pub(crate) trait Runtime: Send + Sync + 'static {
    type Session: Control;

    /// The runtime's name as stored with each session (`headless`, `tern`).
    fn kind(&self) -> &'static str;

    /// Cooperative startup cancellation: ownership cleanup finishes before this returns.
    fn start_supervised(
        &self,
        spec: StartSpec,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(Arc<Self::Session>, Started), StartError>> + Send;
}

/// One live session. State-changing calls run one at a time; a second is refused as busy (HOST
/// req. 3). [`Control::snapshot`] never waits.
pub(crate) trait Control: Send + Sync + 'static {
    fn snapshot(&self) -> Arc<Snapshot>;
    /// Follows the snapshot: changes when a readback or an event moves the state.
    fn states(&self) -> tokio::sync::watch::Receiver<Arc<Snapshot>>;
    fn subscribe(&self) -> broadcast::Receiver<(u64, SessionEvent)>;
    fn events_after(&self, after: u64, limit: usize) -> EventPage;
    /// Whether the child is still running.
    fn alive(&self) -> bool;
    /// Where this running OMP reads its own settings. Tern sessions are local.
    fn place(&self) -> crate::worker::Place {
        crate::worker::Place::Local
    }
    /// Reads the state back (HOST req. 5); a caller may overlap it with its own work.
    fn refresh(&self) -> impl Future<Output = Result<(), String>> + Send;
    /// Reads the active subagents without subscribing or changing the session.
    fn subagents(
        &self,
    ) -> impl Future<Output = Result<Vec<crate::proto::WorkSubagent>, String>> + Send {
        std::future::ready(Err("subagent status requires a headless OMP session".into()))
    }
    fn deliver(&self, delivery: Delivery) -> impl Future<Output = DeliverOutcome> + Send;
    /// The managed selections this session actually advertises.
    fn workflows(&self) -> impl Future<Output = Vec<Workflow>> + Send {
        std::future::ready(Vec::new())
    }
    fn deliver_workflow(
        &self,
        _delivery: Delivery,
        _workflow: Workflow,
    ) -> impl Future<Output = DeliverOutcome> + Send {
        std::future::ready(DeliverOutcome::Refused(
            "this session does not support managed workflows".into(),
        ))
    }
    /// Interrupts the running turn; with `turn`, only while the turn running is still that one
    /// ([`running_turn`]), checked once the state is read back, right before the abort.
    fn interrupt(&self, turn: Option<i64>) -> impl Future<Output = Result<String, String>> + Send;
    /// Resolves a selector against this session's OMP without changing its model or saved pin.
    fn resolve_model(
        &self,
        selector: &str,
        thinking: Option<&str>,
    ) -> impl Future<Output = Result<model::Resolution, String>> + Send;
    /// Moves the session to what OMP resolves `selector` to; `Ok` is that resolution, confirmed.
    fn set_model(
        &self,
        selector: &str,
    ) -> impl Future<Output = Result<model::Resolution, String>> + Send {
        self.set_model_for(selector, None)
    }
    /// Checks a panel's selected conversation and authority at the live mutation boundary.
    fn set_model_for(
        &self,
        selector: &str,
        target: Option<model::ChangeTarget<'_>>,
    ) -> impl Future<Output = Result<model::Resolution, String>> + Send;
    /// One OMP goal operation (`create`, `pause`, `resume`, `drop`, `get`) followed by a fresh
    /// readback; returns the goal the readback shows (HOST-19).
    fn goal(
        &self,
        op: &str,
        objective: Option<&str>,
    ) -> impl Future<Output = Result<Goal, String>> + Send;
    fn answer(
        &self,
        session_id: &str,
        dialog_id: &str,
        answer: &Value,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// Accepts the observed model after a mismatch hold (HOST req. 27).
    fn accept_model(&self) -> Result<(), String>;
    /// What the model check at binding found when the model OMP runs is not the one asked for
    /// or could not be checked, until a model change is confirmed, while the session keeps
    /// working (O11). A session that holds for its model instead reports the hold as its reason
    /// and nothing here.
    fn model_check(&self) -> Option<String> {
        None
    }
    fn close(&self, force: bool) -> impl Future<Output = Result<StopRecord, String>> + Send;
}

/// A random lower-case hex token of `bytes` bytes.
pub(crate) fn random_hex(bytes: usize) -> String {
    use ring::rand::SecureRandom as _;
    let mut buf = vec![0u8; bytes];
    if ring::rand::SystemRandom::new().fill(&mut buf).is_err() {
        // The system generator does not fail on supported platforms; fall back to time and PID.
        let seed = format!("{}-{}", crate::sys::now_ms(), std::process::id());
        let digest = ring::digest::digest(&ring::digest::SHA256, seed.as_bytes());
        buf.iter_mut()
            .zip(digest.as_ref().iter().cycle())
            .for_each(|(b, d)| *b = *d);
    }
    crate::sys::hex(&buf)
}
