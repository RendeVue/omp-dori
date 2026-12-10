//! Lanes (DESIGN 1, 2.2; LANE, EVR, WS oversight and COORD addresses of milestone 3a): one actor per
//! lane key that serialises lifecycle actions, the lane record in the store, the start sequence with
//! the model check and an OMP goal, reports with evidence, done checks, lead-to-lane messages through
//! the lane's inbox, shell rules for the bridge, thread routing and posting, and oversight.
//!
//! Who may do what is decided here by the caller the hub assigned (DESIGN 9.1): the owner and the
//! lead run lifecycle operations; a lane, through its bridge connection, only reports, records steps,
//! claims completion and registers worktrees for itself (LANE req. 1, 53; OPC-57).

mod alerts;
pub(crate) mod attach;
pub(crate) mod board;
pub(crate) mod checks;
mod cleanup;
pub(crate) mod docs;
pub(crate) mod evidence;
mod git;
mod life;
mod model;
pub(crate) mod oversight;
mod preservation;
mod proof;
pub(crate) use proof::{ProofCard, ProofReceipt, ProofRender, ProofStatus};
mod queue;
pub(crate) mod record;
mod recovery;
mod remote;
mod reopen;
mod replies;
mod starts;
mod startup;
mod status;
mod supervisor;
mod workspace;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, RwLock, watch};

use crate::config::{Config, Language};
use crate::host::inbox::{HUB_SENDER, Mailbox, Message, Note, Receipt, ReceiptState};
use crate::host::lead::{Events, Factory};
use crate::host::{Control, Runtime, Status, Workflow, inbox};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::omp::Omp;
use crate::params as p;
use crate::store::lanes::{JournalRow, LaneDone, LaneRow, LaneWrite, Revision};
use crate::store::lead::OwnerAdmission;
use crate::store::{Store, StoreError};
use crate::sys::latency::Latency;
use crate::sys::now_ms;
use record::{OpenInput, Record, State};

/// An action waits this long for its turn on a lane (LANE req. 31, EVR req. 60).
const TURN_WAIT: Duration = Duration::from_secs(30);
/// Transcript entries a read returns by default and at most (LANE req. 33).
const READ_DEFAULT: usize = 20;
const READ_MAX: usize = 40;
/// Report text in the lead's wake line (EVR req. 17).
const WAKE_TEXT: usize = 500;
/// The kickoff line the lead gives a new thread, in characters.
const KICKOFF_MAX: usize = 1000;
/// Cataly's one line after the owner's request in a work session's start, in characters.
const NOTE_MAX: usize = 300;

enum SendMode {
    Ordinary,
    Steer,
    Workflow(Workflow),
}

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The outcome of one thread post (MSG-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Posted {
    Confirmed,
    Rejected(String),
    Uncertain(String),
}

/// Where a lane stands as its thread and the ops panel show it, made from the stored lane state
/// alone (DESIGN 12.2 C17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadStatus {
    Working,
    NeedsYou,
    Done,
}

impl ThreadStatus {
    pub(crate) const ALL: [Self; 3] = [Self::Working, Self::NeedsYou, Self::Done];

    pub(crate) fn of(state: State) -> Self {
        match state {
            State::Running | State::Rejected | State::Starting => Self::Working,
            State::Held | State::Claimed | State::Closing => Self::NeedsYou,
            State::Closed => Self::Done,
        }
    }

    /// The status in the owner's language: a forum tag's name and the panel's word.
    pub(crate) fn word(self, lang: Language) -> &'static str {
        match (self, lang) {
            (Self::Working, Language::Korean) => "진행",
            (Self::Working, Language::English) => "In progress",
            (Self::NeedsYou, Language::Korean) => "확인 필요",
            (Self::NeedsYou, Language::English) => "Needs you",
            (Self::Done, Language::Korean) => "끝남",
            (Self::Done, Language::English) => "Done",
        }
    }

    /// The status a forum tag of this name stands for, in either language.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| {
            [Language::Korean, Language::English]
                .into_iter()
                .any(|l| s.word(l) == name)
        })
    }
}

/// What lanes need from the relay for their threads (DISC-OUT-11 to 13, EVR-14).
pub(crate) trait Threads: Send + Sync {
    /// Posts `text` once (the seed makes the nonce) into a thread, with `files` attached to its
    /// last part.
    fn post<'a>(
        &'a self,
        thread: &'a str,
        text: &'a str,
        seed: &'a str,
        files: &'a [attach::File],
    ) -> BoxFut<'a, Posted>;
    /// Shows the lane's status on its thread, read fresh: a forum post's tag; a thread elsewhere
    /// keeps its title. A thread is never archived.
    fn status<'a>(
        &'a self,
        thread: &'a str,
        status: ThreadStatus,
    ) -> BoxFut<'a, Result<(), String>>;
    /// Creates a public thread from an owner message after checking its source (DISC-IN-22): a
    /// post in the work-session forum with the working status, else a thread on the message.
    /// `alone`: the message already has another work session's thread (Discord gives a message
    /// one), so this one starts beside it. Return as soon as Discord acknowledges the thread;
    /// the lane journals it before doing any separate writes. `Err((uncertain, why))`.
    fn create<'a>(
        &'a self,
        room: &'a str,
        message: &'a str,
        title: &'a str,
        alone: bool,
    ) -> BoxFut<'a, Result<NewThread, (bool, String)>>;
}

pub(crate) struct NewThread {
    pub(crate) id: String,
    /// A source link not included in the create request.
    pub(crate) opener: Option<String>,
    /// An optional membership write, tied to the owner proven at creation.
    pub(crate) add_owner: Option<BoxFut<'static, ()>>,
}

/// The thread a work session made from a message ([`Lanes::made_thread`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MadeThread {
    /// None made, or its creation is not confirmed (left pending in doubt).
    None,
    /// An open still makes it, or has a kickoff still to post in it: the confirmed thread, if
    /// it is made yet.
    Opening(Option<String>),
    /// The confirmed thread's ID, with nothing of its open still to come.
    Made(String),
}

/// What lanes need from the hub.
pub(crate) struct Env<R: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) omp: Arc<Omp>,
    pub(crate) store: Store,
    pub(crate) state_dir: PathBuf,
    pub(crate) events: Events,
    pub(crate) event_stream: crate::jobs::Stream,
    pub(crate) make: Factory<R>,
    pub(crate) bridge_link: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    /// Whether the lead's session is live (it counts toward the session cap).
    pub(crate) lead_live: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Has the lead deliver a notice stored in its inbox.
    pub(crate) lead_nudge: Arc<dyn Fn() + Send + Sync>,
    pub(crate) threads: Arc<dyn Threads>,
}

/// The refusal when the lead approves a lane's eval approval: only the owner's answer runs eval.
const EVAL_OWNERS: &str = "Not answered: an eval approval is the owner's own. He answers it with \
the buttons on its card in the work session's thread (remote approvals on) or with `cataly work answer` \
at the machine. You may deny it; otherwise tell him it waits.";

/// How this hub startup reports recovery. A version change already has an owner notice.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartNotice {
    Quiet,
    Restart,
    VersionChange,
}

/// Who calls (DESIGN 9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    Owner,
    Lead,
}

/// Whether `caller` may give `answer` to the lane's pending `dialog`: an eval approval is the
/// owner's own, so the lead may deny one (or cancel it) but never approve it.
fn may_answer(caller: &Caller, dialog: Option<&crate::host::Dialog>, answer: &Value) -> bool {
    *caller == Caller::Owner
        || !dialog.is_some_and(crate::host::Dialog::asks_eval)
        || answer["value"].as_str().is_none_or(|v| v == "Deny")
}

/// The lanes of this hub.
pub(crate) struct Lanes<R: Runtime> {
    env: Env<R>,
    live: Mutex<HashMap<String, Arc<R::Session>>>,
    turns: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    inboxes: Inboxes,
    opening: Mutex<Vec<String>>,
    open_requests: Mutex<Vec<String>>,
    /// The messages running opens make threads from (`thread_from`), each with whether a kickoff
    /// comes: marked for the whole open, before anything is journaled ([`Self::made_thread`]).
    threading: Mutex<Vec<(String, String, bool)>>,
    /// At most one proof task per lane; slow commands must not delay another lane's supervision.
    proving: Mutex<std::collections::HashSet<String>>,
    /// What the model barrier last found for a headless lane that keeps working (O11), by key.
    model_found: Mutex<HashMap<String, String>>,
    /// Rebuilt from durable receipts on the first Discord connection. Settled lanes leave the set.
    proof_queue: AsyncMutex<Option<std::collections::BTreeSet<String>>>,
    /// Closes on threads are serialised so two last lanes cannot both skip the hook (LANE req. 42).
    closing: AsyncMutex<()>,
    /// Path reservations (open, reopen, registration) share this lock; a worktree removal takes
    /// it alone, so no path is reserved while a removal checks and removes it, and reservations
    /// never wait on each other. When both locks are needed, acquire the lane's turn first.
    worktree_use: RwLock<()>,
    overlay: OnceLock<()>,
    spend: Mutex<HashMap<String, crate::omp::transcript::SpendTree>>,
    /// Each lane's latest report post in flight: the next one waits for it, so reports reach the
    /// thread in their order while the tool answers at once.
    posts: Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>,
    /// Wakes the lane pass early (a state change, a claim, a turn end, a message to a lane).
    pub(crate) nudge: Notify,
    /// Wakes the Discord relay when a lane's dialog opens or closes, for its eval approval cards.
    pub(crate) approvals: Notify,
    /// Spawn to kickoff confirmed (plan milestone 3a measure).
    pub(crate) start_latency: Latency,
    /// The lanes live once start-up recovery finished, by name (DESIGN decision 9); unset before.
    pub(crate) resumed: OnceLock<Vec<String>>,
    /// Set at hub stop: no lane is reattached or started by itself any more.
    starts: starts::Starts,
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// `opened:length`, the revision a caller saw (LANE req. 30, 33).
pub(crate) fn revision_text(r: Revision) -> String {
    format!("{}:{}", r.0, r.1)
}

impl<R: Runtime> Lanes<R> {
    pub(crate) fn new(env: Env<R>) -> Arc<Self> {
        Arc::new(Self {
            env,
            live: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            inboxes: Inboxes::default(),
            opening: Mutex::new(Vec::new()),
            open_requests: Mutex::new(Vec::new()),
            threading: Mutex::default(),
            proving: Mutex::default(),
            model_found: Mutex::default(),
            proof_queue: AsyncMutex::default(),
            closing: AsyncMutex::new(()),
            worktree_use: RwLock::new(()),
            overlay: OnceLock::new(),
            spend: Mutex::new(HashMap::new()),
            posts: Mutex::new(HashMap::new()),
            nudge: Notify::new(),
            approvals: Notify::new(),
            start_latency: Latency::default(),
            resumed: OnceLock::new(),
            starts: starts::Starts::default(),
        })
    }

    fn cfg(&self) -> Arc<Config> {
        Arc::clone(&self.env.config.borrow())
    }

    fn live_map(&self) -> MutexGuard<'_, HashMap<String, Arc<R::Session>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets a lane's session: its live entry and its spend reader.
    fn drop_session(&self, key: &str) {
        self.live_map().remove(key);
        self.spend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        self.found_model(key, None);
    }

    fn session(&self, key: &str) -> Option<Arc<R::Session>> {
        self.live_map().get(key).filter(|s| s.alive()).cloned()
    }

    /// The live lanes' pending eval approvals, each with the lane's key and thread (`relay:room`),
    /// for the owner's approval cards. Dialog IDs are each lane session's own.
    pub(crate) async fn eval_approvals(
        &self,
    ) -> Vec<(String, Option<String>, crate::host::Dialog)> {
        let pending: Vec<(String, crate::host::Dialog)> = self
            .live_map()
            .iter()
            .filter(|(_, s)| s.alive())
            .flat_map(|(key, s)| {
                let dialogs = s.snapshot().dialogs.clone();
                dialogs
                    .into_iter()
                    .filter(crate::host::Dialog::asks_eval)
                    .map(|d| (key.clone(), d))
                    .collect::<Vec<_>>()
            })
            .collect();
        if pending.is_empty() {
            return Vec::new();
        }
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .unwrap_or_default();
        pending
            .into_iter()
            .map(|(key, dialog)| {
                let thread = rows
                    .iter()
                    .find(|r| r.key == key)
                    .and_then(|r| r.thread.clone());
                (key, thread, dialog)
            })
            .collect()
    }

    /// A lane's pending dialog `id`, if it is still open.
    pub(crate) fn pending_dialog(&self, key: &str, id: &str) -> Option<crate::host::Dialog> {
        self.session(key)?
            .snapshot()
            .dialogs
            .iter()
            .find(|d| d.id == id)
            .cloned()
    }

    /// A lane's dialog opened or closed: oversight and the approval cards look again.
    pub(super) fn dialogs_changed(&self) {
        self.nudge.notify_one();
        self.approvals.notify_one();
    }

    /// Live lanes that may not be stopped now, with the reason.
    pub(crate) fn busy(&self) -> Vec<(String, crate::host::Busy)> {
        self.live_map()
            .iter()
            .filter(|(_, s)| s.alive())
            .filter_map(|(key, s)| s.snapshot().busy().map(|why| (key.clone(), why)))
            .collect()
    }

    fn mailbox(&self, key: &str) -> Mailbox {
        Mailbox {
            target: key.to_string(),
            store: self.env.store.clone(),
        }
    }

    fn emit(&self, emit: Emit) {
        (self.env.events)(emit);
    }

    /// The lane's turn: actions on one lane run one at a time (LANE req. 31).
    async fn turn(&self, key: &str) -> Result<OwnedMutexGuard<()>, String> {
        let lock = turn_lock(&self.turns, key);
        tokio::time::timeout(TURN_WAIT, lock.lock_owned())
            .await
            .map_err(|_| format!("busy: another action on work session {key} holds it"))
    }

