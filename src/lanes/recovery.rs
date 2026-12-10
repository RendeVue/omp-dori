//! Durable recovery decisions, including the pre-supervisor lane-record upgrade boundary.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::life::goal_to;
use super::record::{Record, State};
use super::{Lanes, RestartNotice};
use crate::host::dialogs::GoalStatus;
use crate::host::lead::ownership;
use crate::host::startup::{Cleanup, Recovery};
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::store::lanes::Revision;

/// `meta` key set once the open 0.2.10 requests went to Cataly.
const REQUESTS_HANDED_OVER: &str = "requests_handed_over";
/// Characters of a handed-over request's notes.
const REQUEST_NOTES: usize = 300;

impl<R: Runtime> Lanes<R> {
    pub(super) async fn admit_restart(
        &self,
        config: &crate::config::Config,
        rec: &Record,
    ) -> Result<PathBuf, String> {
        let exe = self
            .admission(
                config,
                rec.worker.as_deref(),
                rec.pending_reopen.as_ref().is_some_and(|p| p.owner),
            )
            .await?;
        self.tern_spend(rec).await?;
        Ok(exe)
    }

    /// `None` is the legacy no-journal case: the caller must still prove a free lease.
    pub(super) async fn previous_exit(&self, rec: &Record) -> Result<Option<Cleanup>, String> {
        if let Some(cleanup) = rec.startup_cleanup.filter(|cleanup| cleanup.confirmed()) {
            return Ok(Some(cleanup));
        }
        let Some(handle) = &rec.handle else {
            return Ok(Some(Cleanup::Unknown));
        };
        // 0.2.6 had no journal or cleanup field. HOST-20 closed its processes on shutdown;
        // retain its lease-based recovery only at that precise on-disk migration boundary.
        if rec.startup_cleanup.is_none() && !ownership::recorded(&self.env.state_dir, handle)? {
            return Ok(None);
        }
        ownership::reconcile_attempt(&self.env.state_dir, handle, rec.worker.as_deref())
            .await
            .map(Some)
    }

    pub(super) async fn hold_episode(
        &self,
        recovery: &Recovery<'_>,
        why: &str,
    ) -> Result<(), String> {
        if !self.starts.stopping.load(Ordering::Acquire)
            && recovery
                .read()
                .await?
                .is_some_and(|episode| episode.state == "active")
        {
            recovery.end("held", Some(why.to_string())).await?;
        }
        Ok(())
    }

    /// The lane's startup is recorded: its recovery episode ended, and is nobody's window any more.
    pub(super) async fn end_episode(&self, key: &str) -> Result<(), String> {
        let target = format!("lane:{key}");
        Recovery {
            store: &self.env.store,
            target: &target,
        }
        .end("bound", None)
        .await
    }

    pub(super) async fn recovery_hold(&self, rec: &Record) -> Result<Option<String>, String> {
        if rec.state == State::Held
            && (rec.pending_reopen.is_none()
                || rec.start_note.as_deref() == Some("start held: model"))
        {
            return Ok(Some(
                rec.lost
                    .as_ref()
                    .or(rec.hold_reason.as_ref())
                    .cloned()
                    .unwrap_or_else(|| "startup held for inspection".into()),
            ));
        }
        let target = format!("lane:{}", rec.key);
        let episode = Recovery {
            store: &self.env.store,
            target: &target,
        }
        .read()
        .await?;
        if let Some(pending) = &rec.pending_reopen
            && episode
                .as_ref()
                .is_none_or(|episode| episode.started_ms != pending.episode_ms)
        {
            return Err("pending reopen belongs to a different or missing recovery episode".into());
        }
        Ok(episode
            .filter(|episode| episode.state == "held")
            .map(|episode| {
                episode
                    .detail
                    .unwrap_or_else(|| "explicit owner retry required".into())
            }))
    }

    pub(super) async fn prune_attempts(&self) {
        if let Err(error) = ownership::prune(&self.env.state_dir, &self.env.store).await {
            crate::log::warn("lane attempt records retained", &[("error", &error)]);
        }
    }

