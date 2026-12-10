//! What the intake of every relay shares (DESIGN 5.1): health for `cataly <relay> status` (MSG
//! req. 15), the supervised start-serve-stop loop, and the handling round that drains the durable
//! arrival queue through the pipeline and posts answers, driven by the lead's events. A relay brings
//! its live source (Gateway, long poll, Socket Mode) and its start-up checks; one stalled relay never
//! delays another, since each runs in its own task with its own queue (MSG req. 2).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{Notify, RwLock, broadcast, oneshot, watch};

use super::Relay;
use super::pipeline::{Arrival, Pipeline, Step};
use crate::config::Config;
use crate::host::lead::{Events, Lead};
use crate::host::{Runtime, SessionEvent};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::store::Store;
use crate::store::relay::{Arrived, QueueRow, RelayDone, RelayWrite};
use crate::sys::latency::Latency;
use crate::sys::now_ms;

/// A failed start that may pass is tried again after this long.
pub(crate) const RETRY_START: Duration = Duration::from_secs(30);
/// The handling round runs at least this often while work is open.
const TICK: Duration = Duration::from_secs(3);
const IDLE_TICK: Duration = Duration::from_secs(30);

/// Intake health (DISC-IN req. 60, MSG req. 15).
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Health {
    /// `off`, `starting`, `connecting`, `connected`, `unhealthy`, `stopped`.
    pub(crate) state: String,
    pub(crate) reason: Option<String>,
    /// The relay's own account: the bot, or workspace and member.
    pub(crate) bot: Option<String>,
    pub(crate) owner: Option<String>,
    pub(crate) connected_ms: Option<i64>,
    /// The catch-up read owed for this connection finished.
    pub(crate) caught_up: bool,
    pub(crate) buttons: bool,
    /// Followed Discord threads; remembered Slack threads.
    pub(crate) followed_threads: usize,
    pub(crate) last_event_ms: Option<i64>,
    pub(crate) last_error: Option<String>,
}

/// Where an answer's time goes between its text being read and its first part posted (DESIGN 2.3).
#[derive(Debug, Clone, Default)]
pub(crate) struct AnswerLatency {
    /// One read of the waiting answers in the session file.
    pub(crate) read: Latency,
    /// One lookup of the room an answer goes to.
    pub(crate) room: Latency,
    /// One part's post: request sent to its confirming response.
    pub(crate) post: Latency,
    /// An answer stored to its first part's post stored.
    pub(crate) first_part: Latency,
}

impl AnswerLatency {
    pub(crate) fn stats(&self) -> crate::proto::AnswerStats {
        crate::proto::AnswerStats {
            read: self.read.summary().map(Into::into),
            room: self.room.summary().map(Into::into),
            post: self.post.summary().map(Into::into),
            first_part: self.first_part.summary().map(Into::into),
        }
    }
}

/// What the hub keeps of one relay's intake: health, the restart signal, the measurements and the
/// part tries its stop waits for.
#[derive(Default)]
pub(crate) struct Shared {
    health: Mutex<Health>,
    /// Restarts intake (after a reset or a release).
    pub(crate) kick: Notify,
    /// Frame or poll response read to OMP `agent_start` (DESIGN 2.3).
    pub(crate) wake_latency: Latency,
    /// Connection established to its catch-up read finished.
    pub(crate) catch_up_latency: Latency,
    /// Receive time minus the platform's message time (TELE-07).
    pub(crate) receive_lag: Latency,
    /// The answer path by stage.
    pub(crate) answer: AnswerLatency,
    /// Answers the lead gave with its tool, for the next handling round (DISC-OUT req. 21).
    answers: Mutex<VecDeque<LeadAnswer>>,
    /// Wakes the handling round for a new answer.
    pub(crate) answer_wake: Notify,
    answer_ids: AtomicU64,
    /// Held shared by each part's try from before it starts until its outcome is stored, and
    /// exclusively by the hub's stop ([`Shared::tries_ended`]).
    pub(crate) tries: Arc<RwLock<()>>,
}

