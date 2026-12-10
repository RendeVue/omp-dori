//! A submission is durable before proof runs. Only its current run can settle it, and the
//! Discord receipt belongs to the submission, not the next run of the same lane.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::checks::Outcome;
use super::record::{Record, State};
use super::{Lanes, evidence, git};
use crate::config::Language;
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::sys::now_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ProofRender {
    Review,
    Waiting,
    Closing,
    /// A terminal display, not necessarily a passing proof.
    Result,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProofReceipt {
    pub(crate) channel: String,
    pub(crate) message: String,
    pub(crate) render: ProofRender,
}

/// The submission's current display state, independent of the recorded Discord render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProofStatus {
    Review,
    Finished,
    Closing,
    Progress,
    Superseded,
}

pub(crate) struct ProofCard {
    pub(crate) key: String,
    pub(crate) run: String,
    pub(crate) id: String,
    pub(crate) thread: Option<String>,
    pub(crate) body: String,
    pub(crate) status: ProofStatus,
    pub(crate) created_at_ms: i64,
    pub(crate) attempt_room: Option<String>,
    pub(crate) receipt: Option<ProofReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Queued,
    Checking,
    Owner,
    Ready,
    Return,
    Returned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Submission {
    id: String,
    run: String,
    created_at_ms: i64,
    note: String,
    phase: Phase,
    results: Vec<Outcome>,
    attempt_room: Option<String>,
    receipt: Option<ProofReceipt>,
}

/// The checks' results for the lead, the work session and the close note: English marks.
pub(super) fn lines(results: &[Outcome]) -> Vec<String> {
    marked(results, Language::English)
}

/// The checks' results, each marked pass or fail in `language`; an owner item still to confirm is
/// named as such, without its signal (which only repeats it).
fn marked(results: &[Outcome], language: Language) -> Vec<String> {
    results
        .iter()
        .map(|o| {
            let detail = evidence::thread_text(&o.detail);
            let mark = match (language, o.pass, o.owner) {
                (Language::English, false, true) => return format!("owner confirmation: {detail}"),
                (Language::Korean, false, true) => return format!("주인님 확인: {detail}"),
                (Language::English, true, _) => "pass",
                (Language::English, false, false) => "fail",
                (Language::Korean, true, _) => "통과",
                (Language::Korean, false, false) => "실패",
            };
            format!("{mark} {}: {detail}", evidence::thread_text(&o.signal))
        })
        .collect()
}

/// What the owner still has to confirm.
pub(super) fn owner_items(results: &[Outcome]) -> String {
    results
        .iter()
        .filter(|o| o.owner && !o.pass)
        .map(|o| evidence::thread_text(&o.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Where the current run's submission stands, for a close by the lead.
pub(super) enum Standing<'a> {
    /// No submission of this run is in proof: a close runs the checks.
    Open,
    /// The proof is still running, or returning the work.
    Proving,
    /// Every command check passed; its owner items wait for his confirmation.
    Owner(&'a [Outcome]),
    /// Proved and confirmed: these results stand.
    Ready(&'a [Outcome]),
}

impl Submission {
    fn new(run: String, note: &str) -> Self {
        Self {
            id: crate::host::random_hex(16),
            run,
            created_at_ms: now_ms(),
            note: evidence::thread_text(note),
            phase: Phase::Queued,
            results: Vec::new(),
            attempt_room: None,
            receipt: None,
        }
    }

    fn body(&self) -> String {
        self.body_in(Language::English)
    }

    /// The results and the note; the owner's card marks the results in his language.
    fn body_in(&self, language: Language) -> String {
        let items = marked(&self.results, language).join("\n");
        if self.note.is_empty() {
            items
        } else {
            format!("{items}\n{}", self.note)
        }
    }
}

impl Record {
    fn needs_proof_card(&self) -> bool {
        self.submissions.iter().any(|s| self.shows_card(s))
    }

    fn current_submission(&self, s: &Submission) -> bool {
        s.run == self.run_id && self.submissions.last().is_some_and(|last| last.id == s.id)
    }

    /// A work session without a thread posts no proof result in the owner's home room: Cataly
    /// hears it (`work.submitted`). Only a card the owner must answer goes there, and a card
    /// already posted (or whose create was attempted) is kept up to date.
    fn shows_card(&self, s: &Submission) -> bool {
        !matches!(s.phase, Phase::Queued | Phase::Checking)
            && !s
                .receipt
                .as_ref()
                .is_some_and(|r| r.render == ProofRender::Result)
            && (self.thread.is_some()
                || s.receipt.is_some()
                || s.attempt_room.is_some()
                || (s.phase == Phase::Owner && self.current_submission(s)))
    }

    /// Where the current run's submission stands. A claimed lane is in proof until its submission
    /// settles; one whose work was returned, or that never submitted, is open.
    pub(super) fn standing(&self) -> Standing<'_> {
        if self.state != State::Claimed || self.intent.is_some() {
            return Standing::Open;
        }
        match self.submissions.last().filter(|s| s.run == self.run_id) {
            Some(s) if s.phase == Phase::Owner => Standing::Owner(&s.results),
            Some(s) if s.phase == Phase::Ready => Standing::Ready(&s.results),
            Some(s) if s.phase == Phase::Returned => Standing::Open,
            _ => Standing::Proving,
        }
    }

    fn submission(&mut self) -> Result<&mut Submission, String> {
        self.submissions
            .last_mut()
            .filter(|s| s.run == self.run_id)
            .ok_or_else(|| "no submission for the current run".into())
    }
}

fn failure(signal: &str, detail: &str) -> Outcome {
    Outcome {
        signal: signal.into(),
        pass: false,
        owner: false,
        detail: evidence::cut(&evidence::thread_text(detail), 300),
    }
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn submit(
        &self,
        key: &str,
        run: Option<&str>,
        note: Option<&str>,
    ) -> Result<String, String> {
        let note = note.unwrap_or_default();
        if note.chars().count() > 4000 {
            return Err("submission evidence exceeds 4000 characters".into());
        }
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if run.is_some_and(|r| r != rec.run_id)
            || rec.intent.is_some()
            || !matches!(rec.state, State::Running | State::Rejected)
        {
            return Err(format!(
                "a {} work session cannot submit this run",
                rec.state.name()
            ));
        }
        rec.submissions.retain(|s| {
            !s.receipt
                .as_ref()
                .is_some_and(|r| r.render == ProofRender::Result)
        });
        rec.submissions
            .push(Submission::new(rec.run_id.clone(), note));
        rec.state = State::Claimed;
        rec.claim = None;
        rec.objection.clear();
        self.save(&rec, Some(rev), Some("submitted for proof".into()))
            .await?;
        self.nudge.notify_one();
        Ok("submitted for proof".into())
    }

    pub(super) async fn unsent_items(&self, rec: &Record) -> Vec<Outcome> {
        // An empty workspace keeps its files on the worker; only its identity must still hold.
        if rec.empty_workspace.is_some() {
            return match self.verify_empty_workspace(rec).await {
                Ok(()) => Vec::new(),
                Err(why) => vec![failure("empty workspace", &why)],
            };
        }
        let place = rec.place();
        let mut issues = Vec::new();
        for dir in if rec.worktrees.is_empty() {
            std::slice::from_ref(&rec.cwd)
        } else {
            &rec.worktrees
        } {
            if let Some(detail) = git::unsent(&place, Path::new(dir)).await {
                issues.push(failure("unsent work", &detail));
            }
        }
        issues
    }

    pub(super) async fn proof_results(&self, rec: &Record) -> Vec<Outcome> {
        let unsent = self.unsent_items(rec).await;
        let mut results = self.read_checks(rec).await;
        results.extend(unsent);
        results
    }

    pub(super) async fn ready_to_close(&self, rec: &Record) -> bool {
        rec.lost.is_none()
            && self.undelivered(&rec.key).await == 0
            && self.session(&rec.key).is_some_and(|s| {
                let snap = s.snapshot();
                snap.settled_idle() && snap.dialogs.is_empty()
            })
    }

    pub(super) fn start_proof(self: &std::sync::Arc<Self>, rec: &Record) {
        if rec
            .submissions
            .last()
            .is_some_and(|s| s.run == rec.run_id && s.phase == Phase::Owner)
        {
            return;
        }
        let key = rec.key.clone();
        if !self
            .proving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone())
        {
            return;
        }
        let lanes = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = lanes.advance_submission(&key).await {
                crate::log::warn(
                    "submission not settled",
                    &[("lane", &key), ("error", &error)],
                );
            }
            lanes
                .proving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        });
    }

    pub(super) async fn advance_submission(&self, key: &str) -> Result<(), String> {
        let mut turn = self.turn(key).await?;
        let (mut rec, mut rev) = self.load(key).await?;
        if rec.state != State::Claimed || rec.intent.is_some() {
            return Ok(());
        }
        if rec.submissions.last().is_none_or(|s| s.run != rec.run_id) {
            // Finish a submission that was pending when the hub was upgraded.
            let note = rec.claim.take().map_or_else(String::new, |c| c.evidence);
            rec.submissions
                .push(Submission::new(rec.run_id.clone(), &note));
        }
        let phase = rec.submission()?.phase;
        if matches!(phase, Phase::Queued | Phase::Checking) {
            let results = if phase == Phase::Queued {
                let pending = rec.submission()?;
                let id = pending.id.clone();
                pending.phase = Phase::Checking;
                self.save(&rec, Some(rev), None).await?;
                drop(turn);
                let results = self.proof_results(&rec).await;
                turn = self.turn(key).await?;
                (rec, rev) = self.load(key).await?;
                if rec.state != State::Claimed || rec.intent.is_some() || rec.submission()?.id != id
                {
                    return Ok(());
                }
                results
            } else {
                // A command may already have run; never repeat its effects on restart.
                vec![failure(
                    "proof interrupted",
                    "The hub stopped before recording the result. Inspect the work before submitting again.",
                )]
            };
            let s = rec.submission()?;
            s.phase = if results.iter().any(|o| !o.pass && !o.owner) {
                Phase::Return
            } else if results.iter().any(|o| o.owner && !o.pass) {
                Phase::Owner
            } else {
                Phase::Ready
            };
            s.results = results;
            let body = s.body();
            rev = self
                .save(&rec, Some(rev), Some("proof recorded".into()))
                .await?;
            self.emit(
                Emit::new(EventKind::WorkSubmitted, Severity::Info, true, key)
                    .with("lane", key)
                    .with("proof", body),
            );
            self.status_word(&rec).await;
            self.approvals.notify_one();
        }
        if rec.submission()?.phase == Phase::Ready && self.ready_to_close(&rec).await {
            let unsent = self.unsent_items(&rec).await;
            if unsent.is_empty() {
                let receipt = lines(&rec.submission()?.results);
                self.commit_close(rec, rev, "proof passed", receipt).await?;
                self.approvals.notify_one();
                return Ok(());
            }
            let pending = rec.submission()?;
            pending.results.extend(unsent);
            pending.phase = Phase::Return;
            rev = self
                .save(&rec, Some(rev), Some("work changed before close".into()))
                .await?;
        }
        if rec.submission()?.phase == Phase::Return {
            self.return_submission(key, rec, rev).await?;
        }
        drop(turn);
        Ok(())
    }

    async fn return_submission(
        &self,
        key: &str,
        mut rec: Record,
        rev: super::Revision,
    ) -> Result<(), String> {
        let s = rec.submission()?;
        let text = format!(
            "[proof] Continue this work before submitting again:\n{}",
            s.body()
        );
        let id = format!("proof:{}", s.id);
        let message = crate::host::inbox::Message {
            sender: crate::host::inbox::LEAD.into(),
            text,
            urgent: true,
            owner: false,
            identity: None,
            request_id: Some(id),
        };
        let session = self.session(key);
        if let Some(session) = session.as_deref() {
            self.resume_for_answer(key, session, true, true).await;
        }
        let (_, _, notes) = self
            .inboxes
            .deliver(&self.mailbox(key), &message, session.as_deref())
            .await?;
        rec.state = State::Rejected;
        rec.submission()?.phase = Phase::Returned;
        self.save(&rec, Some(rev), Some("returned to work".into()))
            .await?;
        self.noted(key, notes, true).await;
        self.status_word(&rec).await;
        self.approvals.notify_one();
        Ok(())
    }

    pub(super) async fn track_proof(&self, rec: &Record) {
        if let Some(keys) = self.proof_queue.lock().await.as_mut() {
            if rec.needs_proof_card() {
                keys.insert(rec.key.clone());
            } else {
                keys.remove(&rec.key);
            }
        }
    }

    pub(crate) async fn proof_cards(&self) -> Vec<ProofCard> {
        let mut queue = self.proof_queue.lock().await;
        let rows = if let Some(keys) = queue.as_ref() {
            let keys = keys.clone();
            drop(queue);
            if keys.is_empty() {
                return Vec::new();
            }
            self.env
                .store
                .read(move |r| {
                    let mut rows = Vec::new();
                    for key in keys {
                        if let Some(row) = r.lane(&key)? {
                            rows.push(row);
                        }
                    }
                    Ok(rows)
                })
                .await
        } else {
            let rows = self.env.store.read(|r| r.lanes(false)).await;
            if let Ok(rows) = &rows {
                *queue = Some(
                    rows.iter()
                        .filter_map(|row| {
                            let rec: Record = serde_json::from_str(&row.record).ok()?;
                            rec.needs_proof_card().then_some(rec.key)
                        })
                        .collect(),
                );
            }
            rows
        };
        let Ok(rows) = rows else {
            return Vec::new();
        };
        let mut cards = Vec::new();
        let language = self.cfg().hub.language;
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            for s in &rec.submissions {
                if !rec.shows_card(s) {
                    continue;
                }
                let status = if !rec.current_submission(s) {
                    ProofStatus::Superseded
                } else if rec.state == State::Claimed
                    && rec.intent.is_none()
                    && s.phase == Phase::Owner
                {
                    ProofStatus::Review
                } else if rec.state == State::Closed {
                    ProofStatus::Finished
                } else if s.phase == Phase::Ready {
                    ProofStatus::Closing
                } else {
                    ProofStatus::Progress
                };
                cards.push(ProofCard {
                    key: rec.key.clone(),
                    run: s.run.clone(),
                    id: s.id.clone(),
                    thread: rec.thread.clone(),
                    body: s.body_in(language),
                    status,
                    created_at_ms: s.created_at_ms,
                    attempt_room: s.attempt_room.clone(),
                    receipt: s.receipt.clone(),
                });
            }
        }
        cards
    }

