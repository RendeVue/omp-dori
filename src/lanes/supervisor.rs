//! Lane supervision uses the host's shared deadline, cleanup evidence and durable retry cap.
//! Only an exact-identity timeout with proven exit may retry; every attempt rechecks the lease.

use std::sync::Arc;

use tokio::sync::watch;

use super::Lanes;
use super::record::Record;
use crate::host::startup::{self, Begin, Cleanup, Recovery, StartupOutcome, StartupStage};
use crate::host::{Control, Runtime, StartError, StartSpec, Started};
use crate::store::lanes::Revision;

pub(super) struct Launch<'a> {
    pub(super) record: &'a mut Record,
    pub(super) revision: &'a mut Revision,
    pub(super) spec: StartSpec,
    pub(super) reply: &'a mut super::replies::Reply,
}

pub(super) struct Stopped {
    pub(super) detail: String,
    pub(super) cleanup: Cleanup,
}

pub(super) fn cleanup(error: &StartError) -> Cleanup {
    match error {
        StartError::Refused(_) => Cleanup::NotSpawned,
        StartError::Startup { cleanup, .. } => *cleanup,
    }
}

fn rejected(detail: String, cleanup: Cleanup) -> StartError {
    StartError::Startup {
        stage: StartupStage::Spawn,
        outcome: StartupOutcome::Rejected,
        cleanup,
        detail,
    }
}