/// An answer the lead gave with its tool's `answer` operation, waiting for the relay's round.
pub(crate) struct LeadAnswer {
    id: u64,
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) text: String,
    /// Another room to post in, such as a thread the lead opened.
    pub(crate) to: Option<String>,
    /// Checked files posted after the text (canonical paths).
    pub(crate) files: Vec<String>,
    pub(crate) restart_result: bool,
    /// The follow-up's own ID (a timer's occurrence): the same text under another ID is a new
    /// follow-up, not a repeat.
    pub(crate) occurrence: Option<String>,
    pub(crate) done: oneshot::Sender<Result<String, String>>,
}

/// How long the lead's `answer` call waits for the relay's round to take and post it; the lead's
/// tool definition gives the bridge longer (`hub::tool`).
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(120);

impl Shared {
    pub(crate) fn health(&self) -> Health {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set(&self, f: impl FnOnce(&mut Health)) {
        f(&mut self.lock());
    }

    /// Waits for this relay's part try under way to end with its outcome stored. The hub's stop is
    /// raised first, so no other try starts and the exit cuts none (DISC-OUT req. 27).
    pub(crate) async fn tries_ended(&self, relay: &str) {
        if self.tries.try_write().is_err() {
            log::info(
                "the stop waits for the answer part being posted",
                &[("relay", &relay)],
            );
            drop(self.tries.write().await);
        }
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<LeadAnswer>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the lead's answer to `message` in `room` to the relay's handling round and waits for
    /// its outcome. One the round has not taken within [`ANSWER_WAIT`] is taken back unposted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn answer(
        &self,
        room: &str,
        message: &str,
        text: &str,
        to: Option<&str>,
        files: Vec<String>,
        restart_result: bool,
        occurrence: Option<&str>,
    ) -> Result<String, String> {
        if self.health().state == "off" {
            return Err("this messenger's intake is off: nothing can be posted there".into());
        }
        let id = self.answer_ids.fetch_add(1, Ordering::Relaxed);
        let (done, outcome) = oneshot::channel();
        self.queue().push_back(LeadAnswer {
            id,
            room: room.into(),
            message: message.into(),
            text: text.into(),
            to: to.map(str::to_string),
            files,
            restart_result,
            occurrence: occurrence.map(str::to_string),
            done,
        });
        self.answer_wake.notify_one();
        match tokio::time::timeout(ANSWER_WAIT, outcome).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                Err("the messenger stopped while posting: check before answering again".into())
            }
            Err(_) => {
                let mut queue = self.queue();
                match queue.iter().position(|a| a.id == id) {
                    Some(at) => {
                        queue.remove(at);
                        Err(format!(
                            "the messenger did not take the answer within {} s (not connected?): nothing was posted",
                            ANSWER_WAIT.as_secs()
                        ))
                    }
                    None => Err(
                        "the answer is still being posted: calling again with the same text only reports it"
                            .into(),
                    ),
                }
            }
        }
    }

    /// The answers waiting for the handling round, oldest first.
    pub(crate) fn take_answers(&self) -> Vec<LeadAnswer> {
        self.queue().drain(..).collect()
    }
}

/// Why a start or a run ended.
pub(crate) enum Stop {
    /// Waits for a config change or the owner (bad token, binding, permission).
    Fatal(String),
    /// May pass by itself (network); tried again after 30 s.
    Retry(String),
    /// The config changed or the owner asked: start again now.
    Again,
    Shutdown,
}

/// The supervised intake task of one relay: runs while `off` finds nothing missing in the config;
/// fatal conditions wait for the owner instead of ending the task (DISC-IN req. 1-3, 20).
pub(crate) async fn supervise<F, Fut>(
    name: &'static str,
    shared: Arc<Shared>,
    mut config_rx: watch::Receiver<Arc<Config>>,
    mut shutdown: watch::Receiver<bool>,
    events: Events,
    off: impl Fn(&Config) -> Option<String>,
    mut attempt: F,
) -> Result<(), String>
where
    F: FnMut(Arc<Config>) -> Fut,
    Fut: Future<Output = Stop>,
{
    let mut reported: Option<String> = None;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let config = Arc::clone(&config_rx.borrow_and_update());
        let wait = if let Some(reason) = off(&config) {
            shared.set(|h| {
                *h = Health {
                    state: "off".into(),
                    reason: Some(reason),
                    ..Health::default()
                };
            });
            None
        } else {
            shared.set(|h| h.state = "starting".into());
            match attempt(config).await {
                Stop::Shutdown => return Ok(()),
                Stop::Again => continue,
                Stop::Fatal(reason) | Stop::Retry(reason)
                    if reported.as_deref() == Some(reason.as_str()) =>
                {
                    shared.set(|h| h.state = "stopped".into());
                    Some(RETRY_START)
                }
                Stop::Fatal(reason) => {
                    stopped(name, &shared, &events, &reason);
                    reported = Some(reason);
                    None
                }
                Stop::Retry(reason) => {
                    stopped(name, &shared, &events, &reason);
                    reported = Some(reason);
                    Some(RETRY_START)
                }
            }
        };
        tokio::select! {
            _ = config_rx.changed() => {}
            () = shared.kick.notified() => {}
            () = async {
                match wait {
                    Some(w) => tokio::time::sleep(w).await,
                    None => std::future::pending().await,
                }
            } => {}
            _ = shutdown.changed() => {}
        }
    }
}

