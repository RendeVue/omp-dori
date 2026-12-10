//! Work-session lifecycle: stop while preserving the conversation, crash-safe completion,
//! reopening the exact session file, and detecting a process exit.

use std::sync::Arc;
use std::time::Duration;

use super::Lanes;
use super::proof::{Standing, owner_items};
use super::record::{Intent, Record, State, Watch};
use crate::host::dialogs::GoalStatus;
use crate::host::inbox::LEAD;
use crate::host::{Control, Runtime, SessionEvent, Status};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::store::host::InboxRow;
use crate::store::lanes::Revision;
use crate::sys::now_ms;

/// How often a lane's unconfirmed batch is checked against its session file.
const CONFIRM_BEAT: Duration = Duration::from_secs(5);
/// The alert when a held lane starts a turn by itself.
const HELD_ACTIVE: &str = "a held work session started a turn; it stays held until you continue it";

/// Goal states that count as stopped for a hold (LANE req. 44).
const STOPPED: [GoalStatus; 4] = [
    GoalStatus::Paused,
    GoalStatus::None,
    GoalStatus::Complete,
    GoalStatus::Dropped,
];
/// Goal states a continue accepts (LANE req. 45).
const GOING: [GoalStatus; 4] = [
    GoalStatus::Active,
    GoalStatus::None,
    GoalStatus::Complete,
    GoalStatus::Dropped,
];
/// How long a goal change is retried while OMP refuses it but the goal still reads back in the
/// state the change acts on: a session resumed a moment ago restores its goal after it connects.
const GOAL_SETTLE: Duration = Duration::from_secs(10);
const GOAL_SETTLE_STEP: Duration = Duration::from_millis(200);

/// Whether the session is idle after a turn-end event. Every such event makes the snapshot stale
/// and queues a readback, and only that readback can show the session idle; it emits no event of
/// its own, so the answer waits for the next fresh snapshot (bounded by the rpc response time).
/// A snapshot read at once could still be the stale one, and the end of the active stretch would
/// then be missed for good.
async fn idle_after_readback<S: Control>(session: &S) -> bool {
    let mut states = session.states();
    let fresh = tokio::time::timeout(
        crate::omp::rpc::RESPONSE_TIMEOUT,
        states.wait_for(|s| s.fresh || s.stop.is_some()),
    )
    .await;
    matches!(fresh, Ok(Ok(s)) if s.status == Status::Idle)
}

/// A turn that ended with words and no report decided yet: its reports are those recorded after
/// `after` and no later than `until`, both on the hub's clock.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Turn {
    pub(super) after: i64,
    pub(super) until: i64,
    pub(super) words: String,
}

/// A lane's turns as its watch follows them. A turn runs from the previous turn end the session
/// read (or the watch's start) to its own end, so a report counts for the turn it was made in
/// whatever the order in which the watch reads the events around it.
struct Spoken {
    /// Where the running turn begins.
    since: i64,
    /// The last turn end the session read, for an end told only by `Quiet`.
    ended: i64,
    /// Whether the watch saw the running turn start; a turn it did not see is not followed.
    following: bool,
    /// The followed turn's last words so far.
    words: Option<String>,
}

impl Spoken {
    fn new(since: i64) -> Self {
        Self {
            since,
            ended: since,
            following: false,
            words: None,
        }
    }

    /// Follows a session event; at the end of a turn that said something, once, that turn.
    fn follow(&mut self, event: &SessionEvent) -> Option<Turn> {
        let until = match event {
            SessionEvent::TurnStarted => {
                self.following = true;
                return None;
            }
            // A message with no text (only tool calls) leaves the last words as they were.
            SessionEvent::Message { role, text, .. }
                if self.following && role == "assistant" && !text.trim().is_empty() =>
            {
                self.words = Some(text.clone());
                return None;
            }
            SessionEvent::TurnEnded { at_ms, .. } => {
                self.ended = *at_ms;
                *at_ms
            }
            // Quiet without a turn end read in this turn ends it now.
            SessionEvent::Quiet if self.ended > self.since => self.ended,
            SessionEvent::Quiet => now_ms(),
            _ => return None,
        };
        if !event.ends_turn() {
            return None;
        }
        let after = self.since;
        self.since = until.max(after);
        self.following = false;
        Some(Turn {
            after,
            until,
            words: self.words.take()?,
        })
    }
}

