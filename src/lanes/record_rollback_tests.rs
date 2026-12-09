//! Rollback and upgrade readability of the lane record against 0.2.12. A rollback switches to the
//! one previous version, which then reads the records this version wrote; an update reads the
//! records the previous version wrote. `Reader` is the 0.2.12 record reduced to what its reader has
//! no default for. It is frozen: a later release adds its own reader beside it and never edits
//! this one.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Claim, Intent, OpenInput, Record, State, validate};
use crate::config::Config;
use crate::host::headless::Headless;
use crate::lanes::Lanes;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StateReader {
    Starting,
    Running,
    Held,
    Claimed,
    Rejected,
    Closing,
    Closed,
}

#[expect(
    dead_code,
    reason = "read by the deserializer only: the fields are the contract"
)]
#[derive(Debug, Deserialize)]
struct WatchReader {
    round_ms: i64,
    reminders: u8,
    alerted: bool,
    stuck: bool,
    active_ms: i64,
    ceiling_warned: Vec<String>,
    dialogs: Vec<String>,
    active_noticed: bool,
}

#[expect(
    dead_code,
    reason = "read by the deserializer only: the fields are the contract"
)]
#[derive(Debug, Deserialize)]
struct IntentReader {
    outcome: String,
    note: String,
    checks: Vec<String>,
    step: String,
    receipt: Vec<String>,
}

/// Every field the 0.2.12 reader fails without, with the type it reads.
#[expect(
    dead_code,
    reason = "read by the deserializer only: the fields are the contract"
)]
#[derive(Debug, Deserialize)]
struct Reader {
    key: String,
    title: String,
    brief: String,
    checks: Vec<Value>,
    cwd: String,
    model: String,
    look_only: bool,
    ceilings: Value,
    worktrees: Vec<String>,
    state: StateReader,
    opened_ms: i64,
    run_id: String,
    earlier_ids: Vec<String>,
    objection: Vec<String>,
    receipt: Vec<String>,
    deny: Vec<String>,
    allow: Vec<String>,
    grants: Vec<Value>,
    watch: WatchReader,
    intent: Option<IntentReader>,
}

fn built(checks: Value) -> Record {
    let config = Config::default();
    let input = OpenInput {
        key: "web-1".into(),
        title: "Fix it".into(),
        brief: Some("Do the thing".into()),
        checks,
        cwd: Some(std::env::temp_dir().display().to_string()),
        model: Some("p/m".into()),
        ..OpenInput::default()
    };
    let valid = validate(&input, &config.lanes).unwrap();
    Lanes::<Headless>::build(&valid, &config, "run".into())
}

/// A record on its way out: claimed, then closing with a recorded intent.
fn closing() -> Record {
    let mut rec = built(json!([
        { "kind": "command", "argv": ["true"] },
        { "kind": "owner", "text": "looks right" },
    ]));
    rec.state = State::Closing;
    rec.prev = Some(State::Claimed);
    rec.claim = Some(Claim {
        at_ms: 1,
        evidence: "tests pass".into(),
        close_at_ms: 2,
    });
    rec.intent = Some(Intent {
        outcome: "completed".into(),
        note: "done".into(),
        condition: None,
        checks: vec!["true: pass".into()],
        step: "receipt".into(),
        receipt: vec!["closed".into()],
        lesson: None,
        quiescence: crate::host::startup::Cleanup::Unknown,
    });
    rec
}

#[test]
fn records_written_now_read_in_0_2_12() {
    for rec in [
        built(json!([{ "kind": "command", "argv": ["true"] }])),
        closing(),
    ] {
        let stored = serde_json::to_string(&rec).unwrap();
        let old: Reader = serde_json::from_str(&stored)
            .unwrap_or_else(|e| panic!("0.2.12 cannot read this record: {e}\n{stored}"));
        assert_eq!(
            (old.key.as_str(), old.run_id.as_str(), old.opened_ms),
            (rec.key.as_str(), rec.run_id.as_str(), rec.opened_ms)
        );
        // 0.2.12 refuses a record whose stored checks list is empty.
        assert_eq!(old.checks.len(), rec.checks.len(), "{stored}");
        assert_eq!(old.intent.is_some(), rec.intent.is_some(), "{stored}");
    }
}