    /// Entries of the per-lane maps (turn locks, spend readers) kept, for the hub's `stats`.
    pub(crate) fn kept(&self) -> (usize, usize) {
        let turns = self
            .turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        let spend = self
            .spend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        (turns, spend)
    }

    async fn row(&self, key: &str) -> Result<Option<LaneRow>, String> {
        let k = key.to_string();
        self.env
            .store
            .read(move |r| r.lane(&k))
            .await
            .map_err(|e| e.to_string())
    }

    async fn load(&self, key: &str) -> Result<(Record, Revision), String> {
        self.open_row(key)
            .await?
            .ok_or_else(|| format!("no work session {key}"))
    }

    /// Writes the record; a `note` is a state change with a history entry (LANE req. 30).
    async fn save(
        &self,
        rec: &Record,
        expect: Option<Revision>,
        note: Option<String>,
    ) -> Result<Revision, String> {
        self.save_record(rec, expect, note, None).await
    }

    async fn save_record(
        &self,
        rec: &Record,
        expect: Option<Revision>,
        note: Option<String>,
        owner: Option<OwnerAdmission>,
    ) -> Result<Revision, String> {
        let write = LaneWrite::Save {
            key: rec.key.clone(),
            state: rec.state.name().into(),
            outcome: rec.outcome.clone(),
            thread: rec.thread.clone(),
            opened_ms: rec.opened_ms,
            closed_ms: rec.closed_ms,
            record: serde_json::to_string(rec).map_err(|e| e.to_string())?,
            expect,
            note,
            owner,
        };
        match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Saved(r) => {
                if !rec.submissions.is_empty() {
                    self.track_proof(rec).await;
                }
                Ok(r)
            }
            LaneDone::Refused(why) => Err(why),
            other => Err(format!("unexpected store answer {other:?}")),
        }
    }

    /// Writes bookkeeping only (no revision change); a lane that moved on is left alone.
    async fn keep(&self, key: &str, f: impl FnOnce(&mut Record)) {
        self.keep_if(key, |r| {
            f(r);
            true
        })
        .await;
    }

    /// [`Lanes::keep`] for a change `f` may find already made: it returns whether it changed the
    /// record, and nothing is written when it did not.
    async fn keep_if(&self, key: &str, f: impl FnOnce(&mut Record) -> bool) {
        let Ok(_turn) = self.turn(key).await else {
            return;
        };
        self.keep_locked_if(key, f).await;
    }

    /// [`Lanes::keep`] for a caller that holds the lane's turn.
    async fn keep_locked(&self, key: &str, f: impl FnOnce(&mut Record)) {
        self.keep_locked_if(key, |r| {
            f(r);
            true
        })
        .await;
    }

    async fn keep_locked_if(&self, key: &str, f: impl FnOnce(&mut Record) -> bool) {
        if let Ok((mut rec, rev)) = self.load(key).await {
            if !f(&mut rec) {
                return;
            }
            if let Err(e) = self.save(&rec, Some(rev), None).await {
                log::warn(
                    "lane bookkeeping not saved",
                    &[("lane", &key), ("error", &e)],
                );
            }
        }
    }

    /// Flushes the lane's inbox and acts on what it found ([`Lanes::noted`]); a goal the lane
    /// paused itself is resumed first when the owner's or the lead's message waits
    /// ([`Lanes::resume_for_answer`]). `locked`: the caller holds the lane's turn.
    async fn flush_inbox(&self, key: &str, session: &R::Session, locked: bool) {
        self.resume_for_answer(key, session, false, locked).await;
        let notes = self
            .inboxes
            .flush(&self.mailbox(key), Some(session))
            .await
            .unwrap_or_default();
        self.noted(key, notes, locked).await;
    }

    /// A batch to lane `key` a relay found in doubt, handled as when the lane's inbox finds it (a
    /// stop, or a caller that dropped what its flush found, may have left that undone): the fence,
    /// then the lead told, unless the fence already names the batch.
    pub(crate) async fn relay_doubt(
        &self,
        key: &str,
        delivery: String,
        rows: Vec<crate::store::host::InboxRow>,
        reason: String,
    ) {
        let note = Note::InDoubt {
            delivery,
            rows,
            reason,
            notify: true,
        };
        self.noted(key, vec![note], false).await;
    }

    /// Keep an uncertain outcome visible without fencing later messages.
    /// `locked` means the caller holds this work session's turn.
    async fn noted(&self, key: &str, notes: Vec<Note>, locked: bool) {
        for note in notes {
            if let Note::Failed {
                delivery,
                workflow: Some(workflow),
                reason,
                ..
            } = &note
            {
                self.tell_workflow_failure(key, *workflow, delivery, reason)
                    .await;
                continue;
            }
            let Note::InDoubt {
                delivery,
                rows,
                reason,
                ..
            } = note
            else {
                continue;
            };
            log::warn(
                "lane delivery in doubt",
                &[("lane", &key), ("delivery", &delivery), ("reason", &reason)],
            );
            let mut fresh = false;
            let fence = |r: &mut Record| {
                fresh = !r.doubt.as_deref().is_some_and(|d| d.contains(&delivery));
                if r.doubt.is_none() {
                    r.doubt = Some(format!("{reason}; delivery {delivery}"));
                }
            };
            if locked {
                self.keep_locked(key, fence).await;
            } else {
                self.keep(key, fence).await;
            }
            if !fresh {
                continue;
            }
            // Owner messages a relay handed on: the lead's notice names each, after the fence. The
            // relay stores the same notice under the same identity before it lets them go, so it is
            // made once.
            if !rows.is_empty() && rows.iter().all(crate::host::inbox::relayed) {
                self.doubt_event(key, rows.len(), &reason);
                let notice = Message {
                    sender: HUB_SENDER.into(),
                    text: crate::host::inbox::lane_in_doubt_notice(key, &rows, &reason),
                    urgent: true,
                    owner: false,
                    identity: Some(crate::host::inbox::in_doubt_identity(&delivery)),
                    request_id: None,
                };
                let lead = Mailbox {
                    target: crate::host::inbox::LEAD.into(),
                    store: self.env.store.clone(),
                };
                match lead.admit(&notice).await {
                    Ok(_) => (self.env.lead_nudge)(),
                    Err(e) => log::warn("in-doubt notice not stored", &[("error", &e)]),
                }
                continue;
            }
            self.alert_doubt(key, rows.len(), &reason).await;
        }
    }

    async fn tell_workflow_failure(
        &self,
        key: &str,
        workflow: Workflow,
        delivery: &str,
        reason: &str,
    ) {
        let lead = Mailbox {
            target: inbox::LEAD.into(),
            store: self.env.store.clone(),
        };
        let notice = Message {
            sender: HUB_SENDER.into(),
            text: crate::host::headless::literal_work(&format!(
                "[workflow delivery failed] Work session {key}: managed {} did not run \
                 (delivery {delivery}): {reason}. The brief was not sent as ordinary work.",
                workflow.name(),
            )),
            urgent: true,
            owner: false,
            identity: Some(format!("workflow-failed:{delivery}")),
            request_id: None,
        };
        match lead.admit(&notice).await {
            Ok(_) => (self.env.lead_nudge)(),
            Err(error) => log::warn("workflow failure notice not stored", &[("error", &error)]),
        }
    }

    /// Records a newly uncertain delivery after its fence has been stored.
    fn doubt_event(&self, key: &str, count: usize, reason: &str) {
        self.emit(
            Emit::new(EventKind::DeliveryInDoubt, Severity::Warning, true, key)
                .with("target", key)
                .with("count", count)
                .with("reason", reason),
        );
    }

    /// Reports a newly uncertain delivery after its fence has been stored, and raises a lane alert.
    async fn alert_doubt(&self, key: &str, count: usize, reason: &str) {
        self.doubt_event(key, count, reason);
        self.alert(
            key,
            "delivery in doubt",
            &format!(
                "a message may or may not have reached the session ({reason}); \
                 the uncertain outcome is retained and later messages may continue"
            ),
            true,
        )
        .await;
    }

    /// Both lane profiles, written once per hub run with `[lanes] eval` as it stood then; workers
    /// use these same files.
    fn overlay(&self, config: &Config) -> Result<(), String> {
        if self.overlay.get().is_some() {
            return Ok(());
        }
        for role in [
            crate::omp::tools::Role::Lane,
            crate::omp::tools::Role::LookOnly,
        ] {
            crate::omp::launch::write_overlay(
                &self.env.state_dir,
                config.fallback.as_ref(),
                role,
                config.lanes.eval,
            )
            .map_err(|e| e.to_string())?;
        }
        self.overlay.get_or_init(|| ());
        Ok(())
    }

    /// Admission for every open, reopen and restart (LANE req. 18; C14): the session cap is the one
    /// limit. A lane on a worker is admitted by that worker's rules (docs/design/workers.md 2.6).
    async fn admission(
        &self,
        config: &Config,
        worker: Option<&str>,
        owner: bool,
    ) -> Result<PathBuf, String> {
        if let Some(worker) = worker {
            return self.remote_admission(config, worker, owner).await;
        }
        let report = self.env.omp.report().ok_or("OMP has not been probed yet")?;
        report.sessions()?;
        let exe = self
            .env
            .omp
            .path()
            .ok_or("the OMP executable was not found")?;
        (self.env.bridge_link)()?;
        let live = self.live_map().values().filter(|s| s.alive()).count();
        // The lead's slot is reserved while a lead is configured, running or not, so the cap never
        // keeps the lead from starting or waking (plan §7); the lead's own start counts no lanes.
        let lead = config.lead.is_some() || (self.env.lead_live)();
        let sessions = live + usize::from(lead);
        if !owner && sessions >= usize::try_from(config.sessions.cap).unwrap_or(usize::MAX) {
            return Err(format!(
                "the session cap of {} is reached",
                config.sessions.cap
            ));
        }
        self.overlay(config)?;
        Ok(exe)
    }

    /// DESIGN 9.2 for the terminal runtime. A headless lane is fenced when `get_state.usageLimit`
    /// reports extra usage; OMP 19.1.1 gives extensions no view of that state, so the bridge cannot
    /// report it from a tern session. A tern lane therefore starts only while a fresh account-limits
    /// read shows no paid extra usage for its model's provider; an unreadable answer refuses too.
    async fn tern_spend(&self, rec: &Record) -> Result<(), String> {
        if rec.runtime != crate::config::session::RuntimeKind::Tern {
            return Ok(());
        }
        let provider = rec.model.split_once('/').map_or("", |(p, _)| p);
        let omp = &self.env.omp;
        let read = omp.usage.read(omp.path().as_deref(), false).await;
        let snapshot = read.snapshot.filter(|_| !read.stale).ok_or_else(|| {
            format!(
                "a tern lane starts only after the account limits rule out paid extra usage, and \
                 they could not be read ({}); use the headless runtime",
                read.error.as_deref().unwrap_or("stale answer")
            )
        })?;
        if snapshot.usage.extra_usage(provider) {
            return Err(format!(
                "the {provider} account reports paid extra usage, and a tern session cannot be \
                 fenced before a request bills it; use the headless runtime"
            ));
        }
        Ok(())
    }

    /// Runs one operation for the owner or the lead; the answer is JSON for the CLI and the tools.
    pub(crate) async fn call(
        self: &Arc<Self>,
        caller: Caller,
        input: &Value,
    ) -> Result<Value, String> {
        let op = p::OP.text(input).unwrap_or_default();
        let key = || p::KEY.some(input);
        let text = |t: String| Ok(json!(t));
        match op {
            "open" => Box::pin(self.open(&caller, input)).await,
            "status" => self.status(p::KEY.text(input), p::ALL.flag(input)).await,
            "history" | "reports" => self.ledger(op, key()?).await,
            "stop" => {
                let key = key()?;
                if caller != Caller::Owner {
                    let word = self
                        .owner_word(input)
                        .await?
                        .ok_or("stopping work requires the owner's message")?;
                    crate::hub::owner::once(&self.env.store, &word, &format!("work.stop:{key}"))
                        .await?;
                }
                text(
                    self.stop(
                        key,
                        None,
                        p::REASON.text(input).unwrap_or("owner requested stop"),
                    )
                    .await?,
                )
            }
            "submit" => text(self.submit(key()?, None, p::EVIDENCE.text(input)).await?),
            "close" => text(
                self.close(
                    key()?,
                    p::NOTE.text(input).unwrap_or("closed by Cataly"),
                    self.owner_word(input).await?,
                )
                .await?,
            ),
            "reopen" => text(
                self.reopen(key()?, p::NOTE.text(input), self.owner_word(input).await?)
                    .await?,
            ),
            "clean" => {
                let word = self
                    .owner_word(input)
                    .await?
                    .ok_or("cleaning a kept worktree requires the owner's message")?;
                text(self.clean(key()?, &word).await?)
            }
            "send" => text(
                self.send(
                    key()?,
                    p::TEXT.some(input)?,
                    p::REVISION.text(input),
                    p::ID.text(input),
                    Self::send_mode(&caller, input)?,
                )
                .await?,
            ),
            "read" => self.read(key()?, p::COUNT.uint(input)),
            "subagents" if caller == Caller::Owner => self.subagents(key()?).await,
            "subagents" => Err("only the owner may read a work session's subagents".into()),
            "interrupt" => {
                let key = key()?;
                let _turn = self.turn(key).await?;
                let (_, _, session) = self.control_session(key, p::REVISION.text(input)).await?;
                text(session.interrupt(None).await?)
            }
            "model" => {
                let model = p::MODEL.some(input)?;
                text(
                    self.set_model(key()?, p::REVISION.text(input), model)
                        .await?,
                )
            }
            "answer" => self
                .answer(
                    key()?,
                    p::DIALOG.some(input)?,
                    p::ANSWER.raw(input).unwrap_or(&Value::Null),
                    &caller,
                )
                .await
                .map(|()| json!("answered")),
            "drift" => self.drift().await,
            "spend" => self.spend_view(p::KEY.text(input)).await,
            other => self.coord_op(other, input).await,
        }
    }

