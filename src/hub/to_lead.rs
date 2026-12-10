//! What reaches the lead without the owner writing (DESIGN 6.1 routing, 12.2 C3): events of the
//! kinds the lead acts on, delivered through its inbox (urgent wakes, quiet waits).

use std::fmt::Write as _;
use std::sync::Arc;

use tokio::sync::watch;

use super::Hub;
use crate::host::inbox::{HUB_SENDER, Message};
use crate::jobs::event::{EventKind, field, submitted_proof};
use crate::log;
use crate::store::EventRecord;
use crate::store::lead::LeadWrite;

/// Event kinds the lead hears (WS req. 3, A24, OJ req. 7, 52). A held room is told to the lead once
/// (DESIGN 9.3, COORD-13), besides the reply the relay posts in the room; intake stops are the
/// owner's to fix and stay with him.
const TO_LEAD: [EventKind; 22] = [
    EventKind::ModelFallback,
    EventKind::ModelRestored,
    EventKind::ModelUnexpected,
    EventKind::SpendOffer,
    EventKind::Digest,
    EventKind::HubResumed,
    EventKind::StreamLine,
    EventKind::StreamEnded,
    EventKind::TimerFired,
    EventKind::PhoneEnded,
    EventKind::PhoneIntake,
    EventKind::PrFeedback,
    EventKind::PrCheckFailed,
    EventKind::PrMerged,
    EventKind::PrClosed,
    EventKind::RelayHeld,
    EventKind::WorkSubmitted,
    EventKind::WorkMessage,
    EventKind::WorkEnded,
    EventKind::WorkerOffline,
    EventKind::WorkerOnline,
    EventKind::LaneQueued,
];
/// A longer body is read separately from the store (WS req. 5, OJ req. 52).
const BODY_INLINE: usize = 64 * 1024;
/// How long the router waits before offering an event the lead's inbox did not take once more.
const DELIVER_RETRIES: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
];
const PAGE: u32 = 256;

/// The lead's kinds, and a lane alert the owner was not told (`[lanes] owner_alerts = false`).
/// When work threads are Cataly's (`[cataly] work_threads = "cataly"`) every lane alert reaches
/// it, as it runs those threads.
fn routed(e: &EventRecord, cataly_threads: bool) -> bool {
    TO_LEAD.iter().any(|k| k.name() == e.kind)
        || (e.kind == EventKind::LaneAlert.name()
            && (cataly_threads || field(e.fields.as_deref(), "to").as_deref() == Some("lead")))
}

/// Whether an event wakes the lead. A held room does not: the owner was told in the room, only he
/// can release it, and a session that just left a hand-off unconfirmed should get no further prompt
/// on its own account; the notice goes out with the lead's next wake.
fn wakes_lead(e: &EventRecord) -> bool {
    e.urgent && e.kind != EventKind::RelayHeld.name()
}

/// The inbox identity of an event. The owner-return digest carries one replacing identity per
/// subject, so an undelivered earlier one is retired instead of piling up while no lead runs; every
/// other event is once-only by its ID.
fn identity_of(e: &EventRecord) -> String {
    if e.kind == EventKind::Digest.name() {
        format!(
            "{}{}:{}",
            crate::store::host::LATEST_PREFIX,
            e.kind,
            e.subject
        )
    } else {
        format!("event:{}", e.id)
    }
}