    pub(crate) async fn proof_room(
        &self,
        key: &str,
        id: &str,
        channel: &str,
    ) -> Result<(), String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let proof = rec
            .submissions
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or("unknown submission")?;
        if let Some(bound) = &proof.attempt_room {
            return if bound == channel {
                Ok(())
            } else {
                Err("submission belongs to another room".into())
            };
        }
        proof.attempt_room = Some(channel.into());
        self.save(&rec, Some(rev), None).await.map(|_| ())
    }

    pub(crate) async fn proof_posted(
        &self,
        key: &str,
        id: &str,
        receipt: ProofReceipt,
    ) -> Result<(), String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let proof = rec
            .submissions
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or("unknown submission")?;
        if proof.attempt_room.as_ref() != Some(&receipt.channel)
            || proof.receipt.as_ref().is_some_and(|r| {
                r.message != receipt.message
                    || r.render == ProofRender::Result && receipt.render != ProofRender::Result
            })
        {
            return Err("submission receipt mismatch".into());
        }
        proof.receipt = Some(receipt);
        self.save(&rec, Some(rev), None).await.map(|_| ())
    }

    pub(crate) async fn answer_proof(
        &self,
        key: &str,
        id: &str,
        finish: bool,
    ) -> Result<String, String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let s = rec
            .submissions
            .last_mut()
            .filter(|s| s.id == id && s.run == rec.run_id && s.phase == Phase::Owner)
            .ok_or("this submission is no longer awaiting confirmation")?;
        if rec.intent.is_some() || rec.state != State::Claimed {
            return Err("this submission is closed".into());
        }
        let outcome = if finish {
            for o in s.results.iter_mut().filter(|o| o.owner) {
                o.pass = true;
            }
            s.phase = Phase::Ready;
            "confirmed by owner"
        } else {
            s.results
                .push(failure("owner review", "The owner asked to continue."));
            s.phase = Phase::Return;
            "owner requested more work"
        };
        self.save(&rec, Some(rev), Some(outcome.into())).await?;
        self.dialogs_changed();
        Ok(outcome.into())
    }
}