    /// The coordination operations of milestone 3b for the lead and the owner.
    async fn coord_op(self: &Arc<Self>, op: &str, input: &Value) -> Result<Value, String> {
        let key = || p::KEY.some(input);
        let text = |t: String| Ok(json!(t));
        match op {
            "queued" => self.queued(input).await,
            "start" => Box::pin(self.start_queued(key()?)).await,
            "cancel" => text(self.cancel_queued(key()?).await?),
            "admission" => Ok(
                match self
                    .admission(&self.cfg(), p::WORKER.text(input), false)
                    .await
                {
                    Ok(_) => json!({ "admit": true, "detail": "a start may go ahead now" }),
                    Err(e) => json!({ "admit": false, "detail": e }),
                },
            ),
            other => Err(format!(
                "unknown work-session op '{other}'; ops: open, status, history, reports, stop, \
                 submit, close, reopen, send, read, interrupt, model, answer, \
                 drift, spend, queued, start, cancel, admission"
            )),
        }
    }

    /// A lane's history or its last reports, as stored.
    async fn ledger(&self, op: &str, key: &str) -> Result<Value, String> {
        let k = key.to_string();
        let store = &self.env.store;
        let rows = if op == "history" {
            store
                .read(move |r| r.lane_history(&k))
                .await
                .map(|h| json!(h))
        } else {
            store
                .read(move |r| r.reports(&k, None, 50))
                .await
                .map(|h| json!(h))
        };
        rows.map_err(|e| e.to_string())
    }