/// The closing record as 0.2.12 stored it, byte for byte.
const STORED_BY_0_2_12: &str = r#"{"key":"web-1","title":"Fix it","brief":"Do the thing","checks":[{"argv":["true"],"kind":"command"},{"argv":[],"kind":"command"}],"proof":[null,{"kind":"owner","text":"looks right"}],"thread":null,"cwd":"/tmp","model":"p/m","thinking":null,"origin":null,"look_only":false,"ceilings":{"minutes":null,"tokens":null,"cost":null},"worktrees":[],"state":"closing","prev":"claimed","outcome":null,"opened_ms":1796741601604,"closed_ms":null,"run_id":"run","handle":null,"session_id":null,"session_file":null,"earlier_ids":[],"pid":null,"start_note":null,"startup_cleanup":"unknown","pending_reopen":null,"held_by":null,"hold_reason":null,"claim":{"at_ms":1,"evidence":"tests pass","close_at_ms":2},"objection":[],"intent":{"outcome":"completed","note":"done","condition":null,"checks":["true: pass"],"step":"receipt","receipt":["closed"],"lesson":null,"quiescence":"unknown"},"receipt":[],"lost":null,"deny":[],"allow":[],"grants":[],"last_block":null,"doubt":null,"watch":{"round_ms":1796741601604,"reminders":0,"alerted":false,"stuck":false,"active_ms":0,"ceiling":null,"ceiling_warned":[],"dialogs":[],"active_noticed":false,"thread_post_ms":null,"held_back":null},"spend":null,"priority":5,"runtime":"headless","worker":null}"#;

#[test]
fn a_record_0_2_12_stored_reads_as_the_same_record() {
    let read: Record = serde_json::from_str(STORED_BY_0_2_12).unwrap();
    let mut same = closing();
    same.cwd = "/tmp".into();
    same.opened_ms = 1_796_741_601_604;
    same.watch.round_ms = 1_796_741_601_604;
    assert_eq!(read, same);
}

/// The fields written only for the 0.2.11 and 0.2.12 readers, by their path in the stored record.
const WRITTEN_FOR_ROLLBACK: [&[&str]; 15] = [
    &["ceilings"],
    &["deny"],
    &["allow"],
    &["grants"],
    &["last_block"],
    &["priority"],
    &["intent", "lesson"],
    &["watch", "round_ms"],
    &["watch", "reminders"],
    &["watch", "alerted"],
    &["watch", "stuck"],
    &["watch", "active_ms"],
    &["watch", "ceiling"],
    &["watch", "ceiling_warned"],
    &["watch", "thread_post_ms"],
];

#[test]
fn a_record_without_its_rollback_fields_reads_as_the_same_record() {
    let mut rec = closing();
    // The value a watch reset writes; the record as built holds the opening time instead.
    rec.watch.round_ms = 0;
    let stored = serde_json::to_value(&rec).unwrap();
    assert_eq!(
        serde_json::from_value::<Record>(stored.clone()).unwrap(),
        rec
    );
    for path in WRITTEN_FOR_ROLLBACK {
        let mut without = stored.clone();
        let (field, parents) = path.split_last().unwrap();
        let parent = parents.iter().fold(&mut without, |v, p| &mut v[*p]);
        assert!(
            parent.as_object_mut().unwrap().remove(*field).is_some(),
            "{path:?}"
        );
        let read: Record =
            serde_json::from_value(without).unwrap_or_else(|e| panic!("{path:?} absent: {e}"));
        assert_eq!(read, rec, "{path:?}");
    }
}