/// Runs a goal operation; when OMP refuses it (no goal, already in that state), the readback
/// decides. `Ok` only when the goal reads back in one of `ok`. A refusal that the readback
/// contradicts (a pause refused while the goal reads active, a resume refused while it reads
/// paused) is retried for [`GOAL_SETTLE`]: OMP restores a resumed session's goal after the
/// session connects, and refuses the change until then.
pub(super) async fn goal_to<S: Control>(
    session: &S,
    op: &str,
    ok: &[GoalStatus],
) -> Result<GoalStatus, String> {
    let from = match op {
        "pause" => Some(GoalStatus::Active),
        "resume" => Some(GoalStatus::Paused),
        _ => None,
    };
    let until = tokio::time::Instant::now() + GOAL_SETTLE;
    loop {
        let (goal, refused) = match session.goal(op, None).await {
            Ok(g) => (g, None),
            Err(why) => (session.goal("get", None).await?, Some(why)),
        };
        if ok.contains(&goal.status) {
            return Ok(goal.status);
        }
        let status = format!("{:?}", goal.status).to_lowercase();
        match refused {
            Some(_) if Some(goal.status) == from && tokio::time::Instant::now() < until => {
                tokio::time::sleep(GOAL_SETTLE_STEP).await;
            }
            Some(why) => {
                return Err(format!(
                    "the goal reads back {status} ({op} refused: {why})"
                ));
            }
            None => return Err(format!("the goal reads back {status}")),
        }
    }
}

/// Whether a message is one a waiting lane waits for: the owner's, or the lead's own (`lane.send`,
/// an objection). Hub notices and reminders carry an identity and resume nothing (OPC-34).
pub(super) fn is_answer(sender: &str, urgent: bool, owner: bool, identity: Option<&str>) -> bool {
    owner
        || (urgent
            && (sender == LEAD || crate::host::inbox::sender_workflow(sender).is_some())
            && identity.is_none())
}