fn stopped(name: &'static str, shared: &Shared, events: &Events, reason: &str) {
    log::warn(
        "relay intake stopped",
        &[("relay", &name), ("reason", &reason)],
    );
    shared.set(|h| {
        h.state = "stopped".into();
        h.reason = Some(reason.to_string());
        h.caught_up = false;
    });
    events(
        Emit::new(EventKind::RelayStopped, Severity::Warning, true, name)
            .with("relay", name)
            .with("reason", reason),
    );
}

/// Binds the relay's state to (account, owner), refusing state that belongs to another pair
/// (DISC-IN req. 3; TELE req. 17; SLACK-03).
pub(crate) async fn bind(
    store: &Store,
    relay: &str,
    account: &str,
    owner: &str,
) -> Result<(), Stop> {
    let bound = store
        .relay(RelayWrite::Bind {
            relay: relay.into(),
            account: account.into(),
            owner: owner.into(),
        })
        .await
        .map_err(|e| Stop::Retry(e.to_string()))?;
    if let RelayDone::Bound(Some((account, was))) = bound {
        return Err(Stop::Fatal(format!(
            "intake state belongs to account {account} and owner {was}; `cataly {relay} reset` starts afresh"
        )));
    }
    Ok(())
}

/// The handling round of a relay without questions (Telegram, Slack): queue, answers, lead events.
pub(crate) struct Round<R: Relay, T: Runtime> {
    pub(crate) pipeline: Arc<Pipeline<R, T>>,
    store: Store,
    lead: Arc<Lead<T>>,
    pub(crate) wake: Notify,
    turn_running: AtomicBool,
    /// A turn ended (no continuation) since the last turn start.
    turn_ended: AtomicBool,
    /// Rooms awaiting history; None fences every room until the source lists them.
    recovering: RwLock<Option<HashSet<String>>>,
}

impl<R: Relay, T: Runtime> Round<R, T> {
    pub(crate) fn new(pipeline: Arc<Pipeline<R, T>>, store: Store, lead: Arc<Lead<T>>) -> Self {
        Self {
            pipeline,
            store,
            lead,
            wake: Notify::new(),
            turn_running: AtomicBool::new(false),
            turn_ended: AtomicBool::new(false),
            recovering: RwLock::new(Some(HashSet::new())),
        }
    }

    /// Changes the rooms whose hand-offs wait for catch-up, without blocking durable arrivals.
    /// The write lock waits out any drain using an older queue snapshot.
    pub(crate) async fn recovering(&self, rooms: Option<HashSet<String>>) {
        *self.recovering.write().await = rooms;
        self.wake.notify_one();
    }

    /// Releases one room after its history is durably queued.
    pub(crate) async fn recovered(&self, room: &str) {
        if let Some(rooms) = self.recovering.write().await.as_mut() {
            rooms.remove(room);
        }
        self.wake.notify_one();
    }

    /// Queues an owner message durably (MSG req. 4): its position moves only after hand-off.
    /// `read_at` is when its frame or poll response was read, for the wake latency.
    pub(crate) async fn arrive(
        &self,
        room: &str,
        message: &str,
        seq: i64,
        parent: Option<&str>,
        raw: String,
        read_at: Instant,
    ) -> Result<Arrived, String> {
        let arrival = Arrival {
            room: room.into(),
            message: message.into(),
            seq,
            parent: parent.map(str::to_string),
            raw,
        };
        self.pipeline
            .core
            .arrive(arrival, Some(read_at), &self.wake)
            .await
    }