    /// The lane tool (EVR-01, EVR-20, LANE req. 53, 61): only for the current run's own session.
    pub(crate) async fn lane_call(
        self: &Arc<Self>,
        handle: &str,
        session: &str,
        input: &Value,
    ) -> Result<Value, String> {
        let op = p::OP.text(input).unwrap_or_default();
        let key = self
            .key_of(handle)
            .await
            .ok_or(crate::store::lanes::MOVED_ON)?;
        let (rec, _) = self.load(&key).await?;
        let current = rec.open()
            && rec.handle.as_deref() == Some(handle)
            && rec.session_id.as_deref() == Some(session)
            && rec.intent.is_none();
        let run = current.then(|| rec.run_id.clone());
        match op {
            "report" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                if p::NEEDS.raw(input).and_then(Value::as_str) == Some("lead") {
                    p::deprecated("needs: lead", "needs: cataly");
                }
                self.report(&rec, input).await.map(Value::String)
            }
            "submit" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                self.submit(&key, Some(&rec.run_id), p::EVIDENCE.text(input))
                    .await
                    .map(Value::String)
            }
            "worktree" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                let path = p::PATH.some(input)?;
                drop(rec);
                let _turn = self.turn(&key).await?;
                let (mut rec, rev) = self.load(&key).await?;
                if !rec.open()
                    || rec.intent.is_some()
                    || run.as_deref() != Some(rec.run_id.as_str())
                    || rec.handle.as_deref() != Some(handle)
                    || rec.session_id.as_deref() != Some(session)
                {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                if rec.empty_workspace.is_some() {
                    return Err("an empty workspace lane cannot register a worktree".into());
                }
                let _worktree_use = self.worktree_use.read().await;
                let real = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
                let real = real.display().to_string();
                let receipt = format!("worktree {real} registered for work session {key}");
                if !rec.worktrees.contains(&real) {
                    rec.worktrees.push(real);
                    self.save(&rec, Some(rev), None).await?;
                }
                Ok(json!(receipt))
            }
            other => Err(format!(
                "unknown op '{other}'; ops: report, submit, worktree"
            )),
        }
    }

    /// The lane whose current run holds this session handle. The store returns only the lanes
    /// whose record names it; each is parsed and matched.
    pub(crate) async fn key_of(&self, handle: &str) -> Option<String> {
        let wanted = handle.to_owned();
        let records = self
            .env
            .store
            .read(move |r| r.records_with_handle(&wanted))
            .await
            .ok()?;
        records.into_iter().find_map(|record| {
            let rec: Record = serde_json::from_str(&record).ok()?;
            (rec.handle.as_deref() == Some(handle)).then_some(rec.key)
        })
    }

    /// Persist the continuing conversation before the bridge acknowledges its switch (EXT req. 8).
    pub(crate) async fn continue_session(
        &self,
        handle: &str,
        session: &str,
        file: &str,
    ) -> Result<(), String> {
        let key = self
            .key_of(handle)
            .await
            .ok_or("no work session holds this session")?;
        let _turn = self.turn(&key).await?;
        let (mut rec, rev) = self.load(&key).await?;
        if !rec.open() || rec.handle.as_deref() != Some(handle) {
            return Err("no open work session holds this session".into());
        }
        let file = if rec.worker.is_none() {
            crate::sys::fs::canonical_file(std::path::Path::new(file))
                .map_err(|error| error.to_string())?
                .into_os_string()
                .into_string()
                .map_err(|_| "session transcript path is not UTF-8")?
        } else {
            file.into()
        };
        rec.session_id = Some(session.into());
        rec.session_file = Some(file);
        self.save(&rec, Some(rev), None).await?;
        Ok(())
    }

    /// The handle of the open lane whose session this is (a worker's parent, EXT req. 9).
    pub(crate) async fn handle_of_session(&self, session: &str) -> Option<String> {
        if session.is_empty() {
            return None;
        }
        let wanted = session.to_owned();
        let records = self
            .env
            .store
            .read(move |r| r.open_records_with_session(&wanted))
            .await
            .ok()?;
        records.into_iter().find_map(|record| {
            let rec: Record = serde_json::from_str(&record).ok()?;
            (rec.session_id.as_deref() == Some(session))
                .then_some(rec.handle)
                .flatten()
        })
    }

    /// The model barrier's judgement for a lane's main agent (EXT req. 38-39). The bridge reports
    /// the model OMP runs, its thinking level and the fallback OMP announced; the pin or that
    /// fallback (decision 7) passes. Anything else holds a terminal lane's turn and the lead hears
    /// it; a headless lane keeps working, and the finding is told once and shown in its status
    /// (O11). The pin is what OMP resolved the lane's selector to (`resolved`, HOST req. 27);
    /// before the bridge proved one, the record's model and thinking as written.
    pub(crate) async fn model_check(
        &self,
        handle: &str,
        facts: &Value,
        resolved: Option<crate::host::model::Resolution>,
    ) -> (bool, String) {
        let found = match self.key_of(handle).await {
            Some(key) => self.load(&key).await.ok().filter(|(r, _)| r.open()),
            None => None,
        };
        let Some((rec, _)) = found else {
            return (false, "this session belongs to no open lane".into());
        };
        let fact = |key: &str| s(facts, key).filter(|value| !value.is_empty());
        let launch = resolved.as_ref().and_then(|r| r.launch_mode);
        let mut live = crate::host::model::ModelState::from_bridge(facts, launch);
        if facts.get("thinking_journal").is_none() && facts.get("configured_thinking").is_none() {
            // Older bridges can rely on RPC readback to prove a fresh headless auto launch.
            live.configured = resolved
                .as_ref()
                .and_then(|r| r.configured.as_deref())
                .filter(|level| *level == "auto");
        }
        let now = live.routed_model();
        let fell_back = fact("fallback").is_some_and(|selector| live.matches_fallback(selector));
        let (matches, thinking) = resolved.as_ref().map_or_else(
            || {
                (
                    live.matches_legacy_selector(&rec.model),
                    rec.thinking.as_deref(),
                )
            },
            |r| (r.matches_model(live), r.requested.as_deref()),
        );
        if (matches || fell_back)
            && thinking.is_none_or(|level| live.reported_effort(level) == Some(level))
        {
            self.found_model(&rec.key, None);
            return (true, String::new());
        }
        let pin = rec
            .thinking
            .as_ref()
            .map_or_else(|| rec.model.clone(), |t| format!("{}:{t}", rec.model));
        let on = now.as_deref().unwrap_or("an unknown model");
        let detail = format!(
            "pinned {pin}; OMP is on {on} at thinking {}",
            live.configured.or(live.effective).unwrap_or_default()
        );
        let session = self.session(&rec.key);
        if session
            .as_ref()
            .is_some_and(|s| s.snapshot().runtime == "headless")
        {
            let before = self.found_model(&rec.key, Some(&detail));
            // The start told its own finding; a turn tells only a change from it.
            let told_at_start = before.is_none() && session.and_then(|s| s.model_check()).is_some();
            if before.as_deref() != Some(detail.as_str()) && !told_at_start {
                self.alert(&rec.key, "model check", &detail, false).await;
            }
            return (true, String::new());
        }
        self.alert(&rec.key, "model hold", &detail, true).await;
        (
            false,
            format!(
                "Cataly held this turn: {detail}. Cataly was told; never switch models yourself."
            ),
        )
    }

    /// Records the model barrier's finding for a headless lane, or clears it; returns the one
    /// before.
    fn found_model(&self, key: &str, detail: Option<&str>) -> Option<String> {
        let mut found = self
            .model_found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match detail {
            Some(detail) => found.insert(key.to_owned(), detail.to_owned()),
            None => found.remove(key),
        }
    }

    /// What the model check found for a lane that keeps working: at binding, or since then at
    /// the barrier (O11).
    pub(super) fn model_finding(&self, key: &str) -> Option<String> {
        let barrier = self
            .model_found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned();
        barrier.or_else(|| self.session(key).and_then(|s| s.model_check()))
    }

    /// The veto for one shell or subagent-spawn call of a lane session (EXT req. 32-34). The
    /// bridge sends the tool, the command and whether the session file exists; any doubt blocks.
    pub(crate) async fn veto(&self, handle: &str, call: &Value) -> (bool, String) {
        let no = |why: &str| {
            (
                false,
                format!("No command ran: {why}. Report a blocker (kind waiting)."),
            )
        };
        match (s(call, "tool"), call.get("command").and_then(Value::as_str)) {
            (Some("task"), _) if call.get("saved").and_then(Value::as_bool) != Some(true) => {
                no("the session is not on disk yet, so a subagent could not inherit its rules")
            }
            (Some("task"), _) => match self.hello(handle).await {
                Some(_) => (true, String::new()),
                None => no("this session belongs to no open work session"),
            },
            (Some("bash"), Some(command)) => self.shell(handle, command).await,
            _ => no("the call has no command string"),
        }
    }

    /// What the bridge of a lane session needs at hello: key, model pin and whether shell rules
    /// apply (EXT req. 4, 38, 32). `None` for a handle no open lane holds.
    pub(crate) async fn hello(&self, handle: &str) -> Option<(String, String)> {
        let key = self.key_of(handle).await?;
        let (rec, _) = self.load(&key).await.ok()?;
        let pin = match &rec.thinking {
            Some(t) => format!("{}:{t}", rec.model),
            None => rec.model.clone(),
        };
        rec.open().then_some((key, pin))
    }

    /// The worker the lane holding this session handle runs on; `None` for a lane here or none.
    pub(crate) async fn worker_of(&self, handle: &str) -> Option<String> {
        let key = self.key_of(handle).await?;
        self.load(&key).await.ok()?.0.worker
    }

    /// The shell veto for one command of a lane session or its subagents (LANE-30, EXT-31).
    pub(crate) async fn shell(&self, handle: &str, command: &str) -> (bool, String) {
        let Some(key) = self.key_of(handle).await else {
            return (
                false,
                "Blocked: this session belongs to no open work session. No command ran.".into(),
            );
        };
        // Read-only veto: no lane turn is needed, so a concurrent lifecycle operation cannot
        // bounce a model's shell command with "busy".
        let Ok((rec, _)) = self.load(&key).await else {
            return (
                false,
                "Blocked: the work session record is unreadable. No command ran.".into(),
            );
        };
        // A closed lane's run holds no shell rights; its handle may outlive it (fail closed).
        if !rec.open() || rec.handle.as_deref() != Some(handle) {
            return (
                false,
                "Blocked: this session belongs to no open work session. No command ran.".into(),
            );
        }
        if crate::hub::shell_rule::rule_zero(command) {
            (false, "No command ran: built-in shell rule 0 refuses spending through omp usage reset. Only an owner-bound op can spend.".into())
        } else {
            (true, String::new())
        }
    }

    /// Optional authenticated owner authority, shared with the lead's owner-only operations.
    async fn owner_word(&self, input: &Value) -> Result<Option<crate::hub::owner::Word>, String> {
        if p::MESSAGE.raw(input).is_none() {
            return Ok(None);
        }
        crate::hub::owner::word(&self.env.store, input)
            .await
            .map(Some)
    }

    /// The work's words are the owner's (no brief from Cataly): `origin`, else `thread_from`,
    /// names his message, and its text as handed over goes into `stored` as the request, with
    /// Cataly's optional one-line `note`. A request of Cataly's own stays accepted for one version.
    async fn owner_words(
        &self,
        caller: &Caller,
        input: &Value,
        thread_from: Option<&str>,
        note: Option<&str>,
        stored: &mut Value,
    ) -> Result<(), String> {
        let written = [p::REQUEST, p::REQUEST_FILE]
            .iter()
            .any(|param| param.raw(stored).is_some());
        if written {
            if note.is_some() {
                return Err("note goes with origin: the owner's words start the session".into());
            }
            if *caller == Caller::Lead {
                p::deprecated(p::REQUEST.name(), p::ORIGIN.name());
            }
            return Ok(());
        }
        let source = p::ORIGIN.text(input).or(thread_from).ok_or(
            "give origin: the owner's message the work comes from; his words start the work session",
        )?;
        let (tag, mut text) = crate::hub::owner::request(&self.env.store, source).await?;
        if let Some(note) = note {
            let _ = write!(text, "\n\nCataly's note: {note}");
        }
        if let Some(m) = stored.as_object_mut() {
            m.insert(p::REQUEST.name().to_string(), json!(text));
            if p::ORIGIN.raw(input).is_some() {
                m.insert(p::ORIGIN.name().to_string(), json!(tag));
            }
        }
        Ok(())
    }

    /// Every argument check of an open against `config`, without side effects. Independent faults
    /// are reported together, joined with "; and " in the order found; a fault the remaining
    /// checks depend on stops there.
    async fn open_checks(
        &self,
        caller: &Caller,
        input: &Value,
        thread_from: Option<&str>,
        config: &Config,
    ) -> Result<OpenChecked, String> {
        let mut errors = Vec::new();
        let stop = |mut errors: Vec<String>, e: String| {
            errors.push(e);
            errors.join("; and ")
        };
        let kickoff = p::KICKOFF.text(input).and_then(|text| {
            match Self::kickoff_line(text, thread_from.is_some()) {
                Ok(line) => Some(line),
                Err(e) => {
                    errors.push(e);
                    None
                }
            }
        });
        let note = p::NOTE
            .text(input)
            .and_then(|text| match Self::note_line(text) {
                Ok(line) => Some(line),
                Err(e) => {
                    errors.push(e);
                    None
                }
            });
        // Keep the open inputs separate from routing and authorization fields.
        let mut stored = input.clone();
        p::THREAD_FROM.clear(&mut stored);
        p::KICKOFF.clear(&mut stored);
        p::MESSAGE.clear(&mut stored);
        p::NOTE.clear(&mut stored);
        for (param, old) in [
            (p::REQUEST, record::LEGACY_REQUEST),
            (p::REQUEST_FILE, record::LEGACY_REQUEST_FILE),
        ] {
            match param.rename_alias(&mut stored, old) {
                Ok(true) => p::deprecated(old, param.name()),
                Ok(false) => {}
                Err(e) => return Err(stop(errors, e)),
            }
        }
        if let Err(e) = self
            .owner_words(caller, input, thread_from, note.as_deref(), &mut stored)
            .await
        {
            return Err(stop(errors, e));
        }
        let open = match p::parse::<OpenInput>(&stored) {
            Ok(open) => open,
            Err(e) => return Err(stop(errors, format!("work.open: {e}"))),
        };
        if let Err(e) = record::check_workspace_fields(&open, &stored) {
            errors.push(e);
        }
        let owner_tag = if open.workspace.is_some() {
            Self::empty_open_routing(input).unwrap_or_else(|e| {
                errors.push(e);
                None
            })
        } else {
            None
        };
        let valid = record::validate(&open, &config.lanes).map_err(|e| errors.push(e));
        match valid {
            Ok(valid) if errors.is_empty() => {
                Self::lead_workflow(caller, input)?;
                if valid.workflow.is_some() && valid.look_only {
                    return Err(
                        "managed workflows are unavailable in look-only work sessions".into(),
                    );
                }
                Ok(OpenChecked {
                    stored,
                    open,
                    valid,
                    kickoff,
                    owner_tag,
                })
            }
            _ => Err(errors.join("; and ")),
        }
    }

    /// Validation, dedupe, then the start (LANE req. 1-16).
    async fn open(self: &Arc<Self>, caller: &Caller, input: &Value) -> Result<Value, String> {
        let thread_from = p::THREAD_FROM.text(input).map(str::to_string);
        let _threading = thread_from
            .as_deref()
            .zip(p::KEY.text(input))
            .map(|(source, key)| {
                Threading::enter(
                    &self.threading,
                    source,
                    key,
                    p::KICKOFF.text(input).is_some(),
                )
            });
        let config = self.cfg();
        // On one line: the schema test follows `self.<function>(.., input, ..)` by its text.
        let checked = self.open_checks(caller, input, thread_from.as_deref(), &config);
        let OpenChecked {
            stored,
            open,
            mut valid,
            kickoff,
            owner_tag,
        } = checked.await?;
        let empty = open.workspace.is_some();
        if !empty {
            valid.owner_word = self.owner_word(input).await?;
        }
        remote::placement(&config, &valid)?;
        let digest = record::open_digest(
            &open,
            &valid,
            thread_from.as_deref(),
            kickoff.as_deref(),
            owner_tag.as_deref(),
        );
        let _opening = Opening::enter(&self.opening, &valid.key)?;
        let _request = open
            .request_id
            .as_deref()
            .map(|id| Opening::enter(&self.open_requests, id))
            .transpose()?;
        if let Some(rid) = &open.request_id
            && let Some(result) = self.replayed_open(rid.clone(), &digest, empty).await?
        {
            return Ok(result);
        }
        if valid.workflow.is_some() {
            if valid.worker.is_none()
                && config.sessions.runtime == crate::config::session::RuntimeKind::Tern
            {
                return Err("managed workflows need a headless work session".into());
            }
            if !crate::omp::superkit::enabled(&self.env.store).await? {
                return Err("managed Superkit is off; omit workflow for ordinary work".into());
            }
        }
        if let Some((q, _)) =
            docs::get::<queue::Queued>(&self.env.store, docs::QUEUED, &valid.key).await?
            && q.reserves()
        {
            if empty
                && open.request_id.is_some()
                && q.request_id == open.request_id
                && q.workspace_digest.as_deref() == Some(&digest)
            {
                return Ok(json!({ "key": q.key, "outcome": "queued", "repeat": true }));
            }
            return Err(format!(
                "the key {} is reserved by a queued launch; start it with work.start",
                valid.key
            ));
        }
        if empty && owner_tag.is_some() && self.row(&valid.key).await?.is_none() {
            valid.owner_word = self.owner_word(input).await?;
        }
        if let Some(queued) = self
            .wait_for_worker(
                &open,
                &valid,
                &stored,
                &digest,
                thread_from.as_deref(),
                kickoff.as_deref(),
            )
            .await?
        {
            return Ok(queued);
        }
        let result = self
            .open_one(valid, open.request_id.clone(), digest, thread_from, kickoff)
            .await;
        let (outcome, note) = result?;
        Ok(match note {
            Some(note) => json!({ "key": open.key, "outcome": outcome, "worker": note }),
            None => json!({ "key": open.key, "outcome": outcome }),
        })
    }

    fn empty_open_routing(input: &Value) -> Result<Option<String>, String> {
        if let Some(source) = p::THREAD_FROM.raw(input) {
            Self::thread_source(
                source
                    .as_str()
                    .ok_or("thread_from must be discord:<room>/<message>")?,
            )?;
        }
        if p::KICKOFF.raw(input).is_some() && p::KICKOFF.text(input).is_none() {
            return Err("kickoff must be a string".into());
        }
        if p::MESSAGE.raw(input).is_none() {
            return Ok(None);
        }
        let (relay, room, message) = crate::hub::owner::citation(input)?;
        Ok(Some(format!("{relay}:{room}/{message}")))
    }

    async fn replayed_open(
        &self,
        id: String,
        digest: &str,
        empty: bool,
    ) -> Result<Option<Value>, String> {
        let earlier = self
            .env
            .store
            .read(move |r| r.open_dedupe(&id))
            .await
            .map_err(|e| e.to_string())?;
        let Some((saved, key, outcome)) = earlier else {
            return Ok(None);
        };
        if saved != digest {
            return Err("this request ID was used for an open with other inputs".into());
        }
        if let Some(outcome) = outcome {
            return Ok(Some(
                json!({ "key": key, "outcome": outcome, "repeat": true }),
            ));
        }
        if !empty
            || self
                .open_row(&key)
                .await?
                .is_some_and(|(rec, _)| !rec.retryable_empty_open())
        {
            return Err(
                "an earlier open with this request ID is unconfirmed; inspect first".into(),
            );
        }
        Ok(None)
    }

    fn build(v: &record::Validated, config: &Config, run_id: String) -> Record {
        let runtime = if v.worker.is_some() {
            crate::config::session::RuntimeKind::Headless
        } else {
            config.sessions.runtime
        };
        let now = now_ms();
        Record {
            key: v.key.clone(),
            title: v.title.clone(),
            brief: v.brief.clone(),
            checks: v.checks.clone(),
            thread: v.thread.clone(),
            cwd: v.checkout.as_ref().map_or_else(
                || "(allocated on the worker)".into(),
                |checkout| {
                    checkout.worktree.as_ref().map_or_else(
                        || checkout.cwd.display().to_string(),
                        |worktree| worktree.path.clone(),
                    )
                },
            ),
            model: v.model.clone(),
            thinking: v.thinking.clone(),
            origin: v.origin.clone(),
            look_only: v.look_only,
            workflow: v.workflow,
            ceilings: record::Ceilings::default(),
            worktrees: Vec::new(),
            state: State::Starting,
            prev: None,
            outcome: None,
            opened_ms: now,
            closed_ms: None,
            run_id,
            handle: None,
            session_id: None,
            session_file: None,
            earlier_ids: Vec::new(),
            pid: None,
            start_note: None,
            startup_cleanup: Some(crate::host::startup::Cleanup::Unknown),
            pending_reopen: None,
            held_by: None,
            hold_reason: None,
            claim: None,
            submissions: Vec::new(),
            objection: Vec::new(),
            intent: None,
            receipt: Vec::new(),
            lost: None,
            deny: Vec::new(),
            allow: Vec::new(),
            grants: Vec::new(),
            last_block: None,
            doubt: None,
            watch: record::Watch {
                round_ms: now,
                ..record::Watch::default()
            },
            spend: None,
            priority: record::default_priority(),
            runtime,
            worker: v.worker.clone(),
            empty_workspace: None,
            empty_owner_admitted: false,
            empty_kickoff_pending: false,
        }
    }

    async fn open_row(&self, key: &str) -> Result<Option<(Record, Revision)>, String> {
        self.row(key)
            .await?
            .map(|row| {
                let rec = serde_json::from_str(&row.record)
                    .map_err(|e| format!("work session {key} record damaged: {e}"))?;
                Ok((rec, (row.opened_ms, row.revision)))
            })
            .transpose()
    }

    async fn prepare_open(
        &self,
        config: &Config,
        valid: &record::Validated,
        request_id: Option<&str>,
        digest: &str,
        thread_from: Option<&str>,
        has_kickoff: bool,
    ) -> Result<(Record, Revision, PathBuf, Option<String>), String> {
        let prior = self.open_row(&valid.key).await?;
        let reserved = self.workspace_reservation(valid, digest).await?;
        let empty = valid.checkout.is_none();
        if let Some((rec, _)) = &prior
            && !(rec.retryable_empty_open()
                && reserved
                    .as_ref()
                    .is_some_and(|(r, _)| rec.empty_workspace.as_ref() == Some(&r.token))
                && self.session(&rec.key).is_none())
        {
            return Err(format!(
                "the key {} is already used by a work session",
                valid.key
            ));
        }
        if empty && prior.is_none() {
            self.preflight_empty_owner(valid).await?;
        }
        let exe = self
            .admission(
                config,
                valid.worker.as_deref(),
                valid.owner_word.is_some()
                    || prior
                        .as_ref()
                        .is_some_and(|(rec, _)| rec.empty_owner_admitted),
            )
            .await?;
        let worker_link = if empty {
            let worker = valid
                .worker
                .as_deref()
                .ok_or("empty workspace needs a named worker")?;
            Some(self.empty_worker(worker).await?)
        } else {
            None
        };
        if empty {
            self.remember_open_id(request_id, digest, &valid.key)
                .await?;
        }
        if let Some((mut rec, rev)) = prior {
            if self.previous_exit(&rec).await? != Some(crate::host::startup::Cleanup::NotSpawned) {
                return Err("no proof that the original OMP never spawned; inspect first".into());
            }
            self.verify_empty_workspace(&rec).await?;
            rec.state = State::Starting;
            rec.prev = None;
            rec.held_by = None;
            rec.hold_reason = None;
            rec.lost = None;
            rec.start_note = None;
            rec.startup_cleanup = Some(crate::host::startup::Cleanup::NotSpawned);
            rec.run_id = crate::host::random_hex(8);
            let rev = self
                .save(&rec, Some(rev), Some("retrying the original open".into()))
                .await?;
            let note = rec.worker.as_deref().map(workspace::empty_workspace_note);
            return Ok((rec, rev, exe, note));
        }
        let mut rec = Self::build(valid, config, crate::host::random_hex(8));
        rec.empty_kickoff_pending = empty && has_kickoff;
        self.tern_spend(&rec).await?;
        if !empty && let Some(word) = &valid.owner_word {
            crate::hub::owner::once(&self.env.store, word, &format!("lane.open:{}", valid.key))
                .await?;
        }
        let reserved = self.reserve_workspace(valid, digest, reserved).await?;
        if let Some(source) = thread_from {
            rec.thread = Some(self.thread_for(&rec.key, &rec.title, source).await?);
        }
        // Record first, then spawn (LANE req. 15c).
        let (rev, note) = self
            .allocate_workspace(&mut rec, valid, reserved, worker_link.as_deref())
            .await?;
        Ok((rec, rev, exe, note))
    }

    async fn preflight_empty_owner(&self, valid: &record::Validated) -> Result<(), String> {
        if let Some(word) = &valid.owner_word {
            crate::hub::owner::preflight(
                &self.env.store,
                word,
                &format!("lane.open:{}", valid.key),
            )
            .await?;
        }
        Ok(())
    }

    async fn remember_open_id(
        &self,
        request_id: Option<&str>,
        digest: &str,
        key: &str,
    ) -> Result<(), String> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        match self
            .env
            .store
            .lanes(LaneWrite::Dedupe {
                request_id: request_id.into(),
                digest: digest.into(),
                key: key.into(),
            })
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Refused(why) => Err(why),
            _ => Ok(()),
        }
    }

    /// Opens one lane; the outcome and, for a lane on a worker, the line saying where it runs.
    async fn open_one(
        self: &Arc<Self>,
        valid: record::Validated,
        request_id: Option<String>,
        digest: String,
        thread_from: Option<String>,
        kickoff: Option<String>,
    ) -> Result<(String, Option<String>), String> {
        let empty = valid.checkout.is_none();
        let turn = if empty {
            Some(self.turn(&valid.key).await?)
        } else {
            None
        };
        let config = self.cfg();
        let (rec, rev, exe, note) = self
            .prepare_open(
                &config,
                &valid,
                request_id.as_deref(),
                &digest,
                thread_from.as_deref(),
                kickoff.is_some(),
            )
            .await?;
        if !empty {
            let _ = self
                .remember_open_id(request_id.as_deref(), &digest, &rec.key)
                .await;
        }
        let (key, thread) = (rec.key.clone(), rec.thread.clone());
        let outcome = self
            .start(
                rec,
                rev,
                exe,
                &config,
                startup::Ownership::FreshAttempt,
                &mut replies::Reply::default(),
            )
            .await;
        if let Some(rid) = request_id
            && !outcome.starts_with("unconfirmed")
            && !(empty
                && outcome.starts_with("failed")
                && self
                    .open_row(&key)
                    .await?
                    .is_some_and(|(rec, _)| rec.retryable_empty_open()))
        {
            let _ = self
                .env
                .store
                .lanes(LaneWrite::DedupeOutcome {
                    request_id: rid,
                    key: key.clone(),
                    outcome: outcome.clone(),
                })
                .await;
        }
        if outcome.starts_with("failed") {
            return Err(outcome);
        }
        if let (Some(text), Some(thread)) = (kickoff, thread) {
            let text = match (&note, empty) {
                (Some(n), false) => format!("{text}\n{n}"),
                _ => text,
            };
            self.post_kickoff(&key, &thread, &text, turn.as_ref())
                .await?;
        }
        Ok((outcome, note))
    }

    /// Cataly's note on an opening: one line, so the owner's words stay the request.
    fn note_line(text: &str) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() || text.contains('\n') || text.chars().count() > NOTE_MAX {
            return Err(format!(
                "note must be one line of 1 to {NOTE_MAX} characters"
            ));
        }
        Ok(text.to_string())
    }

    /// The lead's kickoff line for a new thread: one line, only with `thread_from`.
    fn kickoff_line(text: &str, new_thread: bool) -> Result<String, String> {
        if !new_thread {
            return Err("kickoff goes with thread_from".into());
        }
        if text.is_empty() || text.contains('\n') || text.chars().count() > KICKOFF_MAX {
            return Err(format!(
                "kickoff must be one line of 1 to {KICKOFF_MAX} characters"
            ));
        }
        Ok(text.to_string())
    }

    /// Posts the kickoff line once into the lane's new thread; a failure is an alert.
    async fn post_kickoff(
        &self,
        key: &str,
        thread: &str,
        text: &str,
        turn: Option<&OwnedMutexGuard<()>>,
    ) -> Result<(), String> {
        let Some(id) = thread.strip_prefix("discord:") else {
            return Ok(());
        };
        let body = evidence::thread_text(text);
        let seed = format!("lane-kickoff:{key}");
        match self.env.threads.post(id, &body, &seed, &[]).await {
            Posted::Confirmed => {
                let now = now_ms();
                if turn.is_some() {
                    let save = async {
                        let (mut rec, rev) = self.load(key).await?;
                        rec.watch.thread_post_ms = Some(now);
                        rec.empty_kickoff_pending = false;
                        self.save(&rec, Some(rev), None).await
                    };
                    save.await.map_err(|e| {
                        format!("Discord confirmed kickoff; recording it failed: {e}")
                    })?;
                } else {
                    self.keep(key, |r| r.watch.thread_post_ms = Some(now)).await;
                }
            }
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                self.alert_home(key, "kickoff not posted", &why, false)
                    .await;
            }
        }
        Ok(())
    }

    fn thread_source(source: &str) -> Result<(&str, &str), String> {
        source
            .strip_prefix("discord:")
            .and_then(|r| r.split_once('/'))
            .filter(|(r, m)| record::origin_ok(&format!("discord:{r}/{m}")))
            .ok_or_else(|| "thread_from must be discord:<room>/<message>".into())
    }

    /// The thread journal's entry for `source`.
    async fn journal(&self, source: &str) -> Result<Option<JournalRow>, String> {
        let src = source.to_string();
        self.env
            .store
            .read(move |r| r.journal(&src))
            .await
            .map_err(|e| e.to_string())
    }

    /// A thread for the lane from the owner's message, journaled before the request (DISC-OUT
    /// req. 53-57). Discord gives a message one thread: once another lane's thread from it is
    /// confirmed, this lane's thread is a thread of its own beside the message, journaled under
    /// `<source>#<key>` (req. 55).
    async fn thread_for(&self, key: &str, title: &str, source: &str) -> Result<String, String> {
        let (room, message) = Self::thread_source(source)?;
        let fingerprint = crate::config::sha256_hex(format!("create:{room}:{title}").as_bytes());
        let first = self.journal(source).await?;
        let alone = first
            .as_ref()
            .is_some_and(|j| j.state == "confirmed" && j.thread.is_some() && j.lane != key);
        let entry = if alone {
            format!("{source}#{key}")
        } else {
            source.to_string()
        };
        let k = key.to_string();
        if let Some(other) = self
            .env
            .store
            .read(move |r| r.journal_of_lane(&k))
            .await
            .map_err(|e| e.to_string())?
            && other != entry
        {
            return Err("this work session already has a thread creation".into());
        }
        let earlier = if alone {
            self.journal(&entry).await?
        } else {
            first
        };
        if let Some(j) = earlier {
            return match (j.state.as_str(), j.thread) {
                ("confirmed", Some(t)) if j.operation == fingerprint && j.lane == key => Ok(format!("discord:{t}")),
                ("created", Some(t)) if j.operation == fingerprint && j.lane == key => Err(Self::unlinked_thread(&t, "the source link was not confirmed")),
                _ => Err("a thread creation for this message is pending or differs; nothing was recreated".into()),
            };
        }
        let journal = |state: &str, thread: Option<String>| LaneWrite::Journal {
            source: entry.clone(),
            lane: key.to_string(),
            parent: room.to_string(),
            operation: fingerprint.clone(),
            state: state.to_string(),
            thread,
        };
        self.write_thread_journal(journal("pending", None)).await?;
        let cut: String = title.chars().take(100).collect();
        match self.env.threads.create(room, message, &cut, alone).await {
            Ok(thread) => self.finish_thread(thread, journal).await,
            Err((false, why)) => {
                let _ = self
                    .env
                    .store
                    .lanes(LaneWrite::JournalDrop {
                        source: entry.clone(),
                    })
                    .await;
                Err(format!("thread not created: {why}"))
            }
            Err((true, why)) => Err(format!("thread creation uncertain, left pending: {why}")),
        }
    }

    /// Make the acknowledged ID durable before the membership or source link request.
    async fn finish_thread(
        &self,
        NewThread {
            id,
            opener,
            add_owner,
        }: NewThread,
        journal: impl Fn(&str, Option<String>) -> LaneWrite,
    ) -> Result<String, String> {
        let state = if opener.is_some() {
            "created"
        } else {
            "confirmed"
        };
        self.write_thread_journal(journal(state, Some(id.clone())))
            .await
            .map_err(|e| format!("Discord created thread {id}; recording it failed: {e}"))?;
        if let Some(add_owner) = add_owner {
            add_owner.await;
        }
        if let Some(link) = opener {
            let seed = format!("link:{id}");
            let posted = match self.env.threads.post(&id, &link, &seed, &[]).await {
                Posted::Confirmed => self
                    .write_thread_journal(journal("confirmed", Some(id.clone())))
                    .await
                    .map_err(|e| format!("recording the confirmed source link failed: {e}")),
                Posted::Rejected(why) => Err(format!("source link rejected: {why}")),
                Posted::Uncertain(why) => Err(format!("source link uncertain: {why}")),
            };
            posted.map_err(|why| Self::unlinked_thread(&id, &why))?;
        }
        Ok(format!("discord:{id}"))
    }

    async fn write_thread_journal(&self, write: LaneWrite) -> Result<(), String> {
        match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Refused(why) => Err(why),
            _ => Ok(()),
        }
    }

    fn unlinked_thread(id: &str, why: &str) -> String {
        format!(
            "Discord created thread {id}, but the work session was not opened: {why}. \
             Check the thread and add the source link if missing, then open with \
             thread=\"discord:{id}\" and the original message as origin, without thread_from or kickoff."
        )
    }

    /// The kickoff may have reached the agent: keep record and process, mark it for inspection.
    async fn unconfirmed(&self, rec: &mut Record, rev: Revision, why: &str) -> String {
        rec.state = State::Held;
        rec.held_by = Some("hub".into());
        rec.hold_reason = Some(why.to_string());
        rec.start_note = Some("unconfirmed".into());
        let _ = self
            .save(rec, Some(rev), Some(format!("start unconfirmed: {why}")))
            .await;
        self.alert(&rec.key, "start unconfirmed", why, true).await;
        format!("unconfirmed: {why}")
    }

    /// Sets the lane's goal (HOST-19) and checks it reads back set in the same session. OMP refusing
    /// the goal is a warning, and the lane runs without one (plan §7); `Err` only when the session
    /// changed during the start.
    async fn set_goal(&self, rec: &Record, session: &Arc<R::Session>) -> Result<(), String> {
        let goal = session.goal("create", Some(&record::objective(rec))).await;
        if !(session.alive()
            && session.snapshot().session_id.as_deref() == rec.session_id.as_deref())
        {
            return Err("the session changed during the start".into());
        }
        let refused = match goal {
            Ok(g)
                if matches!(
                    g.status,
                    crate::host::dialogs::GoalStatus::Active
                        | crate::host::dialogs::GoalStatus::Complete
                ) =>
            {
                return Ok(());
            }
            Ok(g) => format!("goal reads back {:?}", g.status),
            Err(e) => format!("goal not set: {e}"),
        };
        self.alert(
            &rec.key,
            "goal not set",
            &format!("{refused}; the work session runs without a goal"),
            false,
        )
        .await;
        Ok(())
    }

    /// Stores a message in the lane's inbox and waits until its entry is in the session file, it is
    /// in doubt or failed, or the deadline passes.
    async fn deliver_wait(
        &self,
        key: &str,
        session: &Arc<R::Session>,
        text: &str,
        identity: &str,
        deadline: Instant,
        workflow: Option<Workflow>,
    ) -> Result<ReceiptState, String> {
        let mailbox = self.mailbox(key);
        let message = Message {
            sender: workflow.map_or_else(|| HUB_SENDER.into(), inbox::workflow_sender),
            text: text.to_string(),
            urgent: true,
            owner: false,
            identity: Some(identity.to_string()),
            request_id: Some(identity.to_string()),
        };
        let (receipt, id, _) = self
            .inboxes
            .deliver(&mailbox, &message, Some(&**session))
            .await?;
        let Some(id) = id else {
            return Ok(receipt.state);
        };
        loop {
            let state = mailbox.receipt(None, id).await.state;
            if !matches!(state, ReceiptState::Waiting | ReceiptState::Sent)
                || Instant::now() >= deadline
            {
                return Ok(state);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = self.inboxes.flush(&mailbox, Some(&**session)).await;
        }
    }

    /// Lead-to-lane message (EVR req. 59-63, LANE req. 33).
    async fn send(
        &self,
        key: &str,
        text: &str,
        revision: Option<&str>,
        id: Option<&str>,
        mode: SendMode,
    ) -> Result<String, String> {
        let turn = self.turn(key).await?;
        let (rec, rev) = self.load(key).await?;
        if !rec.open() || rec.intent.is_some() {
            return Err("the work session is closed or closing".into());
        }
        if rec.state == State::Held {
            return Err("the work session is held; stop and reopen it to continue".into());
        }
        if revision.is_some_and(|r| r != revision_text(rev)) {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        // Looking up an earlier request writes nothing to OMP, even if its process has exited.
        let mailbox = self.mailbox(key);
        let sender = match mode {
            SendMode::Workflow(workflow) => inbox::workflow_sender(workflow),
            _ => "lead".into(),
        };
        if let Some(id) = id
            && let Ok(Some(found)) = {
                let (t, i) = (key.to_string(), id.to_string());
                self.env.store.read(move |r| r.receipt(&t, &i)).await
            }
        {
            let digest = if matches!(mode, SendMode::Steer) {
                inbox::digest("steer", text)
            } else {
                inbox::prompt_digest(&sender, text)
            };
            if found.digest != digest {
                return Err(
                    "this request ID was used before with different text or workflow".into(),
                );
            }
            let state = match found.inbox_id {
                Some(row) => mailbox.receipt(Some(id.to_string()), row).await.state,
                None => ReceiptState::Duplicate,
            };
            return Ok(format!("message {id} earlier: {state:?}"));
        }
        let session = self
            .session(key)
            .ok_or("the work session is not confirmed live")?;
        if matches!(mode, SendMode::Steer) {
            return self.steer(&rec, session.as_ref(), text, id).await;
        }
        if let SendMode::Workflow(workflow) = mode {
            if !crate::omp::superkit::enabled(&self.env.store).await? {
                return Err("managed Superkit is off; omit workflow for ordinary work".into());
            }
            if rec.look_only || !session.workflows().await.contains(&workflow) {
                return Err(format!(
                    "this lane does not advertise managed {}",
                    workflow.name()
                ));
            }
        }
        let message = Message {
            sender,
            text: text.to_string(),
            urgent: true,
            owner: false,
            identity: None,
            request_id: id.map(str::to_string),
        };
        self.resume_for_answer(key, &session, true, true).await;
        let (receipt, _, notes) = self
            .inboxes
            .deliver(&mailbox, &message, Some(&*session))
            .await?;
        drop(turn);
        self.noted(key, notes, false).await;
        let state = match receipt.inbox_id {
            Some(row) => mailbox.receipt(None, row).await.state,
            None => receipt.state,
        };
        self.nudge.notify_one();
        Ok(format!("{state:?}").to_lowercase())
    }

    fn lead_workflow(caller: &Caller, input: &Value) -> Result<Option<Workflow>, String> {
        let Some(value) = p::WORKFLOW.raw(input) else {
            return Ok(None);
        };
        if *caller != Caller::Lead {
            return Err("only the lead may select a managed workflow".into());
        }
        value
            .as_str()
            .and_then(Workflow::parse)
            .map(Some)
            .ok_or_else(|| "workflow must name one managed Superkit workflow".into())
    }

    fn send_mode(caller: &Caller, input: &Value) -> Result<SendMode, String> {
        match (Self::lead_workflow(caller, input)?, p::STEER.flag(input)) {
            (Some(_), true) => Err("workflow cannot be combined with steer".into()),
            (Some(workflow), false) => Ok(SendMode::Workflow(workflow)),
            (None, true) => Ok(SendMode::Steer),
            (None, false) => Ok(SendMode::Ordinary),
        }
    }

    /// Steers once with a durable receipt. The caller holds the lane's turn (LANE req. 33).
    async fn steer(
        &self,
        rec: &Record,
        session: &R::Session,
        text: &str,
        id: Option<&str>,
    ) -> Result<String, String> {
        use crate::host::DeliverOutcome;
        use crate::store::host::HostWrite;

        let key = rec.key.as_str();
        let snap = session.snapshot();
        if snap.status != Status::Working {
            return Err(
                "steering needs a running turn; send the message again without steer, using the same request ID if supplied".into(),
            );
        }
        let delivery = id.map_or_else(|| crate::host::random_hex(16), str::to_string);
        let fence = format!("steering {delivery}: outcome not yet confirmed");
        // The receipt and fence commit together, including when the caller gave no ID.
        self.env
            .store
            .host(HostWrite::SteerReceipt {
                target: key.to_string(),
                request_id: delivery.clone(),
                digest: crate::host::inbox::digest("steer", text),
                session: snap.handle.clone(),
                fence: fence.clone(),
            })
            .await
            .map_err(|e| e.to_string())?;
        #[cfg(debug_assertions)]
        crate::sys::fault::point("steer_reserved");
        let out = session
            .deliver(crate::host::Delivery {
                expected_session: rec.session_id.clone().unwrap_or_default(),
                text: text.to_string(),
                timing: crate::host::Timing::Working,
                steer: true,
                fresh: false,
            })
            .await;
        #[cfg(debug_assertions)]
        crate::sys::fault::point("steer_written");
        match &out {
            DeliverOutcome::InDoubt(reason) => self.alert_doubt(key, 1, reason).await,
            definite => {
                self.env
                    .store
                    .host(HostWrite::SettleSteer {
                        target: key.to_string(),
                        request_id: delivery,
                        session: snap.handle.clone(),
                        fence,
                        refused: !matches!(definite, DeliverOutcome::Delivered { .. }),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(format!("{out:?}"))
    }

    /// The last transcript entries of the lane's session (LANE req. 33).
    fn read(&self, key: &str, count: Option<u64>) -> Result<Value, String> {
        let session = self.session(key).ok_or("the work session is not live")?;
        let n = usize::try_from(count.unwrap_or(READ_DEFAULT as u64))
            .unwrap_or(READ_DEFAULT)
            .min(READ_MAX);
        let snap = session.snapshot();
        let recent: Vec<_> = snap
            .recent
            .iter()
            .rev()
            .take(n)
            .rev()
            .map(|e| &**e)
            .collect();
        Ok(
            json!({ "status": snap.status, "goal": snap.goal, "dialogs": snap.dialogs, "entries": recent }),
        )
    }

    /// Checks the record and live binding while the caller holds the lane's turn.
    async fn control_session(
        &self,
        key: &str,
        revision: Option<&str>,
    ) -> Result<(Record, Revision, Arc<R::Session>), String> {
        let (rec, rev) = self.load(key).await?;
        if revision.is_some_and(|r| r != revision_text(rev)) || !rec.open() {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        let session = self.session(key).ok_or("the work session is not live")?;
        if session.snapshot().session_id != rec.session_id {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        Ok((rec, rev, session))
    }

    /// Answers the lane's pending dialog (LANE req. 34). An eval approval is the owner's own: the
    /// lead may deny one, never approve it.
    async fn answer(
        &self,
        key: &str,
        dialog: &str,
        answer: &Value,
        caller: &Caller,
    ) -> Result<(), String> {
        let session = self.session(key).ok_or("the work session is not live")?;
        let (rec, _) = self.load(key).await?;
        let snapshot = session.snapshot();
        if !rec.open() || rec.intent.is_some() || snapshot.session_id != rec.session_id {
            return Err("the work session is closed, closing or bound to another session".into());
        }
        let asked = snapshot.dialogs.iter().find(|d| d.id == dialog);
        if !may_answer(caller, asked, answer) {
            return Err(EVAL_OWNERS.into());
        }
        let id = rec.session_id.unwrap_or_default();
        session.answer(&id, dialog, answer).await
    }

    pub(super) async fn empty_retry_action(&self, key: &str) -> Result<&'static str, String> {
        let queued = docs::get::<queue::Queued>(&self.env.store, docs::QUEUED, key).await?;
        Ok(if queued.is_some_and(|(q, _)| q.reserves()) {
            "start"
        } else {
            "open"
        })
    }

    /// The drift report (LANE req. 71); changes nothing.
    async fn drift(&self) -> Result<Value, String> {
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            let live = self
                .session(&rec.key)
                .map(|s| s.snapshot().session_id.clone());
            let issue = match live {
                None => Some("session gone".to_string()),
                Some(id) if id != rec.session_id => {
                    Some(format!("live session {id:?} differs from the record"))
                }
                Some(_) => None,
            };
            let empty = rec
                .checks
                .is_empty()
                .then_some("empty completion condition");
            if issue.is_some() || empty.is_some() {
                out.push(json!({ "key": rec.key, "issue": issue, "checks": empty }));
            }
        }
        Ok(Value::Array(out))
    }

    /// Owner messages in a thread go to the one open lane that names it (DISC-IN req. 41-42).
    /// `None`: no lane owns it; `Some(Err)`: held (two lanes claim it).
    pub(crate) async fn route(&self, relay: &str, room: &str) -> Option<Result<String, String>> {
        self.owner(relay, room).await.ok().flatten()
    }

    /// [`Self::route`] with a failed read told apart (`Err`), for a caller that must not take a
    /// read it could not make for "no lane owns it".
    pub(crate) async fn owner(
        &self,
        relay: &str,
        room: &str,
    ) -> Result<Option<Result<String, String>>, String> {
        let thread = format!("{relay}:{room}");
        let mut owners = self
            .env
            .store
            .read(move |r| r.open_keys_in_thread(&thread))
            .await
            .map_err(|e| e.to_string())?;
        Ok(match owners.len() {
            0 => None,
            1 => owners.pop().map(Ok),
            _ => Some(Err(format!(
                "work sessions {} all claim this thread",
                owners.join(", ")
            ))),
        })
    }

    /// The turn the work session runs now ([`crate::host::running_turn`]); `None` when it runs
    /// none.
    pub(crate) fn running_turn(&self, key: &str) -> Option<i64> {
        crate::host::running_turn(&self.session(key)?.snapshot())
    }

    /// Interrupts the work session's turn only while it is still the one [`Self::running_turn`]
    /// named, so a stop never lands on a later turn.
    pub(crate) async fn interrupt_turn(
        self: &Arc<Self>,
        key: &str,
        turn: i64,
    ) -> Result<String, String> {
        let _turn = self.turn(key).await?;
        let (_, _, session) = self.control_session(key, None).await?;
        session.interrupt(Some(turn)).await
    }

    /// Whether thread `room` of `relay`, started from the message `source` in `parent`, is a
    /// lane's: an open lane names it, or a lane being opened (or queued for its worker) created it.
    /// The open journals the creation before it saves the lane record, which waits for the worktree
    /// (on a worker, after a push) or for the worker, so the record alone would let the lead's answer
    /// into the thread before the kickoff. Each read sees the store as it is then, and the open can
    /// save the record between two of them, so they follow the open's own order: the journal, then
    /// the record it names (none yet: being opened), then the open lanes, which hold a record saved
    /// since.
    pub(crate) async fn claims_thread(
        &self,
        relay: &str,
        room: &str,
        parent: &str,
        source: &str,
    ) -> bool {
        let origin = format!("{relay}:{parent}/{source}");
        if let Ok(Some(journal)) = self.env.store.read(move |r| r.journal(&origin)).await
            && matches!(self.row(&journal.lane).await, Ok(None))
        {
            return true;
        }
        self.route(relay, room).await.is_some()
    }

    /// The thread a work session made from the message `source` in `parent` of `relay`, from its
    /// journal (DISC-OUT req. 54), for the lead's answer to that message when Cataly takes work
    /// threads. The journal is read first and the running opens after it: an open marks its
    /// message, then its key, before it journals, and leaves both after its record, start and
    /// kickoff, so a confirmed entry whose open no longer runs has its kickoff out. An open with no
    /// kickoff has nothing to wait for once its thread is confirmed. A launch queued for its worker
    /// posts its kickoff only when it starts; the answer does not wait for that. An unreadable
    /// journal claims nothing, as in [`Self::claims_thread`].
    pub(crate) async fn made_thread(&self, relay: &str, parent: &str, source: &str) -> MadeThread {
        let origin = format!("{relay}:{parent}/{source}");
        let read = origin.clone();
        let journal = self
            .env
            .store
            .read(move |r| r.journal(&read))
            .await
            .ok()
            .flatten();
        let kickoff = self
            .threading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(marked, key, _)| {
                *marked == origin && journal.as_ref().is_none_or(|j| j.lane == *key)
            })
            .map(|(_, _, kickoff)| *kickoff);
        let Some(journal) = journal else {
            return match kickoff {
                Some(_) => MadeThread::Opening(None),
                None => MadeThread::None,
            };
        };
        let thread = (journal.state == "confirmed")
            .then_some(journal.thread)
            .flatten();
        let waits = kickoff.unwrap_or_else(|| {
            self.opening
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&journal.lane)
        });
        match thread {
            Some(thread) if !waits => MadeThread::Made(thread),
            thread if waits || kickoff.is_some() => MadeThread::Opening(thread),
            _ => MadeThread::None,
        }
    }

    /// Hands an owner message from a lane's thread to that lane (DISC-IN req. 42).
    pub(crate) async fn hand_off(
        &self,
        key: &str,
        message: Message,
    ) -> Result<crate::host::inbox::Receipt, String> {
        let (rec, _) = self.load(key).await?;
        if rec.intent.is_some() || rec.state == State::Closing {
            return Err("the work session is closing".into());
        }
        let session = self.session(key);
        if session
            .as_ref()
            .is_some_and(|s| s.snapshot().session_id != rec.session_id)
        {
            return Err("the work session's identity cannot be verified".into());
        }
        if let Some(s) = &session
            && life::is_answer(
                &message.sender,
                message.urgent,
                message.owner,
                message.identity.as_deref(),
            )
        {
            self.resume_for_answer(key, s, true, false).await;
        }
        let mailbox = self.mailbox(key);
        let (receipt, _, notes) = self
            .inboxes
            .deliver(&mailbox, &message, session.as_deref())
            .await?;
        self.noted(key, notes, false).await;
        // A message the lane's goal keeps out is told at once (LANE req. 47), as for the lead's.
        self.nudge.notify_one();
        Ok(receipt)
    }

    /// The receipt of a hand-off by request ID.
    pub(crate) async fn receipt(
        &self,
        key: &str,
        request_id: &str,
    ) -> Option<crate::host::inbox::Receipt> {
        let (t, i) = (key.to_string(), request_id.to_string());
        let found = self
            .env
            .store
            .read(move |r| r.receipt(&t, &i))
            .await
            .ok()??;
        let id = found.inbox_id?;
        Some(
            self.mailbox(key)
                .receipt(Some(request_id.to_string()), id)
                .await,
        )
    }

    /// The thread's status from lane state (DESIGN 12.2 C17). A closed lane leaves the thread
    /// alone while another lane on it is open: done would end that lane's thread (LANE req. 42).
    /// That check and the change run under `closing`.
    async fn status_word(&self, rec: &Record) {
        let Some(full) = rec.thread.as_deref() else {
            return;
        };
        let Some(thread) = full.strip_prefix("discord:") else {
            return;
        };
        let (_one, others) = if rec.state == State::Closed {
            let one = self.closing.lock().await;
            match self.others_open(rec, full).await {
                Ok(n) => (Some(one), n),
                Err(e) => {
                    log::info(
                        "thread status not set",
                        &[("lane", &rec.key), ("error", &e)],
                    );
                    return;
                }
            }
        } else {
            (None, 0)
        };
        let Some(status) = thread_status(rec.state, others) else {
            return;
        };
        if let Err(e) = self.env.threads.status(thread, status).await {
            log::info(
                "thread status not set",
                &[("lane", &rec.key), ("error", &e)],
            );
        }
    }

    /// Spend per lane (WS-22): its session and its subagents' totals over the lane's interval.
    async fn spend_view(&self, key: Option<&str>) -> Result<Value, String> {
        let rows = match key {
            Some(k) => self.row(k).await?.into_iter().collect(),
            None => self
                .env
                .store
                .read(|r| r.lanes(false))
                .await
                .map_err(|e| e.to_string())?,
        };
        let mut out = Vec::new();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            let totals = rec.spend.map_or_else(|| self.read_spend(&rec), Ok);
            out.push(match totals {
                Ok((tokens, cost)) => json!({ "key": rec.key, "tokens": tokens, "cost_usd": cost }),
                Err(issue) => json!({ "key": rec.key, "tokens": "unknown", "cost_usd": "unknown", "issue": issue }),
            });
        }
        Ok(json!({
            "lanes": out,
            "note": "cost is OMP's per-call estimate at API list prices, not an invoice"
        }))
    }

    /// Reads the lane's session file and its subagent and advisor transcripts incrementally (WS req.
    /// 30-35), so the totals include the spend of subagents. The reader is kept
    /// only while the lane's session is live; the final read at close drops it (the record keeps
    /// the totals), so closed lanes leave no reader behind.
    fn read_spend(&self, rec: &Record) -> Result<(f64, f64), String> {
        let file = rec.session_file.as_deref().ok_or("no session file")?;
        if let Some(worker) = &rec.worker {
            return Err(format!("the session file is on {worker}"));
        }
        let live = self.live_map().contains_key(&rec.key);
        let mut map = self.spend.lock().unwrap_or_else(PoisonError::into_inner);
        let tree = map.entry(rec.key.clone()).or_default();
        let totals = tree
            .read(Path::new(file), rec.opened_ms)
            .map(|(tokens, cost, _)| (tokens, cost));
        if !live {
            map.remove(&rec.key);
        }
        totals
    }
}

/// The thread status for a lane in `state` (DESIGN 12.2 C17); `others` is how many other lanes on
/// the thread are open. `None` for a closed lane that shares its thread with an open one: done is
/// refused while a lane is open.
fn thread_status(state: State, others: usize) -> Option<ThreadStatus> {
    (state != State::Closed || others == 0).then(|| ThreadStatus::of(state))
}

/// The turn lock of `key`. Locks that nobody holds or waits for are dropped first (a new one is
/// made when their key is used again), so the map holds only locks in use and the one returned.
fn turn_lock(
    turns: &Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    key: &str,
) -> Arc<AsyncMutex<()>> {
    let mut map = turns.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|k, lock| k == key || Arc::strong_count(lock) > 1);
    Arc::clone(map.entry(key.to_string()).or_default())
}

/// Owns the open across awaits for either the direct or queued entry point.
struct Opening<'a> {
    keys: &'a Mutex<Vec<String>>,
    key: String,
}