/// A pending inbox row that [`is_answer`].
pub(super) fn answers(row: &InboxRow) -> bool {
    row.state == "pending" && is_answer(&row.sender, row.urgent, row.owner, row.identity.as_deref())
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn resume_locked(
        &self,
        mut rec: Record,
        rev: Revision,
    ) -> Result<String, String> {
        if rec.state != State::Held {
            return Err(format!(
                "only a held work session continues; this one is {}",
                rec.state.name()
            ));
        }
        if rec.intent.is_some() {
            return Err("a close is in progress".into());
        }
        let session = self
            .session(&rec.key)
            .ok_or("the work session has no live session; reopen it")?;
        let goal = goal_to(&*session, "resume", &GOING).await?;
        rec.state = rec.prev.take().unwrap_or(State::Running);
        rec.held_by = None;
        rec.hold_reason = None;
        rec.start_note = None;
        rec.watch = Watch::default();
        self.save(
            &rec,
            Some(rev),
            Some(format!("continued; goal {goal:?}").to_lowercase()),
        )
        .await?;
        self.flush_inbox(&rec.key, &session, true).await;
        self.status_word(&rec).await;
        self.nudge.notify_one();
        Ok("continued".into())
    }

    /// A headless lane's unheld pause is its own; owner pauses through the hub are recorded
    /// holds. Tern has no pause provenance, so its terminal pauses require explicit resume.
    /// Only an owner/lead answer resumes an eligible goal, never a notice or reminder.
    /// `locked` means the caller holds the lane's turn.
    pub(super) async fn resume_for_answer(
        &self,
        key: &str,
        session: &R::Session,
        incoming: bool,
        locked: bool,
    ) {
        let paused = || {
            session
                .snapshot()
                .goal
                .as_ref()
                .is_some_and(|g| g.status == GoalStatus::Paused)
        };
        if !paused()
            || (!incoming
                && !self
                    .mailbox(key)
                    .list()
                    .await
                    .is_ok_and(|rows| rows.iter().any(|(_, row)| answers(row))))
        {
            return;
        }
        // The turn keeps a hold from landing between the state read and the resume.
        let _turn = if locked {
            None
        } else {
            match self.turn(key).await {
                Ok(turn) => Some(turn),
                Err(_) => return,
            }
        };
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        if !matches!(rec.state, State::Running | State::Rejected | State::Claimed)
            || rec.intent.is_some()
            || rec.pending_reopen.is_some()
            || rec.runtime != crate::config::session::RuntimeKind::Headless
            || !paused()
        {
            return;
        }
        match goal_to(session, "resume", &GOING).await {
            Ok(_) => {
                self.alert(
                    key,
                    "goal resumed",
                    "the work session had paused its own goal to wait; a message from the owner or \
                     Cataly resumed it and is delivered",
                    false,
                )
                .await;
            }
            Err(e) => {
                crate::log::warn(
                    "the lane's own paused goal was not resumed",
                    &[("lane", &key), ("error", &e)],
                );
            }
        }
    }

    /// Stops one run while retaining its conversation and worktrees for an explicit reopen.
    /// A card identifies its run so an old button cannot stop a later run with the same key.
    pub(crate) async fn stop(
        &self,
        key: &str,
        run: Option<&str>,
        reason: &str,
    ) -> Result<String, String> {
        let (before, _) = self.load(key).await?;
        if run.is_some_and(|run| run != before.run_id) {
            return Err("this button belongs to an earlier run".into());
        }
        self.starts.cancel(key, Some(&before.run_id));
        self.starts.wait(Some(key)).await;
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if rec.run_id != before.run_id {
            return Err("the requested run has already been reopened".into());
        }
        if rec.state == State::Closed {
            return Ok("already stopped".into());
        }
        if let Some(intent) = &rec.intent {
            if intent.outcome != "parked" {
                return Err("completion is already in progress".into());
            }
            return self.finish_close(rec, rev).await;
        }
        rec.intent = Some(Intent {
            outcome: "parked".into(),
            note: reason.into(),
            condition: Some("explicit reopen".into()),
            checks: Vec::new(),
            step: "intent".into(),
            receipt: vec![format!("reason: {reason}"), "worktrees kept".into()],
            quiescence: crate::host::startup::Cleanup::Unknown,
            lesson: None,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Held;
        rec.pending_reopen = None;
        let rev = self
            .save(&rec, Some(rev), Some(format!("stop requested: {reason}")))
            .await?;
        self.finish_close(rec, rev).await
    }

    /// Messages accepted for the lane and not yet in its session (LANE req. 49, 56): everything
    /// written and unconfirmed, and every pending wake. Quiet notes do not require another turn.
    pub(super) async fn undelivered(&self, key: &str) -> usize {
        self.mailbox(key).list().await.map_or(usize::MAX, |rows| {
            rows.iter()
                .filter(|(l, _)| l.state == "sent" || (l.state == "pending" && l.wakes))
                .count()
        })
    }

    /// A close by the lead runs the same proof unless the owner explicitly waived it.
    pub(super) async fn close(
        &self,
        key: &str,
        note: &str,
        owner: Option<crate::hub::owner::Word>,
    ) -> Result<String, String> {
        self.starts.cancel(key, None);
        self.starts.wait(Some(key)).await;
        let _turn = self.turn(key).await?;
        let (rec, rev) = self.load(key).await?;
        if rec.intent.is_some() {
            return self.finish_close(rec, rev).await;
        }
        if !matches!(
            rec.state,
            State::Running | State::Rejected | State::Claimed | State::Held
        ) {
            return Err(format!(
                "a {} work session cannot be closed",
                rec.state.name()
            ));
        }
        if let Some(word) = owner {
            crate::hub::owner::once(&self.env.store, &word, &format!("lane.close:{key}")).await?;
            let note = format!("{note}; owner {}: {}", word.tag(), word.text);
            return self
                .commit_close(
                    rec,
                    rev,
                    &note,
                    vec![
                        "closed on the owner's word; unsent work and completion checks waived"
                            .into(),
                    ],
                )
                .await;
        }
        // A submission's proof stands once recorded: its checks are not run again, since one that
        // passed may not pass after the work went on (a merged pull request, a deploy).
        let results = match rec.standing() {
            Standing::Owner(results) => {
                return Err(format!(
                    "not closed: the checks passed and the owner's confirmation is pending ({}); \
                     he confirms on the proof card in the work session's thread, or close on his \
                     message",
                    owner_items(results)
                ));
            }
            Standing::Proving => {
                return Err(
                    "not closed: the submission's proof has not settled; the work session \
                     closes by itself when it passes"
                        .into(),
                );
            }
            Standing::Ready(results) => {
                let mut results = results.to_vec();
                results.extend(self.unsent_items(&rec).await);
                results
            }
            Standing::Open => self.proof_results(&rec).await,
        };
        if results.iter().any(|item| !item.pass && !item.owner) {
            return Err(format!(
                "not closed: {}",
                super::proof::lines(&results).join("; ")
            ));
        }
        if results.iter().any(|item| !item.pass) {
            return Err(format!(
                "not closed: the owner confirms this work ({}); submit it for his confirmation, \
                 or close on his message",
                owner_items(&results)
            ));
        }
        if !self.ready_to_close(&rec).await {
            return Err(
                "not closed: messages are undelivered or the work session is busy; try again"
                    .into(),
            );
        }
        self.commit_close(rec, rev, note, super::proof::lines(&results))
            .await
    }

    /// Records the close intent before stopping the session or touching its worktrees.
    pub(super) async fn commit_close(
        &self,
        mut rec: Record,
        rev: Revision,
        note: &str,
        lines: Vec<String>,
    ) -> Result<String, String> {
        if let Some(s) = self.session(&rec.key)
            && s.snapshot().session_id != rec.session_id
        {
            return Err("the live session does not match the record".into());
        }
        rec.intent = Some(Intent {
            outcome: "completed".into(),
            note: note.to_string(),
            condition: None,
            checks: lines.clone(),
            step: "intent".into(),
            receipt: lines,
            lesson: None,
            quiescence: crate::host::startup::Cleanup::Unknown,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Closing;
        let rev = self
            .save(&rec, Some(rev), Some(format!("close intent: {note}")))
            .await?;
        self.finish_close(rec, rev).await
    }

    /// Stops the writer before the close journal can advance to file preservation.
    async fn end_writer(&self, rec: &mut Record, intent: &mut Intent) -> Result<(), String> {
        let live = self.session(&rec.key);
        intent.quiescence = rec.startup_cleanup.unwrap_or_default();
        if let Some(s) = &live {
            if intent.outcome == "parked" {
                // Interrupt may report an already-idle turn. Writer cleanup below,
                // not the abort acknowledgement, establishes that this run stopped.
                intent.receipt.push(match s.interrupt(None).await {
                    Ok(detail) => detail,
                    Err(error) => format!("interrupt not confirmed: {error}"),
                });
            }
            if let Some(snap) = s.snapshot().goal.as_ref()
                && snap.status == GoalStatus::Active
            {
                let _ = goal_to(&**s, "pause", &STOPPED).await;
            }
            let stopped = super::supervisor::stop(&**s).await;
            intent.quiescence = stopped.cleanup;
            rec.startup_cleanup = Some(stopped.cleanup);
            intent
                .receipt
                .push(format!("writer cleanup: {}", stopped.detail));
            if s.alive() {
                return Err(
                    "the work session's process is still running; the close is held".into(),
                );
            }
        }
        self.drop_session(&rec.key);
        if rec.empty_workspace.is_some() && !intent.quiescence.confirmed() {
            match self.previous_exit(rec).await {
                Ok(Some(cleanup)) if cleanup.confirmed() => {
                    intent.quiescence = cleanup;
                    rec.startup_cleanup = Some(cleanup);
                }
                evidence => {
                    let why = evidence.err().unwrap_or_else(|| "no exit proof".into());
                    return Err(format!(
                        "the writer's exit is unconfirmed; close held and workspace retained: {why}"
                    ));
                }
            }
        }
        intent
            .receipt
            .push(format!("session was live: {}", live.is_some()));
        Ok(())
    }

    /// The close steps after the intent, each recorded; a crash resumes from the step reached
    /// (LANE req. 51, 58-62).
    pub(super) async fn finish_close(
        &self,
        mut rec: Record,
        mut rev: Revision,
    ) -> Result<String, String> {
        let Some(mut intent) = rec.intent.clone() else {
            return Err("no recorded intent".into());
        };
        if intent.step == "intent" {
            #[cfg(debug_assertions)]
            crate::sys::fault::point("lane_after_close_intent");
            if let Err(why) = self.end_writer(&mut rec, &mut intent).await {
                if rec.empty_workspace.is_some() {
                    rec.intent = Some(intent);
                    self.save(&rec, Some(rev), Some(why.clone())).await?;
                }
                return Err(why);
            }
            intent.step = "gone".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        }
        if intent.step == "gone" {
            let spend = self.read_spend(&rec);
            intent.receipt.push(match &spend {
                Ok((t, c)) => format!("spend: {t} tokens, {c:.4} USD (estimate)"),
                Err(e) => format!("spend unknown: {e}"),
            });
            rec.spend = spend.ok();
            intent.step = "hook".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        }
        if intent.step == "hook" {
            if rec.empty_workspace.is_some() {
                intent
                    .receipt
                    .push(format!("empty workspace {} kept", rec.cwd));
            } else if intent.outcome == "completed" {
                intent.receipt.extend(self.remove_worktrees(&mut rec).await);
            }
            if let Some(doubt) = self.delivery_doubt(&rec).await {
                intent.receipt.push(doubt);
            }
            intent.step = "cleaned".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        }
        // Completed work retires its quiet notes; stopped work keeps accepted input for reopen.
        if intent.outcome != "parked" {
            match self.mailbox(&rec.key).retire().await {
                Ok(0) => {}
                Ok(n) => intent.receipt.push(format!("{n} unsent note(s) retired")),
                Err(e) => return Err(format!("unsent notes not retired: {e}")),
            }
        }
        rec.state = State::Closed;
        rec.outcome = Some(intent.outcome.clone());
        rec.closed_ms = Some(now_ms());
        rec.receipt = intent.receipt.clone();
        rec.intent = None;
        rec.prev = None;
        // The thread shows the end while the close is still recorded: a hub that stops in between
        // finishes the close again at its start, and sets the same tag again.
        self.status_word(&rec).await;
        self.save(
            &rec,
            Some(rev),
            Some(format!("closed {}: {}", intent.outcome, intent.note)),
        )
        .await?;
        self.spend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&rec.key);
        self.emit(
            Emit::new(EventKind::WorkEnded, Severity::Info, true, &rec.key)
                .with("lane", &rec.key)
                .with(
                    "reason",
                    if intent.outcome == "completed" {
                        "finished"
                    } else {
                        "stopped"
                    },
                ),
        );
        Ok(super::preservation::close_answer(
            &intent.outcome,
            &rec.receipt,
        ))
    }

    /// How many lanes other than `rec` are open on `thread` (closed lanes of any outcome do not
    /// count). Callers hold `closing` while they act on the answer (LANE req. 42).
    pub(super) async fn others_open(&self, rec: &Record, thread: &str) -> Result<usize, String> {
        self.env
            .store
            .read(|r| r.lanes(true))
            .await
            .map(|rows| {
                rows.iter()
                    .filter(|r| r.thread.as_deref() == Some(thread) && r.key != rec.key)
                    .count()
            })
            .map_err(|e| e.to_string())
    }

    /// Whether OMP shows the session's lease free, on the lane's machine; `None` when unknown.
    pub(super) async fn lease_free(&self, worker: Option<&str>, id: &str) -> Option<bool> {
        if let Some(worker) = worker {
            return Self::lease_free_on(worker, id).await;
        }
        let path = self.env.omp.path()?;
        match crate::omp::usage::lease(&path, &[id]).await {
            Ok(l) if l.held.iter().any(|h| h == id) => Some(false),
            Ok(l) if l.unknown.iter().any(|u| u == id) => None,
            Ok(_) => Some(true),
            Err(_) => None,
        }
    }

    /// Follows one lane session: lost on an exit not asked for (LANE req. 67), the held-lane turn
    /// notice once per active stretch (LANE req. 47), inbox flushes at turn end, shortly after a user
    /// message and on a beat while a written batch is unconfirmed, oversight wakes, and the lane's
    /// last words of a turn that made no report go to its thread ([`Lanes::turn_words`]).
    pub(super) async fn watch(self: Arc<Self>, key: String, session: Arc<R::Session>) {
        let mut events = session.subscribe();
        // A batch behind a busy turn waits past its turn end (PATCH-01 rule 10) with no event to
        // come; the beat finds its entry, or its doubt, in time. It runs only while a batch is
        // unconfirmed: a beat that finds none stops, and the session's next event arms it again
        // (the first beat also covers a batch written before this watch began).
        let mut beat = std::pin::pin!(tokio::time::sleep(CONFIRM_BEAT));
        let mut armed = true;
        let mut rechecks = crate::host::inbox::Rechecks::default();
        let mut spoken = Spoken::new(now_ms());
        loop {
            let got = tokio::select! {
                got = events.recv() => got,
                () = &mut beat, if armed => {
                    armed = self.mailbox(&key).unconfirmed().await;
                    if armed {
                        self.flush_inbox(&key, &session, false).await;
                        beat.as_mut().reset(tokio::time::Instant::now() + CONFIRM_BEAT);
                    }
                    continue;
                }
                // The batch a user-message event announced, checked again shortly after it.
                () = rechecks.due() => {
                    if self.mailbox(&key).unconfirmed().await {
                        self.flush_inbox(&key, &session, false).await;
                    }
                    continue;
                }
            };
            if !armed {
                armed = true;
                beat.as_mut()
                    .reset(tokio::time::Instant::now() + CONFIRM_BEAT);
            }
            let event = match got {
                Ok((_, e)) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            rechecks.follow(&event);
            if let Some(turn) = spoken.follow(&event) {
                let (lanes, key) = (Arc::clone(&self), key.clone());
                tokio::spawn(async move { lanes.turn_words(&key, turn).await });
            }
            match event {
                SessionEvent::TurnStarted => {
                    let mut tell = false;
                    self.keep_if(&key, |r| {
                        if r.state == State::Held && !r.watch.active_noticed && r.intent.is_none() {
                            r.watch.active_noticed = true;
                            tell = true;
                        }
                        tell
                    })
                    .await;
                    if tell {
                        self.alert(&key, "held lane active", HELD_ACTIVE, true)
                            .await;
                    }
                }
                SessionEvent::TurnEnded { .. }
                | SessionEvent::Quiet
                | SessionEvent::Settled { .. } => {
                    let idle = idle_after_readback(&*session).await;
                    if idle {
                        self.keep_if(&key, |r| {
                            std::mem::replace(&mut r.watch.active_noticed, false)
                        })
                        .await;
                    }
                    self.flush_inbox(&key, &session, false).await;
                    self.nudge.notify_one();
                }
                SessionEvent::DialogOpened { .. } | SessionEvent::DialogClosed { .. } => {
                    self.dialogs_changed();
                }
                // The session tells it once until a model answer comes after it or the session
                // starts again.
                SessionEvent::CostCapped { message } => {
                    self.alert(&key, "cost cap reached", &message, true).await;
                }
                SessionEvent::CostWarning { message } => self.cost_warning(&key, &message).await,
                SessionEvent::LinkLost => {
                    let why = "the terminal session's bridge was silent for 45 s";
                    self.keep(&key, |r| r.lost = Some(why.into())).await;
                    self.alert(&key, "connection lost", why, true).await;
                }
                SessionEvent::LinkRestored => {
                    self.keep(&key, |r| r.lost = None).await;
                    self.alert(
                        &key,
                        "lane restored",
                        "the terminal session's bridge reconnected with the same session",
                        false,
                    )
                    .await;
                    self.flush_inbox(&key, &session, false).await;
                }
                SessionEvent::Stopped { record } => {
                    self.lost(&key, &session, &record).await;
                    return;
                }
                _ => {}
            }
        }
    }

    async fn lost(&self, key: &str, session: &Arc<R::Session>, stopped: &crate::host::StopRecord) {
        let Ok(_turn) = self.turn(key).await else {
            return;
        };
        let Ok((mut rec, rev)) = self.load(key).await else {
            return;
        };
        // An exit the hub asked for (close, park) or of an earlier run is no death.
        let current = self
            .live_map()
            .get(key)
            .is_some_and(|s| Arc::ptr_eq(s, session));
        if rec.intent.is_some() || !rec.open() || !current {
            return;
        }
        self.drop_session(key);
        let why = format!(
            "{}{}",
            stopped.how,
            stopped
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" ({d})"))
        );
        rec.lost = Some(why.clone());
        rec.startup_cleanup = Some(stopped.cleanup);
        let _ = self
            .save(&rec, Some(rev), Some(format!("lost: {why}")))
            .await;
        self.emit(
            Emit::new(EventKind::WorkEnded, Severity::Warning, true, key)
                .with("lane", key)
                .with("reason", "process gone"),
        );
        // A worker lane comes back by itself once its worker answers (docs/design/workers.md 2.4).
        if let Some(worker) = rec.worker.clone() {
            self.worker_note(&rec, &worker, false).await;
            self.nudge.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(role: &str, text: &str) -> SessionEvent {
        SessionEvent::Message {
            role: role.into(),
            text: text.into(),
            truncated: false,
        }
    }

    fn ended(at_ms: i64) -> SessionEvent {
        SessionEvent::TurnEnded {
            will_continue: false,
            awaiting: false,
            at_ms,
        }
    }

    /// A turn's last assistant words come out once, at its end; a turn that goes on, a user's
    /// message, a tool-call-only message, a silent turn and words outside a turn give nothing.
    #[test]
    fn a_turn_gives_its_last_words_once_at_its_end() {
        let mut spoken = Spoken::new(10);
        assert_eq!(spoken.follow(&said("assistant", "before any turn")), None);
        assert_eq!(spoken.follow(&ended(20)), None);
        assert_eq!(spoken.follow(&SessionEvent::TurnStarted), None);
        assert_eq!(spoken.follow(&said("assistant", "first")), None);
        assert_eq!(spoken.follow(&said("assistant", "last")), None);
        assert_eq!(spoken.follow(&said("user", "a steer")), None);
        assert_eq!(
            spoken.follow(&said("assistant", "  ")),
            None,
            "tool calls only"
        );
        let going_on = SessionEvent::TurnEnded {
            will_continue: true,
            awaiting: false,
            at_ms: 30,
        };
        assert_eq!(spoken.follow(&going_on), None);
        let turn = spoken.follow(&SessionEvent::Quiet).unwrap();
        assert_eq!((turn.after, turn.until), (20, 30));
        assert_eq!(turn.words, "last");
        assert_eq!(spoken.follow(&ended(40)), None, "once");
        spoken.follow(&SessionEvent::TurnStarted);
        assert_eq!(spoken.follow(&ended(50)), None, "a silent turn");
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "waiting on a job"));
        let awaiting = SessionEvent::TurnEnded {
            will_continue: true,
            awaiting: true,
            at_ms: 60,
        };
        let turn = spoken.follow(&awaiting).unwrap();
        assert_eq!((turn.after, turn.until), (50, 60));
        assert_eq!(turn.words, "waiting on a job");
    }

    /// A turn's window runs from the previous end the session read to its own, so a report made
    /// before the watch read the turn's start still belongs to it, and one made in the next turn,
    /// read before this turn's post is decided, does not.
    #[test]
    fn a_turn_window_does_not_depend_on_when_the_watch_reads_it() {
        let mut spoken = Spoken::new(100);
        spoken.follow(&ended(200));
        // The session started and reported before the watch read the start: the window still
        // begins at the previous end, not when the watch read the start.
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "done"));
        let turn = spoken.follow(&ended(300)).unwrap();
        assert_eq!((turn.after, turn.until), (200, 300));
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "next"));
        let next = spoken.follow(&ended(400)).unwrap();
        assert_eq!((next.after, next.until), (300, 400));
    }

    /// The goal changes `op` the session asked OMP for (a readback is no change).
    fn changes(fake: &crate::host::testing::Fake, op: &str) -> usize {
        fake.seen("goal")
            .iter()
            .filter(|command| command["op"] == op)
            .count()
    }

    /// OMP refuses a goal change until it has restored a resumed session's goal, while the
    /// readback already shows the goal in the state the change acts on: the change is tried again
    /// until it takes.
    #[tokio::test]
    async fn a_goal_refusal_the_readback_contradicts_is_retried() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| {
            s.goal = Some("paused");
            s.goal_refusals = 2;
        });
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(
            goal_to(&*session, "resume", &GOING).await,
            Ok(GoalStatus::Active)
        );
        assert_eq!(changes(&fake, "resume"), 3);
    }

    /// A refusal the readback does not contradict is final, and the error says why OMP refused.
    #[tokio::test]
    async fn a_goal_refusal_the_readback_agrees_with_is_final_and_named() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| {
            s.goal = Some("paused");
            s.goal_refusals = 1;
        });
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        // A pause acts on an active goal; this one reads paused, so nothing is retried.
        let refused = goal_to(&*session, "pause", &[GoalStatus::Active])
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "the goal reads back paused (pause refused: There is no paused goal to resume.)"
        );
        assert_eq!(changes(&fake, "pause"), 1);
    }
}