    /// Runs rounds until `source` ends, the config's `settings` change, or the owner or a shutdown
    /// stops them. `source` (the poller or socket) runs on a stop signal of its own that is raised,
    /// and the task joined, before this returns: a restart never leaves the old source running
    /// beside the next one with the settings it was started with.
    pub(crate) async fn serve<S: PartialEq, F>(
        self: &Arc<Self>,
        source: impl FnOnce(watch::Receiver<bool>) -> F,
        mut config: watch::Receiver<Arc<Config>>,
        settings: impl Fn(&Config) -> S,
        shared: &Shared,
        mut shutdown: watch::Receiver<bool>,
    ) -> Stop
    where
        F: Future<Output = Stop> + Send + 'static,
    {
        let (halt, halted) = watch::channel(false);
        let mut task = tokio::spawn(source(halted));
        let mut events = self.lead.follow();
        let current = settings(&config.borrow());
        let end = loop {
            self.round(shared).await;
            let tick = if self.busy().await { TICK } else { IDLE_TICK };
            // The stop first: a wake-up ready beside it starts no new round.
            tokio::select! {
                biased;
                _ = shutdown.changed() => break Stop::Shutdown,
                () = self.wake.notified() => {}
                () = shared.answer_wake.notified() => {}
                event = events.recv() => match event {
                    Ok(event) => self.on_event(&event),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => events = self.lead.follow(),
                },
                () = tokio::time::sleep(tick) => {}
                end = &mut task => return end.unwrap_or(Stop::Shutdown),
                _ = config.changed() => {
                    if settings(&config.borrow_and_update()) != current {
                        break Stop::Again;
                    }
                }
                () = shared.kick.notified() => break Stop::Again,
            }
        };
        let _ = halt.send(true);
        match task.await {
            Ok(failed @ (Stop::Fatal(_) | Stop::Retry(_))) if matches!(end, Stop::Again) => failed,
            _ => end,
        }
    }

    async fn busy(&self) -> bool {
        self.turn_running.load(Ordering::Acquire)
            || self
                .store
                .read(|r| {
                    Ok(r.queue_waiting(R::NAME)?
                        || !r.answers_open(R::NAME)?.is_empty()
                        || !r.controls_posting(R::NAME)?.is_empty()
                        || !r.restart_results_pending(R::NAME)?.is_empty())
                })
                .await
                .unwrap_or(true)
    }

    fn on_event(&self, event: &SessionEvent) {
        self.pipeline.core.on_event(event);
        match event {
            SessionEvent::TurnStarted => {
                self.turn_running.store(true, Ordering::Release);
                self.turn_ended.store(false, Ordering::Release);
            }
            event if event.ends_turn() => {
                self.turn_running.store(false, Ordering::Release);
                self.turn_ended.store(true, Ordering::Release);
                self.wake.notify_one();
            }
            SessionEvent::Stopped { .. } => self.wake.notify_one(),
            _ => {}
        }
    }

    async fn round(self: &Arc<Self>, shared: &Shared) {
        self.pipeline.lead_answers(shared).await;
        let me = Arc::clone(self);
        // Keep the fence through the queue snapshot and its drain: releasing a room must
        // trigger a fresh snapshot, which includes the older messages just found by catch-up.
        let recovering = self.recovering.read().await;
        let drained = self
            .pipeline
            .core
            .drain(|row| {
                let me = Arc::clone(&me);
                let blocked = recovering
                    .as_ref()
                    .is_none_or(|rooms| rooms.contains(&row.room));
                async move {
                    if blocked {
                        Ok(Step::Deferred)
                    } else {
                        me.handle(&row).await
                    }
                }
            })
            .await;
        drop(recovering);
        if let Err(e) = drained {
            log::warn(
                "relay queue not drained",
                &[("relay", &R::NAME), ("error", &e)],
            );
        }
        let turn_over =
            !self.turn_running.load(Ordering::Acquire) && self.turn_ended.load(Ordering::Acquire);
        if let Err(e) = self.pipeline.answers(turn_over).await {
            log::warn(
                "relay answers not posted",
                &[("relay", &R::NAME), ("error", &e)],
            );
        }
    }