impl<'a> Opening<'a> {
    fn enter(keys: &'a Mutex<Vec<String>>, key: &str) -> Result<Self, String> {
        let mut opening = keys.lock().unwrap_or_else(PoisonError::into_inner);
        if opening.iter().any(|open| open == key) {
            return Err(format!("busy: lane {key} is being opened"));
        }
        opening.push(key.to_string());
        Ok(Self {
            keys,
            key: key.into(),
        })
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key| key != &self.key);
    }
}

/// Marks the message an open makes a thread from for the whole open ([`Lanes::made_thread`]).
/// Two opens from one message each mark their lane; only the original lane can hold the reply.
struct Threading<'a> {
    marks: &'a Mutex<Vec<(String, String, bool)>>,
    mark: (String, String, bool),
}

impl<'a> Threading<'a> {
    fn enter(
        marks: &'a Mutex<Vec<(String, String, bool)>>,
        source: &str,
        lane: &str,
        kickoff: bool,
    ) -> Self {
        let mark = (source.to_string(), lane.to_string(), kickoff);
        marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(mark.clone());
        Self { marks, mark }
    }
}

impl Drop for Threading<'_> {
    fn drop(&mut self) {
        let mut marks = self.marks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = marks.iter().position(|m| *m == self.mark) {
            marks.swap_remove(at);
        }
    }
}