fn cancelled() -> StartError {
    StartError::Startup {
        stage: StartupStage::Spawn,
        outcome: StartupOutcome::Cancelled,
        cleanup: Cleanup::NotSpawned,
        detail: "work session startup cancelled; work retained".into(),
    }
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn supervise(
        &self,
        runtime: &R,
        mut launch: Launch<'_>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<R::Session>, Started), StartError> {
        let target = format!("lane:{}", launch.record.key);
        let recovery = launch.spec.expected_id.as_ref().map(|_| Recovery {
            store: &self.env.store,
            target: &target,
        });
        loop {
            if let Err(error) = self
                .ready_attempt(&mut launch, recovery.as_ref(), &mut cancel)
                .await
            {
                if let Some(recovery) = &recovery {
                    self.hold_episode(recovery, &error.to_string())
                        .await
                        .map_err(|detail| rejected(detail, cleanup(&error)))?;
                }
                return Err(error);
            }
            let result = self.run_attempt(runtime, &launch, cancel.clone()).await;
            let error = match result {
                Ok((session, started)) if *cancel.borrow() => {
                    let stopped = stop(&*session).await;
                    StartError::Startup {
                        stage: StartupStage::Binding,
                        outcome: StartupOutcome::Cancelled,
                        cleanup: stopped.cleanup,
                        detail: format!(
                            "startup cancelled after binding {}: {}",
                            started.session_id, stopped.detail
                        ),
                    }
                }
                Ok(pair) => return Ok(pair),
                Err(error) => error,
            };
            launch.record.startup_cleanup = Some(cleanup(&error));
            *launch.revision = self
                .save(
                    launch.record,
                    Some(*launch.revision),
                    Some(error.to_string()),
                )
                .await
                .map_err(|detail| rejected(detail, cleanup(&error)))?;
            if self
                .starts
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(error);
            }
            let Some(recovery) = &recovery else {
                return Err(error);
            };
            let Some(delay) = recovery
                .retry(&error)
                .await
                .map_err(|detail| rejected(detail, cleanup(&error)))?
            else {
                return Err(error);
            };
            if launch.reply.pending() {
                let episode = recovery
                    .read()
                    .await
                    .map_err(|detail| rejected(detail, cleanup(&error)))?
                    .ok_or_else(|| {
                        rejected("recovery episode disappeared".into(), cleanup(&error))
                    })?;
                launch
                    .reply
                    .recovering(&launch.record.key, &episode, delay)
                    .map_err(|detail| rejected(detail, cleanup(&error)))?;
            }
        }
    }

    async fn ready_attempt(
        &self,
        launch: &mut Launch<'_>,
        recovery: Option<&Recovery<'_>>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(), StartError> {
        if *cancel.borrow() {
            return Err(cancelled());
        }
        if let (Some(recovery), Some(id)) = (recovery, &launch.spec.expected_id) {
            let episode = recovery.admit(id, cancel.clone()).await.map_err(|detail| {
                if *cancel.borrow() {
                    cancelled()
                } else {
                    rejected(detail, Cleanup::Unknown)
                }
            })?;
            // A pending reopen owns the episode it continues; an expired or ended one was renewed.
            if let Some(pending) = launch.record.pending_reopen.as_mut()
                && pending.episode_ms != episode.started_ms
            {
                pending.episode_ms = episode.started_ms;
                *launch.revision = self
                    .save(
                        launch.record,
                        Some(*launch.revision),
                        Some("reopen continues in a fresh recovery episode".into()),
                    )
                    .await
                    .map_err(|detail| rejected(detail, Cleanup::Unknown))?;
            }
            let prior = self
                .previous_exit(launch.record)
                .await
                .map_err(|detail| rejected(detail, Cleanup::Unknown))?;
            if let Some(prior) = prior.filter(|cleanup| !cleanup.confirmed()) {
                return Err(rejected(
                    "previous startup writer exit is unconfirmed; work retained".into(),
                    prior,
                ));
            }
            if self.lease_free(launch.record.worker.as_deref(), id).await != Some(true) {
                return Err(rejected(
                    "session lease is held or unknown; work retained".into(),
                    prior.unwrap_or_default(),
                ));
            }
            launch.record.start_note = Some(format!(
                "starting existing session; attempt {}",
                episode.retries.saturating_add(1)
            ));
            launch.record.lost = None;
        }
        if *cancel.borrow() {
            return Err(cancelled());
        }
        if launch.record.handle.as_deref() == Some(launch.spec.handle.as_str()) {
            launch.spec.handle = crate::host::random_hex(8);
        }
        launch.record.handle = Some(launch.spec.handle.clone());
        launch.record.startup_cleanup = Some(Cleanup::Unknown);
        *launch.revision = self
            .save(launch.record, Some(*launch.revision), None)
            .await
            .map_err(|detail| {
                launch.record.startup_cleanup = Some(Cleanup::NotSpawned);
                StartError::Refused(detail)
            })?;
        // Ownership/lease reads and durable handle writes consume the same episode budget.
        if let (Some(recovery), Some(id)) = (recovery, &launch.spec.expected_id) {
            match recovery.begin(id, Begin::Continue).await {
                Ok(episode) => {
                    launch.spec.recovery_deadline =
                        Some(startup::episode_deadline(episode.deadline_ms));
                }
                Err(detail) => {
                    launch.record.startup_cleanup = Some(Cleanup::NotSpawned);
                    return Err(rejected(detail, Cleanup::NotSpawned));
                }
            }
        }
        Ok(())
    }

    async fn run_attempt(
        &self,
        runtime: &R,
        launch: &Launch<'_>,
        cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<R::Session>, Started), StartError> {
        // One allocation per process attempt keeps its large I/O future out of every lane RPC frame.
        let started = Box::pin(runtime.start_supervised(launch.spec.clone(), cancel));
        // The notice posts while the start goes on: it never ends, so the start's result wins. Boxed
        // for the same reason as the start.
        let notice = Box::pin(async {
            tokio::time::sleep(startup::STARTUP_NOTICE).await;
            let detail = match &launch.spec.expected_id {
                Some(id) => {
                    format!("still starting existing session {id}; conversation and work retained")
                }
                None => "still starting the new work session".into(),
            };
            self.alert(&launch.record.key, "session starting", &detail, true)
                .await;
            std::future::pending().await
        });
        tokio::select! {
            result = started => result,
            never = notice => never,
        }
    }
}

pub(super) async fn stop<S: Control>(session: &S) -> Stopped {
    match session.close(true).await {
        Ok(stopped) => Stopped {
            detail: format!("{}: {:?}", stopped.how, stopped.detail),
            cleanup: stopped.cleanup,
        },
        Err(detail) => Stopped {
            detail,
            cleanup: Cleanup::Unknown,
        },
    }
}