    /// Hub start (LANE req. 70; decision 9): finish recorded intents, bring every lane that was
    /// running back on its exact file once the lease is free, resume goals that were active, leave
    /// held lanes held, then report the resumed-session and unanswered-message counts.
    pub(super) async fn recover(self: &Arc<Self>, restart_notice: RestartNotice) {
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn("lane recovery skipped", &[("error", &e)]);
                return;
            }
        };
        let mut had_work = false;
        for row in rows {
            had_work |= row.state == State::Running.name() || row.state == State::Starting.name();
            self.recover_one(&row.key).await;
            let (this, key) = (Arc::clone(self), row.key.clone());
            tokio::spawn(async move { this.unposted_progress(&key).await });
        }
        let mut resumed: Vec<String> = self
            .live_map()
            .iter()
            .filter(|(_, s)| s.alive())
            .map(|(key, _)| key.clone())
            .collect();
        resumed.sort();
        let count = resumed.len();
        // The lane supervisor may run again without a hub restart. Only the first recovery
        // publishes the restart to the owner or wakes the lead.
        let first = self.resumed.set(resumed).is_ok();
        match self
            .env
            .store
            .read(crate::store::Reads::owed_reply_count)
            .await
        {
            Ok(owed) => {
                let config = self.cfg();
                let handover = self.open_requests_once().await;
                // The archived 0.2.10 request list is a private note for the next owner wake.
                let proactive = first && handover.is_none();
                // Relay replies recover on their own original routes. Only work-session
                // recovery warrants a separate home-room post after a same-version restart.
                let report = proactive
                    && restart_notice == RestartNotice::Restart
                    && (had_work || count > 0);
                let wake = (report || proactive && restart_notice == RestartNotice::VersionChange)
                    && config.lead.as_ref().is_some_and(|lead| lead.autostart);
                let notice = match config.hub.language {
                    crate::config::Language::Korean => {
                        format!("재시작: 작업 세션 {count}개 재개, 답할 메시지 {owed}개")
                    }
                    crate::config::Language::English => {
                        format!(
                            "Restarted: {count} work sessions resumed, {owed} messages awaiting replies"
                        )
                    }
                };
                let mut emit = Emit::new(EventKind::HubResumed, Severity::Info, wake, "hub")
                    .with("resumed", count)
                    .with("owed", owed)
                    .with("notice", notice);
                emit.body.clone_from(&handover);
                self.emit(if report { emit.for_owner() } else { emit });
                if handover.is_some() {
                    self.mark_requests_handed_over().await;
                }
            }
            Err(error) => log::warn("restart counts unavailable", &[("error", &error)]),
        }
        self.nudge.notify_one();
        self.prune_attempts().await;
    }

    /// The requests a 0.2.10 lead left open, once: nothing reads the request log since 0.2.11, so
    /// the first restart after the update gives Cataly the list with its restart notice.
    async fn open_requests_once(&self) -> Option<String> {
        let read = self
            .env
            .store
            .read(|r| {
                Ok(match r.meta(REQUESTS_HANDED_OVER)? {
                    Some(_) => Vec::new(),
                    None => r.open_requests()?,
                })
            })
            .await;
        let open = match read {
            Ok(open) if !open.is_empty() => open,
            Ok(_) => return None,
            Err(error) => {
                log::warn("open requests not read", &[("error", &error)]);
                return None;
            }
        };
        let mut body = format!(
            "Open requests from before the update ({}), from the old request log that nothing \
             reads any more. This list is for reference. Wait for the owner to ask before resuming any of them:",
            open.len()
        );
        for r in open {
            let _ = write!(body, "\n#{} {} (from {}", r.id, r.title, r.source);
            if let Some(thread) = r.thread {
                let _ = write!(body, ", thread {thread}");
            }
            body.push(')');
            if let Some(next) = r.next.filter(|n| !n.trim().is_empty()) {
                let _ = write!(body, " next: {next}");
            }
            let notes = r.notes.trim();
            if !notes.is_empty() {
                let _ = write!(
                    body,
                    " notes: {}",
                    super::evidence::cut(notes, REQUEST_NOTES)
                );
            }
        }
        Some(body)
    }

    async fn mark_requests_handed_over(&self) {
        let write = crate::store::lead::LeadWrite::Meta {
            key: REQUESTS_HANDED_OVER.into(),
            value: crate::sys::now_ms().to_string(),
        };
        if let Err(error) = self.env.store.lead(write).await {
            log::warn("open requests not marked handed over", &[("error", &error)]);
        }
    }

    pub(super) async fn recover_one(self: &Arc<Self>, key: &str) -> String {
        let Ok(_turn) = self.turn(key).await else {
            return "busy".into();
        };
        let Ok((mut rec, rev)) = self.load(key).await else {
            return "record unreadable".into();
        };
        if rec.intent.is_some() {
            return match self.finish_close(rec, rev).await {
                Ok(done) => format!("{done} (finished the recorded close)"),
                Err(e) => format!("close held: {e}"),
            };
        }
        match self.recovery_hold(&rec).await {
            Ok(Some(reason)) => return format!("held: {reason}; work retained"),
            Ok(None) => {}
            Err(reason) => return format!("held: recovery state unreadable: {reason}"),
        }
        let (Some(id), Some(file)) = (rec.session_id.clone(), rec.session_file.clone()) else {
            return self.recover_without_session(&mut rec, rev).await;
        };
        if rec.state == State::Starting {
            let _ = self
                .unconfirmed(&mut rec, rev, "the hub stopped during the start")
                .await;
            return "start unconfirmed; held for inspection".into();
        }
        let config = self.cfg();
        let exe = match self.admit_restart(&config, &rec).await {
            Ok(exe) => exe,
            Err(e) => {
                rec.lost = Some(format!("not restarted: {e}"));
                let _ = self.save(&rec, Some(rev), Some(format!("lost: {e}"))).await;
                return format!("lost: {e}");
            }
        };
        rec.lost = None;
        let was_active = matches!(rec.state, State::Running | State::Rejected | State::Claimed);
        let reopening = rec.pending_reopen.is_some();
        if reopening {
            rec.prev = Some(State::Running);
            rec.state = State::Held;
        }
        let rev = match self.save(&rec, Some(rev), None).await {
            Ok(r) => r,
            Err(e) => return format!("not restarted: {e}"),
        };
        let outcome = self
            .start(
                rec,
                rev,
                exe,
                &config,
                super::startup::Ownership::ResumeExisting((id.clone(), PathBuf::from(&file))),
                &mut super::replies::Reply::default(),
            )
            .await;
        if outcome != "started" {
            return format!("not restarted: {outcome}");
        }
        let Some(session) = self.session(key) else {
            return format!("not restarted: {outcome}");
        };
        if session.snapshot().session_id.as_deref() != Some(id.as_str()) {
            return "restarted on another session; held for inspection".into();
        }
        if reopening {
            return match self.finish_reopen(key).await {
                Ok(done) => done,
                Err(why) => {
                    self.reopen_failed_locked(key, &why).await;
                    format!("held: {why}; reopen intent and work retained")
                }
            };
        }
        if !was_active {
            return "restarted; stays held (goal paused)".into();
        }
        match goal_to(
            &*session,
            "resume",
            &[GoalStatus::Active, GoalStatus::Complete],
        )
        .await
        {
            Ok(g) => format!("restarted; goal {g:?}").to_lowercase(),
            Err(e) => {
                self.keep(key, |r| r.lost = Some(format!("goal not resumed: {e}")))
                    .await;
                format!("restarted; goal not resumed: {e}")
            }
        }
    }

    /// Hub shutdown: lanes are closed with end of input so their files stay theirs; the next hub
    /// brings them back (decision 9). Records keep their state.
    pub(crate) async fn shutdown(&self) {
        self.starts.cancel_all().await;
        let sessions: Vec<(String, Arc<R::Session>)> = self.live_map().drain().collect();
        let closes = sessions.iter().map(|(key, s)| async move {
            let stopped = super::supervisor::stop(&**s).await;
            self.keep(key, |rec| rec.startup_cleanup = Some(stopped.cleanup))
                .await;
        });
        futures_util::future::join_all(closes).await;
    }
}

impl<R: Runtime> Lanes<R> {
    async fn recover_without_session(&self, rec: &mut Record, rev: Revision) -> String {
        if rec.state != State::Starting {
            return "no session to restart".into();
        }
        if rec.retryable_empty_open()
            && self.previous_exit(rec).await == Ok(Some(Cleanup::NotSpawned))
        {
            rec.startup_cleanup = Some(Cleanup::NotSpawned);
            let why = "no writer spawned; retry the original open (work.start if queued)";
            super::cleanup::hold_failed(rec, why);
            self.announce_hold(rec, rev, why).await;
            return format!("held: {why}; work retained");
        }
        self.unconfirmed(
            rec,
            rev,
            "the hub stopped during startup; writer ownership is unknown; work retained",
        )
        .await
    }
}