/// One flush or delivery of a lane's inbox at a time, as the lead's inbox has one: two at once
/// read the same pending rows, or the same batch to resend, and both write them to the lane
/// (PATCH-01 rules 4 and 11). A lock is held only around the store and session calls of one flush
/// or delivery, never while its notes are acted on ([`Lanes::noted`]), so the lock order is always
/// the lane's turn, then its inbox.
#[derive(Default)]
struct Inboxes(Mutex<HashMap<String, Arc<AsyncMutex<()>>>>);

impl Inboxes {
    async fn flush<S: Control>(
        &self,
        mailbox: &Mailbox,
        session: Option<&S>,
    ) -> Result<Vec<Note>, StoreError> {
        let _one = turn_lock(&self.0, &mailbox.target).lock_owned().await;
        mailbox.flush(session, false).await
    }

    async fn deliver<S: Control>(
        &self,
        mailbox: &Mailbox,
        message: &Message,
        session: Option<&S>,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        let _one = turn_lock(&self.0, &mailbox.target).lock_owned().await;
        mailbox.deliver(message, session, false).await
    }
}

/// The checked parts of a work.open call, ready for dedupe and the start.
struct OpenChecked {
    stored: Value,
    open: OpenInput,
    valid: record::Validated,
    kickoff: Option<String>,
    owner_tag: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn registration_lane(
        store: Store,
        dir: &Path,
    ) -> (Arc<Lanes<crate::host::headless::Headless>>, Record) {
        let config = Config::default();
        let input = record::OpenInput {
            key: "registration".into(),
            title: "Register work".into(),
            brief: Some("Keep this worktree".into()),
            model: Some("fake/primary".into()),
            cwd: Some(dir.display().to_string()),
            checks: json!([{ "kind": "command", "argv": ["true"] }]),
            ..record::OpenInput::default()
        };
        let valid = record::validate(&input, &config.lanes).unwrap();
        let mut rec =
            Lanes::<crate::host::headless::Headless>::build(&valid, &config, "run".into());
        rec.state = State::Running;
        rec.handle = Some("handle".into());
        rec.session_id = Some("session".into());
        let (_, config) = watch::channel(Arc::new(config));
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("registration does not contact Discord")),
        ));
        let lanes = Lanes::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("registration does not emit lifecycle events")),
            make: Box::new(|_, _, _| panic!("registration does not start sessions")),
            bridge_link: Arc::new(|| panic!("registration does not start a bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("registration does not nudge the lead")),
            threads,
        });
        lanes.save(&rec, None, Some("opened".into())).await.unwrap();
        (lanes, rec)
    }

    #[tokio::test]
    async fn open_reports_a_bad_note_and_a_missing_model_together_and_opens_nothing() {
        let (store, _writer, dir) = crate::store::tests::open_temp("open-faults");
        let (_, config) = watch::channel(Arc::new(Config::default()));
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("a refused open does not contact Discord")),
        ));
        let lanes = Lanes::<crate::host::headless::Headless>::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("a refused open emits no events")),
            make: Box::new(|_, _, _| panic!("a refused open starts no session")),
            bridge_link: Arc::new(|| panic!("a refused open starts no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("a refused open does not nudge the lead")),
            threads,
        });
        let input = json!({
            "key": "two-faults",
            "title": "Two faults",
            "request": "Do the thing",
            "note": "one\ntwo",
            "cwd": dir.display().to_string(),
            "checks": [{ "kind": "command", "argv": ["true"] }],
        });
        assert_eq!(
            lanes.open(&Caller::Lead, &input).await.err(),
            Some(format!(
                "note must be one line of 1 to {NOTE_MAX} characters; and \
                 no model: give one or set [work] model"
            ))
        );
        assert!(lanes.row("two-faults").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn ops_counts_exclude_unreadable_records() {
        use crate::jobs::ops::render::work::Line;

        let (store, _writer, dir) = crate::store::tests::open_temp("ops-counts");
        let (lanes, running) = registration_lane(store, &dir).await;
        let mut waiting = running.clone();
        waiting.key = "waiting".into();
        waiting.title = "Waiting for worker".into();
        waiting.run_id = "waiting-run".into();
        waiting.state = State::Held;
        waiting.worker = Some("remote".into());
        waiting.lost = Some("disconnected".into());
        lanes
            .save(&waiting, None, Some("opened".into()))
            .await
            .unwrap();

        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute(
            "INSERT INTO lanes (key, state, opened_ms, revision, record)
             VALUES ('broken', 'held', 1, 1, '{}')",
            [],
        )
        .unwrap();

        let counts = lanes.ops_counts().await;
        assert_eq!((counts.running, counts.waiting), (1, 1));
        assert_eq!(counts.workers, HashMap::from([("remote".into(), (1, 1))]));
        assert_eq!(
            counts.work,
            [
                Line {
                    key: running.key,
                    run: running.run_id,
                    title: running.title,
                    status: ThreadStatus::Working,
                    todo_counts: None,
                    context_percent: None,
                },
                Line {
                    key: waiting.key,
                    run: waiting.run_id,
                    title: waiting.title,
                    status: ThreadStatus::NeedsYou,
                    todo_counts: None,
                    context_percent: None,
                },
            ]
        );
        assert_eq!(
            counts.work_error.as_deref(),
            Some("work session broken has an unreadable record")
        );
    }

    #[tokio::test]
    async fn voice_reports_follow_the_current_run_after_reopen() {
        let (store, _writer, dir) = crate::store::tests::open_temp("voice-reports");
        let (lanes, mut rec) = registration_lane(store.clone(), &dir).await;
        let base = rec.opened_ms;
        for (key, thread, state) in [
            ("alpha", "t2", State::Running),
            ("omega", "t1", State::Running),
            ("closed", "t3", State::Closed),
        ] {
            let mut other = rec.clone();
            other.key = key.into();
            other.thread = Some(thread.into());
            other.state = state;
            other.closed_ms = (state == State::Closed).then_some(base + 350);
            lanes
                .save(&other, None, Some("opened".into()))
                .await
                .unwrap();
        }
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let report = |key, number, run, at_ms, kind, text| {
            db.execute(
                "INSERT INTO reports (key, number, run_id, at_ms, kind, text, evidence, new_items, relay) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', 0, 'posted')",
                rusqlite::params![key, number, run, at_ms, kind, text],
            )
            .unwrap();
        };
        report("registration", 1, "run", base + 100, "stopped", "old run");
        report("alpha", 1, "run", base + 300, "progress", "older number");
        report("alpha", 2, "run", base + 200, "progress", "alpha");
        report("omega", 1, "run", base + 200, "progress", "omega");
        report("closed", 1, "run", base + 350, "finished", "closed");

        let line = |key, kind, at_ms, text| {
            format!(
                "{key} ({kind}, {}): {text}",
                crate::jobs::instant_text(at_ms)
            )
        };
        let alpha = line("alpha", "progress", base + 200, "alpha");
        let omega = line("omega", "progress", base + 200, "omega");
        let old = line("registration", "stopped", base + 100, "old run");
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [omega.as_str(), alpha.as_str(), old.as_str()].join("\n")
        );

        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.run_id = "reopened".into();
        rec.opened_ms = base + 150;
        assert!(matches!(
            store
                .lanes(LaneWrite::Save {
                    key: rec.key.clone(),
                    state: rec.state.name().into(),
                    outcome: None,
                    thread: rec.thread.clone(),
                    opened_ms: rec.opened_ms,
                    closed_ms: None,
                    record: serde_json::to_string(&rec).unwrap(),
                    expect: Some(rev),
                    note: Some("reopened".into()),
                    owner: None,
                })
                .await
                .unwrap(),
            LaneDone::Saved(_)
        ));
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [omega.as_str(), alpha.as_str()].join("\n")
        );

        report(
            "registration",
            2,
            "reopened",
            base + 200,
            "progress",
            "new run",
        );
        let new = line("registration", "progress", base + 200, "new run");
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [new.as_str(), omega.as_str(), alpha.as_str()].join("\n")
        );
        assert_eq!(
            lanes.newest_reports(2, 350).await.unwrap(),
            [new.as_str(), omega.as_str()].join("\n")
        );
    }

    #[tokio::test]
    async fn thread_owner_matches_only_open_lanes_and_orders_conflicts() {
        let (store, _writer, dir) = crate::store::tests::open_temp("thread-owner");
        let (lanes, _) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record) VALUES
             ('another-room', 'running', 'discord:100', 1, 0, '{}'),
             ('another-relay', 'running', 'slack:10', 1, 0, '{}'),
             ('finished', 'closed', 'discord:10', 1, 0, '{}');",
        )
        .unwrap();
        assert_eq!(lanes.owner("discord", "10").await.unwrap(), None);

        db.execute(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record)
             VALUES ('zeta', 'running', 'discord:10', 1, 0, '{}')",
            [],
        )
        .unwrap();
        assert_eq!(
            lanes.owner("discord", "10").await.unwrap(),
            Some(Ok("zeta".into()))
        );

        db.execute_batch(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record) VALUES
             ('epsilon', 'closing', 'discord:10', 1, 0, '{}'),
             ('delta', 'rejected', 'discord:10', 1, 0, '{}'),
             ('charlie', 'claimed', 'discord:10', 1, 0, '{}'),
             ('bravo', 'held', 'discord:10', 1, 0, '{}'),
             ('alpha', 'starting', 'discord:10', 1, 0, '{}');",
        )
        .unwrap();
        assert_eq!(
            lanes.owner("discord", "10").await.unwrap(),
            Some(Err(
                "work sessions alpha, bravo, charlie, delta, epsilon, zeta all claim this thread"
                    .into()
            ))
        );
        db.execute(
            "UPDATE lanes SET state = 'closed' WHERE thread = 'discord:10'",
            [],
        )
        .unwrap();
        assert_eq!(lanes.owner("discord", "10").await.unwrap(), None);
    }

    #[tokio::test]
    async fn shell_veto_does_not_need_the_busy_lane_turn() {
        let (store, _writer, dir) = crate::store::tests::open_temp("shell-no-turn");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let _turn = lanes.turn(&rec.key).await.unwrap();
        assert!(lanes.shell("handle", "git push origin main").await.0);
        assert!(!lanes.shell("handle", "omp usage reset").await.0);
        assert!(!lanes.shell("unknown", "ls").await.0);
    }

    #[tokio::test]
    async fn worktree_registration_waits_for_the_turn_before_reserving_paths() {
        let (store, _writer, dir) = crate::store::tests::open_temp("registration-order");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let lock = turn_lock(&lanes.turns, &rec.key);
        let held = lock.clone().lock_owned().await;
        let input = json!({ "op": "worktree", "path": dir.display().to_string() });
        let mut registration = std::pin::pin!(lanes.lane_call("handle", "session", &input));
        std::future::poll_fn(|cx| {
            assert!(registration.as_mut().poll(cx).is_pending());
            // Map, this handle, held turn, and the registration waiting for that turn.
            if Arc::strong_count(&lock) == 4 {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        let paths = lanes
            .worktree_use
            .try_write()
            .expect("a registration waiting for its turn must not reserve paths");
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.state = State::Closed;
        rec.closed_ms = Some(now_ms());
        rec.outcome = Some("completed".into());
        lanes.save(&rec, Some(rev), None).await.unwrap();
        drop(paths);
        drop(held);
        assert_eq!(
            registration.await.unwrap_err(),
            crate::store::lanes::MOVED_ON
        );
        assert_eq!(
            lanes.load(&rec.key).await.unwrap().0.worktrees,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn worktree_registration_reports_store_refusal() {
        let (store, _writer, dir) = crate::store::tests::open_temp("registration-store");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER refuse_registration BEFORE UPDATE ON lanes
             BEGIN SELECT RAISE(FAIL, 'registration denied'); END;",
        )
        .unwrap();
        let result = lanes
            .lane_call(
                "handle",
                "session",
                &json!({ "op": "worktree", "path": dir.display().to_string() }),
            )
            .await;
        assert!(result.unwrap_err().contains("registration denied"));
        assert_eq!(
            lanes.load(&rec.key).await.unwrap().0.worktrees,
            Vec::<String>::new()
        );
    }

    /// Bookkeeping that finds its change already made (a turn start of a running lane, the idle
    /// reset of a lane never noticed active) writes nothing; a real change is written once.
    #[tokio::test]
    async fn bookkeeping_without_a_change_writes_nothing() {
        let (store, _writer, dir) = crate::store::tests::open_temp("keep-unchanged");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE lane_writes (key TEXT NOT NULL);
             CREATE TRIGGER count_lane_writes AFTER UPDATE ON lanes
             BEGIN INSERT INTO lane_writes VALUES (new.key); END;",
        )
        .unwrap();
        let writes = || -> i64 {
            db.query_row("SELECT count(*) FROM lane_writes", [], |r| r.get(0))
                .unwrap()
        };
        lanes
            .keep_if(&rec.key, |r| {
                std::mem::replace(&mut r.watch.active_noticed, false)
            })
            .await;
        assert_eq!(writes(), 0);
        lanes
            .keep_if(&rec.key, |r| {
                !std::mem::replace(&mut r.watch.active_noticed, true)
            })
            .await;
        assert_eq!(writes(), 1);
        assert!(lanes.load(&rec.key).await.unwrap().0.watch.active_noticed);
    }

    /// Closed lanes leave no turn lock behind, and a lock in use is never replaced.
    #[tokio::test]
    async fn turn_locks_of_finished_lanes_are_dropped() {
        let turns = Mutex::new(HashMap::new());
        for n in 0..1000 {
            let _turn = turn_lock(&turns, &format!("lane-{n}")).lock_owned().await;
        }
        assert!(
            turns.lock().unwrap().len() <= 1,
            "{}",
            turns.lock().unwrap().len()
        );
        let held = turn_lock(&turns, "busy").lock_owned().await;
        for n in 0..10 {
            drop(turn_lock(&turns, &format!("other-{n}")));
        }
        let again = turn_lock(&turns, "busy");
        assert!(
            again.try_lock().is_err(),
            "the held lock is the one returned"
        );
        drop(held);
        assert!(again.try_lock().is_ok());
    }

    /// A closed lane marks its thread done only when no other lane on the thread is open (DESIGN
    /// C17, LANE req. 42).
    #[test]
    fn a_closed_lane_leaves_a_shared_thread_open() {
        assert_eq!(thread_status(State::Closed, 0), Some(ThreadStatus::Done));
        assert_eq!(thread_status(State::Closed, 1), None);
        assert_eq!(
            thread_status(State::Running, 1),
            Some(ThreadStatus::Working)
        );
        assert_eq!(thread_status(State::Held, 1), Some(ThreadStatus::NeedsYou));
    }

    /// A forum tag is found by its name in either language.
    #[test]
    fn thread_statuses_are_named_in_either_language() {
        for status in ThreadStatus::ALL {
            for lang in [Language::Korean, Language::English] {
                assert_eq!(ThreadStatus::named(status.word(lang)), Some(status));
            }
        }
        assert_eq!(ThreadStatus::named("bug"), None);
    }

    /// Two flushes of one lane's inbox at once (a turn end and the confirmation beat, a lead's
    /// message and `deliver_wait`'s poll) read the same pending rows, or the same batch to resend:
    /// the lane must get them once, not once per flush.
    #[tokio::test]
    async fn concurrent_lane_flushes_write_a_batch_once() {
        use crate::host::testing::{Fake, spec};
        use crate::store::tests::open_temp;

        let writes = |fake: &Fake| fake.seen("prompt").len() + fake.seen("follow_up").len();
        let message = Message {
            sender: crate::host::inbox::LEAD.into(),
            text: "one".into(),
            urgent: true,
            owner: false,
            identity: None,
            request_id: None,
        };
        let inboxes = Inboxes::default();

        // Pending rows: one batch carries them.
        let (store, _writer, _dir) = open_temp("lane-inbox-pending");
        let mailbox = Mailbox {
            target: "lane-1".into(),
            store,
        };
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        mailbox.admit(&message).await.unwrap();
        let (a, b) = tokio::join!(
            inboxes.flush(&mailbox, Some(&*session)),
            inboxes.flush(&mailbox, Some(&*session))
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(writes(&fake), 1, "the pending row was written twice");

        // A batch to resend: its process gone, the same session bound again without its entry.
        let (store, _writer, _dir) = open_temp("lane-inbox-resend");
        let mailbox = Mailbox {
            target: "lane-2".into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.write_entries = false);
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        mailbox.admit(&message).await.unwrap();
        inboxes.flush(&mailbox, Some(&*session)).await.unwrap();
        assert_eq!(writes(&fake), 1);
        session.close(false).await.unwrap();
        let next = Fake::start();
        next.set(|s| {
            s.file = fake.file();
            s.write_entries = false;
        });
        let (resumed, _) = next.bind(spec("h2", None)).await.unwrap();
        let (a, b) = tokio::join!(
            inboxes.flush(&mailbox, Some(&*resumed)),
            inboxes.flush(&mailbox, Some(&*resumed))
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(writes(&next), 1, "the batch was resent twice");
    }

    /// An eval approval waits for the owner: the lead may deny or cancel it, never approve it;
    /// any other dialog, and every answer of the owner's, goes through.
    #[test]
    fn the_lead_never_approves_a_lanes_eval_approval() {
        use crate::host::dialogs::DialogKind;
        let dialog = |title: &str| crate::host::Dialog {
            id: "d".into(),
            title: Some(title.into()),
            message: None,
            kind: DialogKind::Approval,
            options: Some(vec!["Approve".into(), "Deny".into()]),
            secret: false,
            questions: None,
            html: None,
        };
        let eval = dialog("Allow tool: eval\nLanguage: javascript\nCode:\nconsole.log(1)");
        let bash = dialog("Allow tool: bash\nCommand: ls");
        let approve = json!({ "value": "Approve" });
        let deny = json!({ "value": "Deny" });
        let cancel = json!({ "cancelled": true });
        assert!(!may_answer(&Caller::Lead, Some(&eval), &approve));
        assert!(!may_answer(
            &Caller::Lead,
            Some(&eval),
            &json!({ "value": "Approve Once" })
        ));
        assert!(may_answer(&Caller::Lead, Some(&eval), &deny));
        assert!(may_answer(&Caller::Lead, Some(&eval), &cancel));
        assert!(may_answer(&Caller::Owner, Some(&eval), &approve));
        assert!(may_answer(&Caller::Lead, Some(&bash), &approve));
        assert!(
            may_answer(&Caller::Lead, None, &approve),
            "no such dialog: the session says so"
        );
    }

    const SOURCE: &str = "discord:100000000000000010/100000000000000040";

    /// A thread client answering each creation with the next of `answers`, recording each as
    /// (message, alone).
    struct Making {
        answers: Mutex<Vec<Result<String, (bool, String)>>>,
        made: Mutex<Vec<(String, bool)>>,
        opener: Option<Posted>,
        posting: Notify,
    }

    impl Threads for Making {
        fn post<'a>(
            &'a self,
            thread: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a [attach::File],
        ) -> BoxFut<'a, Posted> {
            assert_eq!(thread, "52");
            self.posting.notify_one();
            match &self.opener {
                Some(posted) => Box::pin(std::future::ready(posted.clone())),
                None => Box::pin(std::future::pending()),
            }
        }

        fn status<'a>(&'a self, _: &'a str, _: ThreadStatus) -> BoxFut<'a, Result<(), String>> {
            panic!("thread creation sets no status")
        }

        fn create<'a>(
            &'a self,
            _: &'a str,
            message: &'a str,
            _: &'a str,
            alone: bool,
        ) -> BoxFut<'a, Result<NewThread, (bool, String)>> {
            self.made.lock().unwrap().push((message.to_string(), alone));
            let answer = self.answers.lock().unwrap().remove(0).map(|id| NewThread {
                id,
                opener: alone.then(|| "source link".into()),
                add_owner: None,
            });
            Box::pin(std::future::ready(answer))
        }
    }

    /// Lanes over `store` whose thread creations `threads` answers: a fresh one stands for the hub
    /// after a restart.
    fn making(
        store: &Store,
        dir: &Path,
        threads: &Arc<Making>,
    ) -> Arc<Lanes<crate::host::headless::Headless>> {
        let (_, config) = watch::channel(Arc::new(Config::default()));
        Lanes::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store: store.clone(),
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("thread creation emits no events")),
            make: Box::new(|_, _, _| panic!("thread creation starts no session")),
            bridge_link: Arc::new(|| panic!("thread creation starts no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("thread creation does not nudge the lead")),
            threads: Arc::clone(threads) as Arc<dyn Threads>,
        })
    }

    fn answers(list: Vec<Result<String, (bool, String)>>) -> Arc<Making> {
        with_opener(list, Some(Posted::Confirmed))
    }

    fn with_opener(
        list: Vec<Result<String, (bool, String)>>,
        opener: Option<Posted>,
    ) -> Arc<Making> {
        Arc::new(Making {
            answers: Mutex::new(list),
            made: Mutex::new(Vec::new()),
            opener,
            posting: Notify::new(),
        })
    }

    /// Discord gives a message one thread: a second work session from the same message gets a
    /// thread of its own beside it, journaled apart, and neither is made again after a restart.
    #[tokio::test]
    async fn a_second_session_from_one_message_gets_its_own_thread_once() {
        let (store, _writer, dir) = crate::store::tests::open_temp("second-thread");
        let threads = answers(vec![Ok("51".into()), Ok("52".into())]);
        let lanes = making(&store, &dir, &threads);
        assert_eq!(
            lanes.thread_for("first", "First", SOURCE).await,
            Ok("discord:51".to_string())
        );
        assert_eq!(
            lanes.thread_for("second", "Second", SOURCE).await,
            Ok("discord:52".to_string())
        );
        let message = "100000000000000040".to_string();
        assert_eq!(
            *threads.made.lock().unwrap(),
            vec![(message.clone(), false), (message, true)]
        );
        assert_eq!(
            lanes.journal(SOURCE).await.unwrap().map(|j| j.lane),
            Some("first".to_string()),
            "the message's own entry stays the first session's"
        );
        let restarted = making(&store, &dir, &threads);
        assert_eq!(
            restarted.thread_for("second", "Second", SOURCE).await,
            Ok("discord:52".to_string())
        );
        assert_eq!(
            restarted.thread_for("first", "First", SOURCE).await,
            Ok("discord:51".to_string())
        );
        assert_eq!(threads.made.lock().unwrap().len(), 2, "nothing made again");
    }

    /// A creation from the message still in doubt is never followed by another: the second work
    /// session is refused and nothing is made.
    #[tokio::test]
    async fn a_second_session_is_refused_while_its_messages_thread_is_pending() {
        let (store, _writer, dir) = crate::store::tests::open_temp("pending-thread");
        let threads = answers(vec![Err((true, "timed out".into()))]);
        let lanes = making(&store, &dir, &threads);
        let first = lanes.thread_for("first", "First", SOURCE).await;
        assert!(
            first.as_ref().is_err_and(|e| e.contains("left pending")),
            "{first:?}"
        );
        let second = lanes.thread_for("second", "Second", SOURCE).await;
        assert!(
            second.as_ref().is_err_and(|e| e.contains("pending")),
            "{second:?}"
        );
        assert_eq!(threads.made.lock().unwrap().len(), 1, "nothing made again");
    }

    #[tokio::test]
    async fn a_standalone_thread_id_survives_shutdown_during_its_opener() {
        let (store, _writer, dir) = crate::store::tests::open_temp("interrupted-opener");
        let threads = with_opener(vec![Ok("51".into()), Ok("52".into())], None);
        let lanes = making(&store, &dir, &threads);
        lanes.thread_for("first", "First", SOURCE).await.unwrap();
        let posting = threads.posting.notified();
        {
            let opening = lanes.thread_for("second", "Second", SOURCE);
            tokio::select! {
                result = opening => panic!("opener has no answer: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(5), posting) => {
                    result.expect("the opener starts");
                }
            }
        }
        drop(lanes);
        let restarted = making(&store, &dir, &threads);
        let receipt = restarted
            .journal(&format!("{SOURCE}#second"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.state, "created");
        assert_eq!(receipt.thread.as_deref(), Some("52"));
        let why = restarted
            .thread_for("second", "Second", SOURCE)
            .await
            .unwrap_err();
        assert!(
            why.contains("source link was not confirmed") && why.contains("discord:52"),
            "{why}"
        );
        assert_eq!(threads.made.lock().unwrap().len(), 2, "nothing made again");
    }

    #[tokio::test]
    async fn a_standalone_thread_with_a_refused_opener_reports_the_partial_outcome() {
        let (store, _writer, dir) = crate::store::tests::open_temp("refused-opener");
        let threads = with_opener(
            vec![Ok("51".into()), Ok("52".into())],
            Some(Posted::Rejected("missing permission".into())),
        );
        let lanes = making(&store, &dir, &threads);
        lanes.thread_for("first", "First", SOURCE).await.unwrap();
        let why = lanes
            .thread_for("second", "Second", SOURCE)
            .await
            .unwrap_err();
        assert!(
            why.contains("source link rejected: missing permission"),
            "{why}"
        );
        assert!(why.contains("thread=\"discord:52\""), "{why}");
        let receipt = lanes
            .journal(&format!("{SOURCE}#second"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.state, "created");
        assert_eq!(receipt.thread.as_deref(), Some("52"));
    }
}
