//! The lane's operational status, including unresolved delivery outcomes.

use serde_json::{Value, json};

use super::record::Record;
use super::{Lanes, State, ThreadStatus, evidence, revision_text};
use crate::host::{Control, Runtime};
use crate::jobs::ops::render::work;

impl<R: Runtime> Lanes<R> {
    /// Asks the live session for its current OMP roster.
    pub(super) async fn subagents(&self, key: &str) -> Result<Value, String> {
        let session = self
            .session(key)
            .ok_or_else(|| format!("no live session for work session '{key}'"))?;
        let roster = session.subagents().await?;
        serde_json::to_value(roster).map_err(|e| e.to_string())
    }

    /// Stored and live status together, for an open list, all lanes, or an exact key.
    pub(crate) async fn status(&self, key: Option<&str>, all: bool) -> Result<Value, String> {
        let rows = match key {
            Some(k) => self.row(k).await?.into_iter().collect(),
            None => self
                .env
                .store
                .read(move |r| r.lanes(!all))
                .await
                .map_err(|e| e.to_string())?,
        };
        let language = self.cfg().hub.language;
        let offer_workflows =
            key.is_some() && crate::omp::superkit::enabled(&self.env.store).await == Ok(true);
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                out.push(json!({ "key": row.key, "state": "damaged" }));
                continue;
            };
            let session = self.session(&rec.key);
            let snap = session.as_ref().map(|s| s.snapshot());
            let agent = snap.as_ref().map_or("gone".to_string(), |s| {
                format!("{:?}", s.status).to_lowercase()
            });
            let goal = snap
                .as_ref()
                .and_then(|s| s.goal.as_ref())
                .map_or("unknown".into(), |g| {
                    format!("{:?}", g.status).to_lowercase()
                });
            let approvals = snap.as_ref().map_or(0, |s| s.dialogs.len());
            let dialogs: Vec<_> = snap
                .iter()
                .flat_map(|s| &s.dialogs)
                .map(|dialog| {
                    json!({
                        "id": dialog.id,
                        "kind": dialog.kind,
                        "title": dialog.title.as_deref().map(|title| evidence::cut(title, 120)),
                    })
                })
                .collect();
            let (report, report_error) = self.latest_report(&rec).await;
            let delivery = self.delivery_doubt(&rec).await;
            let (next, queue_error) = self.next_step(&rec).await;
            let mut entry = json!({
                "key": rec.key,
                "title": rec.title,
                "summary": work::summary(&rec.title, ThreadStatus::of(rec.state), language),
                "thread": rec.thread,
                "worker": rec.worker,
                "cwd": rec.cwd,
                "worktrees": rec.worktrees,
                "state": rec.state.name(),
                "status": rec.status(language),
                "outcome": rec.outcome,
                "opened_ms": rec.opened_ms,
                "closed_ms": rec.closed_ms,
                "revision": revision_text((row.opened_ms, row.revision)),
                "run_id": rec.run_id,
                "session_id": rec.session_id,
                "session_file": rec.session_file,
                "pid": rec.pid,
                "held_by": rec.held_by,
                "reason": rec.hold_reason.as_ref().or(rec.intent.as_ref().map(|i| &i.note)),
                "resume_condition": rec.intent.as_ref().and_then(|i| i.condition.as_ref()),
                "continue_with": next,
                "lost": rec.lost,
                "claim": rec.claim,
                "objection": rec.objection,
                "receipt": rec.receipt,
                "doubt": rec.doubt,
                "live": snap.is_some(),
                "agent": agent,
                "model_check": self.model_finding(&rec.key),
                "goal": goal,
                "progress": snap.as_ref().and_then(|s| s.progress.as_ref()),
                "approvals": approvals,
                "dialogs": dialogs,
                "last_report": report,
                "delivery_doubt": delivery,
            });
            mark_empty(&mut entry, &rec, queue_error);
            if offer_workflows {
                mark_workflows(&mut entry, &rec, session.as_deref()).await;
            }
            if let (Some(error), Some(object)) = (report_error, entry.as_object_mut()) {
                object.insert("report_error".into(), json!(error));
            }
            out.push(entry);
        }
        Ok(Value::Array(out))
    }

    /// The latest report of this run, or the reason it could not be read.
    async fn latest_report(&self, rec: &Record) -> (Option<Value>, Option<String>) {
        let (k, run) = (rec.key.clone(), rec.run_id.clone());
        match self
            .env
            .store
            .read(move |r| r.reports(&k, Some(&run), 1))
            .await
        {
            Ok(reports) => (
                reports.into_iter().next().map(|r| {
                    json!({
                        "at_ms": r.at_ms,
                        "text": evidence::cut(&evidence::display(&r.text), 120),
                    })
                }),
                None,
            ),
            Err(error) => (None, Some(error.to_string())),
        }
    }

    /// How the owner continues a work session, and why its queued retry is unreadable if it is.
    /// An empty workspace whose open failed before OMP spawned retries that open (or its queued
    /// start); one held with a recorded close finishes the close.
    async fn next_step(&self, rec: &Record) -> (Option<&'static str>, Option<String>) {
        if rec.state == State::Held && rec.empty_workspace.is_some() {
            if rec.intent.is_some() {
                return (Some("close"), None);
            }
            if rec.retryable_empty_open() {
                return match self.empty_retry_action(&rec.key).await {
                    Ok(action) => (Some(action), None),
                    Err(error) => (None, Some(error)),
                };
            }
        }
        if rec.state == State::Running && rec.lost.is_some() && rec.intent.is_none() {
            return (Some("reopen"), None);
        }
        (continue_with(rec.state), None)
    }

    /// One pending dialog, kept separate from list rows so large prompts cannot fill the list.
    pub(crate) fn dialog(&self, key: &str, id: &str) -> Result<String, String> {
        let session = self
            .session(key)
            .ok_or_else(|| format!("no live session for work session '{key}'"))?;
        let snapshot = session.snapshot();
        let dialog = snapshot
            .dialogs
            .iter()
            .find(|dialog| dialog.id == id)
            .ok_or_else(|| format!("no such pending dialog '{id}'"))?;
        serde_json::to_string(dialog).map_err(|e| e.to_string())
    }
}

async fn mark_workflows<S: Control>(entry: &mut Value, rec: &Record, session: Option<&S>) {
    if rec.open()
        && rec.state != State::Held
        && rec.intent.is_none()
        && let Some(session) = session
        && let Some(object) = entry.as_object_mut()
    {
        let workflows = session.workflows().await;
        if !workflows.is_empty() {
            object.insert("workflows".into(), json!(workflows));
        }
    }
}

/// Marks an empty-workspace row and names an unreadable queued retry.
fn mark_empty(entry: &mut Value, rec: &Record, queue_error: Option<String>) {
    if rec.empty_workspace.is_some() {
        crate::params::WORKSPACE.set(entry, json!(super::record::WorkspaceMode::Empty));
    }
    if let (Some(error), Some(object)) = (queue_error, entry.as_object_mut()) {
        object.insert("queue_error".into(), json!(error));
    }
}

/// The usual next step, after record-specific close, retry and loss cases: a held or closed lane
/// is reopened (U09: stop and reopen replaced pause and resume); a healthy running one needs nothing.
fn continue_with(state: State) -> Option<&'static str> {
    matches!(state, State::Held | State::Closed).then_some("reopen")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_and_closed_lanes_continue_by_reopen_only() {
        assert_eq!(continue_with(State::Held), Some("reopen"));
        assert_eq!(continue_with(State::Closed), Some("reopen"));
        assert_eq!(continue_with(State::Running), None);
    }
}