/// Establish the first cursor before session recovery can emit events. Existing installations
/// retain their cursor and return true; a new installation skips events that predate this startup.
pub(super) async fn prepare(store: &crate::store::Store) -> Result<bool, String> {
    let (cursor, last) = store
        .read(|r| Ok((r.meta("lead_cursor")?, r.last_event_id()?)))
        .await
        .map_err(|e| e.to_string())?;
    if cursor.is_none() {
        store
            .lead(LeadWrite::Meta {
                key: "lead_cursor".into(),
                value: last.to_string(),
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(cursor.is_some())
}

async fn cursor(hub: &Hub) -> Result<i64, String> {
    let stored = hub
        .store
        .read(|r| r.meta("lead_cursor"))
        .await
        .map_err(|e| e.to_string())?;
    match stored.and_then(|v| v.parse().ok()) {
        Some(at) => Ok(at),
        // First run: history stays where it is.
        None => hub
            .store
            .read(crate::store::Reads::last_event_id)
            .await
            .map_err(|e| e.to_string()),
    }
}

/// The file list stays in report evidence; only the private lead notice renders it.
struct ReportFiles {
    number: i64,
    paths: Vec<String>,
    origin: Option<(String, String)>,
}

async fn report_files(
    store: &crate::store::Store,
    e: &EventRecord,
) -> Result<Option<ReportFiles>, String> {
    if e.job != "hub"
        || e.kind != EventKind::WorkMessage.name()
        || field(e.fields.as_deref(), "thread").as_deref() != Some("cataly")
    {
        return Ok(None);
    }
    let Some(number) =
        field(e.fields.as_deref(), "report_number").and_then(|n| n.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    let key = e.subject.clone();
    store
        .read(move |r| {
            let mut files = ReportFiles {
                number,
                paths: vec![],
                origin: None,
            };
            if let Some((run, evidence)) =
                r.report_in_state(&key, number, crate::lanes::oversight::HELD_FOR_CATALY)?
            {
                files.paths = crate::lanes::attach::of_evidence(&evidence);
                // A reopened lane can have a different owner request. Never suggest that request
                // for a previous run, or infer a citation from the report's own words.
                if let Some(row) = r.lane(&key)?
                    && let Ok(rec) =
                        serde_json::from_str::<crate::lanes::record::Record>(&row.record)
                    && rec.run_id == run
                    && let Some(thread) = rec
                        .thread
                        .as_deref()
                        .and_then(|t| t.strip_prefix("discord:"))
                    && let Some(origin) = rec.origin.as_deref()
                    && let Some(("discord", room, message)) = super::owner::cited(origin)
                    && r.owner_word("discord", room, message, crate::host::inbox::LEAD)?
                        .is_some_and(|(text, _)| !text.trim().is_empty())
                {
                    files.origin = Some((origin.to_string(), thread.to_string()));
                }
            }
            Ok(Some(files))
        })
        .await
        .map_err(|e| e.to_string())
}

/// The text the lead receives for one event, including the proof rather than just its preview, and
/// the body of a restart notice (the open 0.2.10 requests it hands over once).
fn text_of(e: &EventRecord, executable: &std::path::Path, files: Option<&ReportFiles>) -> String {
    let proof = submitted_proof(e);
    let mut text = if e.kind == EventKind::HubResumed.name() {
        format!("[event] {}", e.text)
    } else if proof.is_some() {
        format!("[event {}] work session {} submitted", e.kind, e.subject)
    } else {
        format!("[event {}] {}", e.kind, e.text)
    };
    if e.kind == EventKind::HubResumed.name() && e.urgent {
        text.push_str(
            "\nCheck the current status of existing work using read-only evidence. Do not \
             restart, replay, start or unpause any work on account of this notice.",
        );
    }
    if e.kind == EventKind::WorkMessage.name()
        && let Some(needs) = field(e.fields.as_deref(), "needs")
    {
        let needs = if needs == "lead" {
            "Cataly".into()
        } else {
            needs
        };
        let _ = write!(text, "\nNeeds: {needs}");
    }
    if e.kind == EventKind::WorkMessage.name()
        && field(e.fields.as_deref(), "thread").as_deref() == Some("cataly")
    {
        let what = if field(e.fields.as_deref(), "turn").as_deref() == Some("ended") {
            "Its last words of a turn that made no report"
        } else {
            "This report"
        };
        let _ = write!(
            text,
            "\n{what}, not posted: its thread is yours (`work_threads = \"cataly\"`); post there \
             what the owner should read."
        );
    } else if e.kind == EventKind::WorkMessage.name()
        && field(e.fields.as_deref(), "turn").as_deref() == Some("ended")
    {
        text.push_str(
            "\nIts last words of a turn that made no report, not posted: the work session has no \
             thread.",
        );
    }
    if let Some(files) = files {
        if files.paths.is_empty() {
            text.push_str("\nThe report attachments are no longer available.");
        } else {
            let paths: Vec<_> = files
                .paths
                .iter()
                .map(|p| crate::sys::secrets::mask(p))
                .collect();
            let refs: Vec<_> = (0..paths.len())
                .map(|i| crate::lanes::attach::report_file(&e.subject, files.number, i))
                .collect();
            let _ = write!(
                text,
                "\nReport attachments (local paths): {}\nTo attach with op answer: {}\nShare only the files needed, citing the owner's own message for this work; the report is not an owner message.",
                serde_json::json!(paths),
                serde_json::json!(refs)
            );
            if let Some((origin, thread)) = &files.origin {
                let _ = write!(
                    text,
                    "\nOwner request for this work: {origin}. Work thread room: {thread}."
                );
            }
        }
    }
    // A timer's answer goes on its own line from the event's fields, so the event line's length
    // never cuts the ID the answer must carry.
    if e.kind == EventKind::TimerFired.name()
        && let Some(on) = field(e.fields.as_deref(), "answers").filter(|m| !m.is_empty())
        && let Some(id) = field(e.fields.as_deref(), "id").filter(|id| !id.is_empty())
    {
        let _ = write!(text, "\nAnswer the owner with op answer on {on}, id {id}");
    }
    let body = proof.as_deref().or(e.body.as_deref());
    if let Some(body) = body.filter(|b| !b.trim().is_empty()) {
        if body.len() <= BODY_INLINE {
            text.push('\n');
            text.push_str(body);
        } else {
            let executable = executable.display().to_string().replace('\'', "'\\''");
            let _ = write!(
                text,
                "\n(body of {} bytes: run `'{executable}' events --body {}`)",
                body.len(),
                e.id
            );
        }
    } else if let Some(path) = &e.body_path {
        let _ = write!(text, "\n(body in {path})");
    }
    text
}

/// Follows the event stream and hands the lead's kinds to its inbox, once each, in order.
pub(crate) async fn route(hub: Arc<Hub>, mut stop: watch::Receiver<bool>) -> Result<(), String> {
    let mut live = hub.jobs.stream().subscribe();
    let mut at = cursor(&hub).await?;
    let executable = std::env::current_exe().map_err(|e| format!("this binary's path: {e}"))?;
    loop {
        let page = hub
            .store
            .read(move |r| r.events_after(at, PAGE))
            .await
            .map_err(|e| e.to_string())?;
        let moved = page.last().map(|e| e.id);
        let cataly_threads = hub.config().lead_takes_lane_threads();
        for e in page.iter().filter(|e| routed(e, cataly_threads) && !e.dry) {
            // A store read or inbox write that failed may pass: retry under the same identity
            // before advancing the cursor. A persistent file lookup failure must not hide the
            // report text or pretend its attachments were delivered.
            for wait in DELIVER_RETRIES.iter().map(Some).chain([None]) {
                let delivered = async {
                    let text = match report_files(&hub.store, e).await {
                        Ok(files) => text_of(e, &executable, files.as_ref()),
                        Err(why) if wait.is_none() => {
                            log::warn(
                                "report files not read",
                                &[("event", &e.id), ("error", &why)],
                            );
                            format!(
                                "{}\nThe report attachments could not be read; nothing was posted.",
                                text_of(e, &executable, None)
                            )
                        }
                        Err(why) => return Err(why),
                    };
                    hub.lead
                        .deliver(Message {
                            sender: HUB_SENDER.into(),
                            text,
                            urgent: wakes_lead(e),
                            owner: false,
                            identity: Some(identity_of(e)),
                            request_id: None,
                        })
                        .await
                }
                .await;
                match delivered {
                    Ok(_) => break,
                    Err(why) => {
                        log::warn(
                            "event not handed to the lead",
                            &[
                                ("event", &e.id),
                                ("error", &why),
                                ("again", &wait.is_some()),
                            ],
                        );
                        let Some(wait) = wait else { break };
                        tokio::select! {
                            () = tokio::time::sleep(*wait) => {}
                            _ = stop.changed() => return Ok(()),
                        }
                    }
                }
            }
        }
        if let Some(last) = moved {
            at = last;
            let write = LeadWrite::Meta {
                key: "lead_cursor".into(),
                value: at.to_string(),
            };
            hub.store.lead(write).await.map_err(|e| e.to_string())?;
            continue;
        }
        tokio::select! {
            got = live.changed() => if got.is_err() { return Ok(()); },
            _ = stop.changed() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{event, open_temp};

    /// Read the exact attachment selection from the notice, not a path reconstructed by the
    /// test. Give the child its own HOME so no parallel test sees a changed environment.
    #[tokio::test]
    async fn held_report_file_can_be_selected_from_a_home_directory() {
        use crate::lanes::attach;
        const HELD: &str = crate::lanes::oversight::HELD_FOR_CATALY;
        const NAME: &str =
            "hub::to_lead::tests::held_report_file_can_be_selected_from_a_home_directory";
        const HOME_FIXTURE: &str = "CATALY_TEST_REPORT_FILES_HOME";
        let Some(home) = std::env::var_os(HOME_FIXTURE) else {
            let home = crate::sys::fs::tests::scratch("report-file-home");
            let home = home.canonicalize().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("HOME", &home)
                .env(HOME_FIXTURE, &home)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(home).join("work");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("review notes.txt");
        std::fs::write(&path, b"real attachment bytes").unwrap();
        let roots = std::slice::from_ref(&root);
        let (store, _writer, dir) = open_temp("held-report");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        for (key, number, state, paths) in [
            ("a-1", 1, HELD, vec![root.join("old.txt")]),
            (
                "a-1",
                2,
                HELD,
                vec![root.join("not selected.txt"), path.clone()],
            ),
            ("b-1", 2, HELD, vec![root.join("other lane.txt")]),
            ("a-1", 3, "not posted", vec![path.clone()]),
        ] {
            db.execute("INSERT INTO reports (key, number, run_id, at_ms, kind, text, evidence, new_items, relay)
                VALUES (?1, ?2, 'run', 1, 'progress', 'report', ?3, 0, ?4)",
                rusqlite::params![key, number, serde_json::json!({"attach": paths}).to_string(), state]).unwrap();
        }
        let mut e = record(
            EventKind::WorkMessage,
            Some(r#"{"thread":"cataly","report_number":"2"}"#),
        );
        e.job = "hub".into();
        e.body = Some("worker report".into());
        let files = report_files(&store, &e).await.unwrap();
        let notice = text_of(&e, std::path::Path::new("cataly"), files.as_ref());
        assert!(notice.contains("~/work/review notes.txt"), "{notice}");
        assert!(!notice.contains("old.txt") && !notice.contains("other lane.txt"));
        assert!(!notice.contains("Owner request for this work:"));
        let refs: Vec<String> = serde_json::from_str(
            notice
                .lines()
                .find_map(|l| l.strip_prefix("To attach with op answer: "))
                .unwrap(),
        )
        .unwrap();
        let selected = &refs[1..];
        let paths = attach::check_answer(&store, selected, None, roots)
            .await
            .unwrap();
        let (files, note) = attach::load(&paths, crate::config::Language::English);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].bytes, b"real attachment bytes");
        assert_eq!(files[0].name, "review_notes.txt");
        assert_eq!(note, "");
        assert!(
            attach::check_answer(&store, selected, None, &[])
                .await
                .is_err()
        );
        assert!(
            attach::check_answer(&store, &[attach::report_file("a-1", 3, 0)], None, roots)
                .await
                .is_err()
        );
        std::fs::write(&path, format!("ghp_{}", "a".repeat(36))).unwrap();
        assert!(
            attach::check_answer(&store, selected, None, roots)
                .await
                .unwrap_err()
                .contains("secret-shaped")
        );
        // A folder on the reported path replaced by a link, even into an allowed folder.
        let elsewhere = root.with_file_name("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("review notes.txt"), b"other bytes").unwrap();
        std::fs::rename(&root, root.with_file_name("work-before")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        let both = [root.clone(), elsewhere];
        let err = attach::check_answer(&store, selected, None, &both)
            .await
            .unwrap_err();
        assert!(err.contains("no longer at the path"), "{err}");
        e.fields = Some(r#"{"thread":"cataly","turn":"ended"}"#.into());
        assert!(report_files(&store, &e).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_submission_proof_points_to_the_stored_event() {
        let (store, _writer, _dir) = open_temp("lead-event-proof");
        let mut submission = event("hub", EventKind::WorkSubmitted.name(), &[]);
        let proof = "submission evidence\n".repeat(4096);
        submission.fields = Some(serde_json::json!({ "proof": proof }).to_string());
        let records = store.append_events(vec![submission]).await.unwrap();
        let record = &records[0];

        let message = text_of(
            record,
            std::path::Path::new("/tmp/Cataly's bin/cataly"),
            None,
        );

        assert!(message.contains(&format!(
            "`'/tmp/Cataly'\\''s bin/cataly' events --body {}`",
            record.id
        )));
        assert!(!message.contains("submission evidence"));
    }

    fn record(kind: EventKind, fields: Option<&str>) -> EventRecord {
        EventRecord {
            id: 1,
            at_ms: 1,
            job: "lanes".into(),
            subject: "a-1".into(),
            kind: kind.name().into(),
            severity: "warning".into(),
            text: "a-1: words".into(),
            body: None,
            body_path: None,
            urgent: false,
            dry: false,
            fields: fields.map(str::to_string),
        }
    }

    /// A timer's answer line comes whole from the event's fields, however long the event line;
    /// a timer with no message to answer gets none.
    #[test]
    fn a_timer_names_its_answer_on_a_line_of_its_own() {
        let id = format!("{}-1700000000000#12", "n".repeat(64));
        let fired = record(
            EventKind::TimerFired,
            Some(&serde_json::json!({ "answers": "discord:1/2", "id": id }).to_string()),
        );
        let text = text_of(&fired, std::path::Path::new("cataly"), None);
        assert!(
            text.ends_with(&format!(
                "\nAnswer the owner with op answer on discord:1/2, id {id}"
            )),
            "{text}"
        );
        let plain = record(EventKind::TimerFired, Some(r#"{"answers":"","id":""}"#));
        assert!(!text_of(&plain, std::path::Path::new("cataly"), None).contains("Answer"));
    }

    /// A turn's last words reach the lead marked as not posted, and why: its thread is the lead's,
    /// or the work session has none.
    #[test]
    fn unposted_last_words_say_why_they_were_not_posted() {
        let yours = record(
            EventKind::WorkMessage,
            Some(r#"{"thread":"cataly","turn":"ended"}"#),
        );
        let text = text_of(&yours, std::path::Path::new("cataly"), None);
        assert!(text.contains("its thread is yours"), "{text}");
        assert!(!text.contains("has no thread"), "{text}");
        let threadless = record(EventKind::WorkMessage, Some(r#"{"turn":"ended"}"#));
        let text = text_of(&threadless, std::path::Path::new("cataly"), None);
        assert!(text.contains("the work session has no thread"), "{text}");
        assert!(!text.contains("its thread is yours"), "{text}");
        let report = record(EventKind::WorkMessage, None);
        assert!(!text_of(&report, std::path::Path::new("cataly"), None).contains("not posted"));
    }

    /// A lane alert reaches the lead only when the owner was not told, or every one when work
    /// threads are Cataly's; queued launches always do.
    #[test]
    fn the_lead_hears_alerts_the_owner_was_not_told() {
        let to_lead = record(EventKind::LaneAlert, Some(r#"{"to":"lead"}"#));
        let to_owner = record(EventKind::LaneAlert, Some(r#"{"to":"owner"}"#));
        let untold = record(EventKind::LaneAlert, None);
        assert!(routed(&to_lead, false));
        assert!(!routed(&to_owner, false));
        assert!(!routed(&untold, false));
        assert!(routed(&record(EventKind::LaneQueued, None), false));
        for alert in [&to_lead, &to_owner, &untold] {
            assert!(routed(alert, true), "{:?}", alert.fields);
        }
    }
}
