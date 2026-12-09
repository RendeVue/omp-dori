//! Report delivery, turn-end posting, proof settlement and the pass over open work sessions.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::attach;
use super::evidence::{self, Needs, ReportInput};
use super::record::{Record, State};
use super::{Lanes, Posted};
use crate::config::Language;
use crate::host::dialogs::GoalStatus;
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::params as p;
pub(crate) use crate::store::lanes::HELD_FOR_CATALY;
use crate::store::lanes::{LaneDone, LaneWrite, ReportRow};
use crate::sys::{ErrorClass, now_ms};

/// The longest the lane pass sleeps; events and deadlines wake it sooner. It catches what changes
/// without either, such as a queued launch whose worker became ready.
const BACKSTOP: Duration = Duration::from_mins(1);

/// Brief retries for a transient hold or event write failure during lane recovery.
const HOLD_RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

impl<R: Runtime> Lanes<R> {
    /// Stores a lane's message, then tells the lead and posts it to the thread. In a thread that is
    /// Cataly's ([`Lanes::cataly_thread`]) nothing is posted: Cataly hears it and decides.
    pub(super) async fn report(
        self: &Arc<Self>,
        rec: &Record,
        input: &Value,
    ) -> Result<String, String> {
        let r: ReportInput = p::parse::<ReportInput>(input).map_err(|e| format!("report: {e}"))?;
        evidence::check_report(&r)?;
        let uploads = attach::of_report(rec, &r.attach)?;
        let needs = r.needs.map(evidence::Needs::as_str);
        let text = r.text.trim();
        let cataly = self.cataly_thread(rec);
        let relay = if cataly {
            HELD_FOR_CATALY
        } else {
            "not posted"
        };
        let stored =
            json!({ "files": [], "calls": [], "attach": uploads, "needs": needs }).to_string();
        // Keep the old report row readable after a rollback. Its kind is no longer a policy input.
        let kind = "progress".to_string();
        let write = LaneWrite::Report {
            key: rec.key.clone(),
            run_id: rec.run_id.clone(),
            kind: kind.clone(),
            text: text.to_string(),
            summary: None,
            evidence: stored.clone(),
            items: Vec::new(),
            relay: relay.into(),
        };
        let number = match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Report { number, .. } => number,
            other => return Err(format!("report not stored: {other:?}")),
        };
        let id = format!("{}#{number}", rec.key);
        // In Cataly's thread the report is its only way to the owner, so it wakes Cataly.
        self.emit(report_event(
            &rec.key,
            text,
            number,
            !uploads.is_empty(),
            cataly,
            r.needs,
        ));
        let row = ReportRow {
            key: rec.key.clone(),
            number,
            run_id: rec.run_id.clone(),
            at_ms: now_ms(),
            kind,
            text: text.to_string(),
            summary: None,
            new_items: 0,
            relay: relay.into(),
            evidence: stored,
        };
        let at = row.at_ms;
        let files = match (uploads.len(), cataly) {
            (0, false) => String::new(),
            (n, false) => format!("; {n} file(s) attached for the thread post"),
            (0, true) => "; not posted: Cataly posts in this thread".to_string(),
            (n, true) => {
                format!("; {n} attachment(s) available to Cataly; not posted to the thread")
            }
        };
        if !cataly {
            // The post can outlast the tool's answer deadline (Discord retries, uploads): it goes
            // on its own task after the lane's previous report post, and its outcome lands in the
            // report's relay state (EVR req. 66).
            let (done, posted) = tokio::sync::watch::channel(false);
            let before = self
                .posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(rec.key.clone(), posted);
            let (lanes, rec, needs) = (Arc::clone(self), rec.clone(), r.needs);
            tokio::spawn(async move {
                if let Some(mut before) = before {
                    // A sender dropped without finishing (a panicked post) also lets the next go.
                    let _ = before.wait_for(|finished| *finished).await;
                }
                lanes.relay(&rec, &row, needs, &uploads).await;
                let _ = done.send(true);
            });
        }
        Ok(format!(
            "report {id} recorded at {}{files}",
            crate::jobs::instant_text(at)
        ))
    }

    /// Whether the lane's Discord thread is Cataly's (`[cataly] work_threads = "cataly"`): Cataly
    /// takes the owner's messages there and decides what goes in it, so the hub posts none of the
    /// lane's own text there; Cataly hears it instead.
    fn cataly_thread(&self, rec: &Record) -> bool {
        rec.thread
            .as_deref()
            .is_some_and(|t| t.starts_with("discord:"))
            && self.cfg().lead_takes_lane_threads()
    }

    /// At hub start: the newest report of the lane's run, when it is a progress report not yet
    /// posted (0.2.10 held one back until the thread was quiet, or a post was cut short), goes to
    /// the thread once, under the post key it always had. When the thread is now Cataly's it is
    /// held, and Cataly hears it as it would a new report there.
    pub(super) async fn unposted_progress(&self, key: &str) {
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        if !rec.open() {
            return;
        }
        let (k, run) = (rec.key.clone(), rec.run_id.clone());
        let Ok(last) = self
            .env
            .store
            .read(move |r| r.reports(&k, Some(&run), 1))
            .await
        else {
            return;
        };
        if let Some(row) = last
            .into_iter()
            .find(|r| r.kind == "progress" && r.relay == "not posted")
        {
            let mut stored = serde_json::from_str::<Value>(&row.evidence).unwrap_or_default();
            let needs = stored
                .get_mut("needs")
                .and_then(|v| serde_json::from_value::<Needs>(v.take()).ok());
            let uploads: Vec<String> = stored
                .get_mut("attach")
                .and_then(|v| serde_json::from_value(v.take()).ok())
                .unwrap_or_default();
            if self.cataly_thread(&rec) {
                self.hold_unposted_progress(&rec, &row, needs, !uploads.is_empty())
                    .await;
            } else {
                self.relay(&rec, &row, needs, &uploads).await;
            }
        }
    }

    /// Retry the original report only; a later run or newer report makes it ineligible.
    async fn hold_unposted_progress(
        &self,
        rec: &Record,
        row: &ReportRow,
        needs: Option<Needs>,
        has_attachments: bool,
    ) {
        let Some(thread) = &rec.thread else {
            return;
        };
        let emit = report_event(
            &rec.key,
            &row.text,
            row.number,
            has_attachments,
            true,
            needs,
        );
        for delay in HOLD_RETRIES.iter().copied().map(Some).chain([None]) {
            // A reload stops the next attempt; an already queued write keeps its route.
            if self.starts.stopping.load(Ordering::Acquire) || !self.cataly_thread(rec) {
                return;
            }
            let notice = crate::jobs::event::build("hub", emit.clone(), &[], false, &[], now_ms());
            let write = LaneWrite::HoldUnpostedReport {
                key: row.key.clone(),
                run_id: row.run_id.clone(),
                number: row.number,
                thread: thread.clone(),
                notice: Box::new(notice),
            };
            match self.env.store.lanes(write).await {
                Ok(LaneDone::Done) => {
                    self.env.event_stream.wake_after_commit();
                    return;
                }
                Ok(_) => return,
                Err(why) => {
                    let retry = delay.filter(|_| why.class() == ErrorClass::Transient);
                    log::warn(
                        "report not held for Cataly",
                        &[
                            ("lane", &rec.key),
                            ("error", &why),
                            ("again", &retry.is_some()),
                        ],
                    );
                    let Some(retry) = retry else { return };
                    tokio::time::sleep(retry).await;
                }
            }
        }
    }

    /// Posts a stored message to its thread at most once.
    async fn relay(&self, rec: &Record, row: &ReportRow, needs: Option<Needs>, uploads: &[String]) {
        let set = |relay: String| LaneWrite::Relay {
            key: row.key.clone(),
            number: row.number,
            relay,
        };
        let Some(thread) = rec
            .thread
            .as_deref()
            .and_then(|t| t.strip_prefix("discord:"))
        else {
            let _ = self.env.store.lanes(set("held: no thread".into())).await;
            return;
        };
        let language = self.cfg().hub.language;
        let (head, mark) = match (language, needs) {
            (Language::Korean, None) => ("작업 세션 소식", ""),
            (Language::Korean, Some(Needs::Owner)) => ("작업 세션 소식", "[주인님 답 필요] "),
            (Language::Korean, Some(Needs::Lead)) => ("작업 세션 소식", "[Cataly 답 필요] "),
            (Language::English, None) => ("Work session update", ""),
            (Language::English, Some(Needs::Owner)) => ("Work session update", "[needs: owner] "),
            (Language::English, Some(Needs::Lead)) => ("Work session update", "[needs: cataly] "),
        };
        let (files, left_out) = attach::load(uploads, language);
        let text = format!(
            "{head}: {mark}{}{left_out}",
            evidence::thread_lines(&row.text)
        );
        let seed = format!("lane-report:{}:{}", row.key, row.number);
        let outcome = self.env.threads.post(thread, &text, &seed, &files).await;
        let relay = match &outcome {
            Posted::Confirmed => "posted".to_string(),
            Posted::Rejected(why) => format!("failed: {why}"),
            Posted::Uncertain(why) => format!("uncertain: {why}"),
        };
        let _ = self.env.store.lanes(set(relay)).await;
        if let Posted::Rejected(why) | Posted::Uncertain(why) = outcome {
            self.alert_home(
                &rec.key,
                "report not posted",
                &format!("report {}#{}: {why}", row.key, row.number),
                false,
            )
            .await;
        }
    }

    /// A turn of the lane ended without a report: its last words go to its thread once, masked as
    /// the hub's other posts; in Cataly's thread they go to Cataly instead. A report recorded in
    /// the turn already spoke for it; one of a later turn does not.
    pub(super) async fn turn_words(&self, key: &str, turn: super::life::Turn) {
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        let Some(thread) = rec
            .thread
            .as_deref()
            .and_then(|t| t.strip_prefix("discord:"))
            .filter(|_| rec.open())
        else {
            return;
        };
        let (k, run) = (rec.key.clone(), rec.run_id.clone());
        let (after, until) = (turn.after, turn.until);
        // An unreadable ledger counts as a report: a post twice is worse than none.
        let reported = self
            .env
            .store
            .read(move |r| r.reported_between(&k, &run, after, until))
            .await
            .unwrap_or(true);
        if reported {
            return;
        }
        if self.cataly_thread(&rec) {
            self.emit(to_cataly(key, &turn.words).with("turn", "ended"));
            return;
        }
        let text = crate::sys::secrets::mask(&turn.words);
        let seed = format!("lane-turn:{key}:{}:{until}", rec.run_id);
        if let Posted::Rejected(why) | Posted::Uncertain(why) =
            self.env.threads.post(thread, &text, &seed, &[]).await
        {
            self.alert_home(key, "last words not posted", &why, false)
                .await;
        }
    }

    /// The lane pass task: proof settlement, dialog notices, held
    /// messages, lost worker lanes and queued launches.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), String> {
        // Restarts need the OMP probe (DESIGN 3.4); wait for it as the lead does.
        let mut probed = self.env.omp.report_changes();
        while self.env.omp.report().is_none() {
            tokio::select! {
                _ = probed.changed() => {}
                () = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = stop.changed() => return Ok(()),
            }
        }
        self.recover().await;
        // A worker that connects or drops wakes the sweep: a lost lane reattaches, a queued one
        // starts (docs/design/workers.md 2.4, 2.6).
        let mut workers = crate::worker::link::registry().map(|w| w.changes());
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            self.pass().await;
            self.reattach().await;
            self.queue_sweep().await;
            let sleep = BACKSTOP
                .min(
                    crate::worker::link::registry()
                        .and_then(|w| w.next_retry())
                        .unwrap_or(Duration::MAX),
                )
                .max(Duration::from_millis(200));
            tokio::select! {
                () = self.nudge.notified() => {}
                () = tokio::time::sleep(sleep) => {}
                () = worker_change(&mut workers) => {}
                _ = stop.changed() => {}
            }
        }
    }

    /// Supervise each open lane; changes wake this pass without waiting for the backstop.
    async fn pass(self: &Arc<Self>) {
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn("oversight pass skipped", &[("error", &e)]);
                return;
            }
        };
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            self.oversee(&rec).await;
        }
    }

    /// Resume a submitted close as soon as its session is idle and its inbox is clear.
    async fn oversee(self: &Arc<Self>, rec: &Record) {
        if rec.state == State::Claimed {
            self.start_proof(rec);
            return;
        }
        let Some(session) = self.session(&rec.key) else {
            return;
        };
        if rec.lost.is_some() || rec.intent.is_some() {
            return;
        }
        let snap = session.snapshot();
        self.dialogs(rec, &snap.dialogs).await;
        if !matches!(rec.state, State::Running | State::Rejected) {
            return;
        }
        self.held_back(rec, &session).await;
    }

    /// Dialog hold notices (WS req. 18): one per distinct set, cleared silently.
    async fn dialogs(&self, rec: &Record, dialogs: &[crate::host::Dialog]) {
        let mut set: Vec<String> = dialogs
            .iter()
            .map(|d| format!("{:?} {}", d.kind, d.id).to_lowercase())
            .collect();
        set.sort();
        if set == rec.watch.dialogs {
            return;
        }
        if !set.is_empty() {
            self.alert(&rec.key, "held by a dialog", &set.join(", "), true)
                .await;
        }
        self.keep(&rec.key, |r| r.watch.dialogs = set).await;
    }

    /// Messages from the owner or the lead that the lane's goal keeps out (HOST req. 50). A goal
    /// the lane paused itself is resumed for them and they are delivered ([`Lanes::flush_inbox`]);
    /// when the goal still refuses (blocked by its budget, or the resume failed) the lead hears
    /// the real reason once, and again only when it changes (LANE req. 47).
    async fn held_back(&self, rec: &Record, session: &R::Session) {
        let goal = || session.snapshot().goal.as_ref().map(|g| g.status);
        if matches!(goal(), Some(GoalStatus::Paused)) {
            self.flush_inbox(&rec.key, session, false).await;
        }
        let why = match goal() {
            Some(GoalStatus::Paused)
                if rec.runtime == crate::config::session::RuntimeKind::Tern =>
            {
                Some("the goal is paused in its terminal; pause provenance is unknown")
            }
            Some(GoalStatus::Paused) => Some("the goal is paused"),
            Some(GoalStatus::Blocked) => Some("the goal is blocked by its budget"),
            _ => None,
        };
        let waiting = match why {
            Some(_) => self.mailbox(&rec.key).list().await.map_or(0, |rows| {
                rows.iter()
                    .filter(|(_, row)| super::life::answers(row))
                    .count()
            }),
            None => 0,
        };
        let why = why.filter(|_| waiting > 0);
        if rec.watch.held_back.as_deref() == why {
            return;
        }
        if let Some(why) = why {
            self.alert(
                &rec.key,
                "messages undelivered",
                &format!(
                    "{waiting} message(s) from the owner or Cataly wait undelivered: {why}. \
                     Ask the owner to reopen work session {}; a budget stop needs the owner.",
                    rec.key
                ),
                true,
            )
            .await;
        }
        let why = why.map(str::to_string);
        self.keep(&rec.key, |r| r.watch.held_back = why).await;
    }
}