    async fn handle(&self, row: &QueueRow) -> Result<Step, String> {
        // A live arrival still committing: the next round hands it off with its read time.
        let Ok(read_at) = self.pipeline.core.read_at(&row.room, &row.message) else {
            return Ok(Step::Deferred);
        };
        let inbound = match self.pipeline.relay.normalise(row) {
            Ok(i) => i,
            Err(fault) => {
                log::warn(
                    "owner message unreadable; skipped",
                    &[
                        ("relay", &R::NAME),
                        ("message", &row.message),
                        ("fault", &fault),
                    ],
                );
                self.pipeline
                    .core
                    .finish(&row.room, &row.message, None)
                    .await?;
                return Ok(Step::Done);
            }
        };
        if let Some(step) = self.pipeline.core.resume(row, &inbound, read_at).await? {
            return Ok(step);
        }
        if let Some(step) = self.pipeline.superkit(row, &inbound).await? {
            return Ok(step);
        }
        self.pipeline
            .core
            .hand_off(row, &inbound, read_at, None)
            .await
    }
}

/// Marks an event seen now in a relay's health.
pub(crate) fn touched(shared: &Shared) {
    shared.set(|h| h.last_event_ms = Some(now_ms()));
}

/// What a relay's intake needs from the hub (Telegram, Slack).
pub(crate) struct Env<T: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) store: Store,
    pub(crate) lead: Arc<Lead<T>>,
    pub(crate) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(crate) events: Events,
    pub(crate) spill_dir: std::path::PathBuf,
    /// Token files default to `secrets/` beside it.
    pub(crate) config_file: std::path::PathBuf,
}

impl<T: Runtime> Env<T> {
    pub(crate) fn parts(&self, stop: &watch::Receiver<bool>) -> super::pipeline::Parts<T> {
        super::pipeline::Parts {
            store: self.store.clone(),
            lead: Arc::clone(&self.lead),
            lanes: Arc::clone(&self.lanes),
            spill_dir: self.spill_dir.clone(),
            events: Arc::clone(&self.events),
            config: self.config.clone(),
            stop: stop.clone(),
        }
    }
}

/// A relay's token file: the configured path, else `<config dir>/secrets/<name>`.
pub(crate) fn secret_path(
    configured: Option<&std::path::PathBuf>,
    config_file: &std::path::Path,
    name: &str,
) -> std::path::PathBuf {
    configured.cloned().unwrap_or_else(|| {
        config_file
            .parent()
            .unwrap_or(std::path::Path::new("/"))
            .join("secrets")
            .join(name)
    })
}

/// Reads an owner-only token file (SLACK req. 35): missing, empty, foreign-owned, too open or not a
/// regular file is refused, and the error names only the path. The secret read is masked from then
/// on wherever the hub shows text.
pub(crate) fn read_secret(path: &std::path::Path) -> Result<String, String> {
    match crate::sys::fs::read_private(path, 64 * 1024) {
        Ok(Some(bytes)) => {
            let text =
                String::from_utf8(bytes).map_err(|_| format!("{} is not text", path.display()))?;
            let text = text.trim().to_string();
            if text.is_empty() {
                Err(format!("{} is empty", path.display()))
            } else {
                crate::sys::secrets::learn(&text);
                Ok(text)
            }
        }
        Ok(None) => Err(format!("no token file at {}", path.display())),
        Err(e) => Err(format!("token file {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use crate::sys::fs::{create_atomic, tests::scratch};
    use crate::sys::secrets::mask_known;

    /// A token file's secret is masked once read, a short one is not; what is read or refused
    /// stays as it was.
    #[test]
    fn a_token_read_is_masked_from_then_on() {
        let dir = scratch("intake-secret");
        let token = dir.join("token");
        create_atomic(&token, b"  Tk7-river-sage-91\n").unwrap();
        assert_eq!(super::read_secret(&token).unwrap(), "Tk7-river-sage-91");
        assert_eq!(mask_known("a Tk7-river-sage-91 b"), "a [masked] b");
        let short = dir.join("short");
        create_atomic(&short, b"Tk7-sh\n").unwrap();
        assert_eq!(super::read_secret(&short).unwrap(), "Tk7-sh");
        assert_eq!(mask_known("a Tk7-sh b"), "a Tk7-sh b");
        let empty = dir.join("empty");
        create_atomic(&empty, b"\n").unwrap();
        let refused = super::read_secret(&empty).unwrap_err();
        assert_eq!(refused, format!("{} is empty", empty.display()));
    }
}