/// The `work.message` for lane text held from Cataly's thread: it wakes Cataly, is marked for that
/// thread, and carries the whole masked text as its body, since the event's own text is cut and the
/// thread never shows it.
fn to_cataly(key: &str, text: &str) -> Emit {
    let masked = crate::sys::secrets::mask(text);
    let shown = evidence::cut(&evidence::display(&masked), super::WAKE_TEXT);
    let mut event = Emit::new(EventKind::WorkMessage, Severity::Info, true, key)
        .with("lane", key)
        .with("text", shown)
        .with("thread", "cataly");
    event.body = Some(masked.into_owned());
    event
}

fn report_event(
    key: &str,
    text: &str,
    number: i64,
    has_attachments: bool,
    cataly: bool,
    needs: Option<Needs>,
) -> Emit {
    let event = if cataly {
        let event = to_cataly(key, text);
        // Carry only the report identity. The lead reads its validated paths from the report row.
        if has_attachments {
            event.with("report_number", number)
        } else {
            event
        }
    } else {
        let shown = evidence::cut(
            &evidence::display(&crate::sys::secrets::mask(text)),
            super::WAKE_TEXT,
        );
        Emit::new(EventKind::WorkMessage, Severity::Info, needs.is_some(), key)
            .with("lane", key)
            .with("text", shown)
    };
    match needs {
        Some(who) => event.with("needs", who.as_str()),
        None => event,
    }
}

/// The next change of the workers' connections; never, without a worker table.
async fn worker_change(rx: &mut Option<watch::Receiver<u64>>) {
    if let Some(rx) = rx
        && rx.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}
