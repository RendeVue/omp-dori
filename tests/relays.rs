//! Telegram and Slack through the real hub, the fake Telegram Bot API and the fake Slack
//! (`tests/support/telegram.rs`, `tests/support/slack.rs`) and the fake OMP lead in its turn mode.
//! Milestone 4 acceptance checks 1-5; check 5 against stock OMP is in `tests/contract_relays.rs`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::TestHub;
use support::slack::{self as fake_slack, FakeSlack};
use support::telegram::{self as fake_tg, FakeTelegram};

const WAIT: Duration = Duration::from_secs(30);
const DM: &str = "D0OWNER";
const GEN: &str = "C0GEN";

/// A hub with the fake OMP lead and the given relays; `extra` is appended to the config.
fn relay_hub(tg: Option<&FakeTelegram>, slack: Option<&FakeSlack>, extra: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns"] {
        hub.fixture("omp", f, Some(""));
    }
    hub.fixture("omp", "answer.json", Some("\"the answer\""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut config = format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    );
    if let Some(tg) = tg {
        let token = hub.private_file("telegram-token", fake_tg::TOKEN);
        config.push_str(&tg.config(&token));
    }
    if let Some(slack) = slack {
        let tokens = hub.private_file("slack-tokens", &FakeSlack::tokens());
        config.push_str(&slack.config(&tokens));
    }
    config.push_str(extra);
    hub.write_config(&config);
    hub
}

fn status(hub: &TestHub, relay: &str) -> Value {
    hub.json(&["status", relay, "--json"])
}

/// Waits until the named relays are healthy and the lead is live.
fn ready(hub: &TestHub, relays: &[&str]) {
    hub.until(WAIT, || {
        let lead = hub.json(&["chat", "status", "--json"]);
        let all = relays.iter().all(|r| status(hub, r)["healthy"] == true);
        (all && lead["phase"] == "live").then_some(())
    });
}

/// Waits until a fresh readback shows the lead idle with nothing sent or waiting, so the next
/// request wakes it. Between a turn's end and that readback the lead's status is unknown: a request
/// handed off then waits for the readback and is not measured as a wake.
fn lead_idle(hub: &TestHub) {
    hub.until(WAIT, || {
        let lead = hub.json(&["chat", "status", "--json"]);
        (lead["session"]["status"] == "idle" && lead["sent"] == 0 && lead["waiting"] == 0)
            .then_some(())
    });
}

fn session_file(hub: &TestHub) -> PathBuf {
    let lead = hub.json(&["chat", "status", "--json"]);
    PathBuf::from(lead["session"]["session_file"].as_str().unwrap())
}

/// User entries of the lead's session file that carry a request tag starting with `tag`.
fn requests(hub: &TestHub, tag: &str) -> Vec<String> {
    let text = std::fs::read_to_string(session_file(hub)).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["message"]["role"] == "user")
        .map(|e| {
            e["message"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .filter(|t| t.contains(tag))
        .collect()
}

/// Each Slack DM request reaches the lead exactly once, in the given order. Requests that arrive
/// while a turn runs (the restart turn among them) can share one batched prompt.
fn delivered_once_in_order(hub: &TestHub, channel: &str, ts: &[&String]) {
    let delivered = requests(hub, &format!("[slack {channel}/")).join("\n");
    let at: Vec<_> = ts
        .iter()
        .map(|ts| {
            let tag = format!("[slack {channel}/{ts}]");
            assert_eq!(delivered.matches(&tag).count(), 1, "{delivered}");
            delivered.find(&tag).unwrap()
        })
        .collect();
    assert!(at.is_sorted(), "{delivered}");
}

fn tg_replies_to(tg: &FakeTelegram, message: i64) -> Vec<fake_tg::Seen> {
    tg.calls("sendMessage")
        .into_iter()
        .filter(|s| s.body["reply_parameters"]["message_id"] == message)
        .collect()
}

fn slack_posts_in(slack: &FakeSlack, channel: &str, thread: &str) -> Vec<fake_slack::Seen> {
    slack
        .calls("chat.postMessage")
        .into_iter()
        .filter(|s| s.body["channel"] == channel && s.body["thread_ts"] == thread)
        .collect()
}

fn relay_db(hub: &TestHub) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}

fn superkit_setting(hub: &TestHub) -> String {
    relay_db(hub)
        .query_row(
            "SELECT value FROM meta WHERE key = 'superkit.enabled'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn telegram_superkit_commands_use_the_owner_gate_and_original_messages() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "\n[hub]\nlanguage = \"en\"\n");
    hub.start();
    ready(&hub, &["telegram"]);

    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 10;
    let send = |id, from, text| {
        let mut msg = FakeTelegram::message(id, FakeTelegram::dm(), from, text);
        msg["date"] = json!(base + u64::try_from(id - 100).unwrap());
        tg.push("message", msg)
    };
    let topic = |id, from, text| {
        let mut msg = FakeTelegram::message(id, FakeTelegram::forum(), from, text);
        msg["date"] = json!(base + u64::try_from(id - 100).unwrap());
        msg["is_topic_message"] = json!(true);
        msg["message_thread_id"] = json!(5);
        tg.push("message", msg)
    };
    let reply = |id| tg.wait(WAIT, |f| tg_replies_to(f, id).pop()).body;
    let mut expired = FakeTelegram::message(100, FakeTelegram::dm(), 7, "/superkit off");
    expired["date"] = json!(base - 31 * 60);
    tg.push("message", expired);
    assert!(
        reply(100)["text"].as_str().unwrap().contains("not changed"),
        "an old first command is refused even with no prior setting"
    );
    send(101, 7, "/superkit off");
    assert!(
        reply(101)["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is off")
    );
    assert_eq!(superkit_setting(&hub), "off");

    topic(102, 8, "/superkit@cataly_bot on");
    send(103, 7, "/superkit on extra");
    assert_eq!(reply(103)["text"], "Usage: /superkit on|off");
    assert!(tg_replies_to(&tg, 102).is_empty(), "stranger was dropped");
    assert_eq!(superkit_setting(&hub), "off");

    let mut edit = FakeTelegram::message(104, FakeTelegram::dm(), 7, "/superkit on");
    edit["date"] = json!(base + 4);
    edit["edit_date"] = json!(base + 5);
    tg.push("edited_message", edit);
    assert_eq!(reply(104)["text"], "the answer");
    send(105, 7, "/superkit@some_other_bot on");
    assert_eq!(reply(105)["text"], "the answer");
    assert_eq!(superkit_setting(&hub), "off");

    topic(106, 7, "/superkit@Cataly_Bot on");
    let result = reply(106);
    assert!(result["text"].as_str().unwrap().contains("Superkit is on"));
    assert_eq!(result["chat_id"], -100);
    assert_eq!(result["message_thread_id"], 5);
    assert_eq!(superkit_setting(&hub), "on");
    for tag in ["7/100", "7/101", "-100:5/102", "7/103", "-100:5/106"] {
        assert_eq!(
            requests(&hub, &format!("[telegram {tag}]")),
            Vec::<String>::new()
        );
    }
    assert!(hub.stop().success());
}

#[test]
fn telegram_superkit_text_and_caption_examples_do_not_authorize_controls() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "\n[hub]\nlanguage = \"en\"\n");
    hub.tool_answers();
    hub.start();
    ready(&hub, &["telegram"]);

    let mut off = FakeTelegram::message(101, FakeTelegram::dm(), 7, "/superkit off");
    let now = off["date"].as_u64().unwrap();
    off["date"] = json!(now - 5);
    tg.push("message", off);
    tg.wait(WAIT, |f| tg_replies_to(f, 101).pop());
    assert_eq!(superkit_setting(&hub), "off");

    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let change = |id| {
        json!({
            "op": "superkit.set", "enabled": true, "message": format!("telegram:7/{id}")
        })
    };
    let ask_on = "Please turn Superkit on for Cataly.";
    for (id, text, entity, caption) in [
        (102, "/superkit on", "blockquote", false),
        (103, ask_on, "expandable_blockquote", false),
        (104, ask_on, "blockquote", true),
        (105, "/superkit on", "code", false),
        (106, "/superkit on", "pre", true),
        (107, ask_on, "pre", false),
        (108, ask_on, "code", true),
    ] {
        let mut quoted = FakeTelegram::message(id, FakeTelegram::dm(), 7, text);
        quoted["date"] = json!(now - 4);
        let entities =
            json!([{"type": entity, "offset": 0, "length": text.encode_utf16().count()}]);
        if caption {
            quoted.as_object_mut().unwrap().remove("text");
            quoted["caption"] = json!(text);
            quoted["caption_entities"] = entities;
            quoted["photo"] = json!([{"file_id": "photo", "width": 10, "height": 10}]);
        } else {
            quoted["entities"] = entities;
        }
        tg.push("message", quoted);
        relay_delivered(&hub, "telegram", "7", &id.to_string());
        assert!(
            requests(&hub, &format!("[telegram 7/{id}]"))
                .join("\n")
                .contains(text)
        );
        let (why, error) = lead.tool(&change(id));
        assert!(error && why.contains("not an owner message"), "{why}");
        assert!(tg_replies_to(&tg, id).is_empty());
        assert_eq!(superkit_setting(&hub), "off");
        lead_idle(&hub);
    }

    let mut own = FakeTelegram::message(109, FakeTelegram::dm(), 7, ask_on);
    own["date"] = json!(now - 3);
    own["entities"] = json!([{"type": "bold", "offset": 0, "length": 6}]);
    tg.push("message", own);
    relay_delivered(&hub, "telegram", "7", "109");
    let (saved, error) = lead.tool(&change(109));
    assert!(!error && saved.contains("Superkit is on"), "{saved}");
    assert_eq!(superkit_setting(&hub), "on");
    assert!(hub.stop().success());
}

#[test]
fn telegram_phone_approval_requires_original_text_not_a_formatted_example() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "\n[hub]\nlanguage = \"en\"\n");
    let carrier = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    carrier.set_nonblocking(true).unwrap();
    let base = carrier.local_addr().unwrap();
    let keys = hub.private_file("koreaaitel", "account_id=AC1a2b3c4d\napi_key=kat-test\n");
    let key = hub.private_file("phone-key", "sk-test");
    let original = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{original}\n[phone]\nenabled = true\nprovider = \"koreaaitel\"\n\
         to = \"+821000000100\"\nfrom = \"+827000000111\"\n\
         call_hours = [\"daily 00:00-24:00\"]\nothers_quiet_hours = []\nzone = \"UTC\"\n\
         koreaaitel_api_base = \"http://{base}\"\napi_base = \"http://127.0.0.1:1\"\n\
         koreaaitel_file = \"{}\"\nkey_file = \"{}\"\n",
        keys.display(),
        key.display()
    ));
    hub.tool_answers();
    hub.start();
    ready(&hub, &["telegram"]);
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let number = "+821000000199";
    let purpose = "Ask whether a table for two is available.";
    let approval = format!("APPROVE PHONE {number}: {purpose}");
    let dial = |id| {
        json!({
            "op": "phone.call", "number": number, "question": purpose,
            "message": format!("telegram:7/{id}")
        })
    };
    for (id, entity) in [(301, "code"), (302, "pre")] {
        let mut example = FakeTelegram::message(id, FakeTelegram::dm(), 7, &approval);
        let entities =
            json!([{"type": entity, "offset": 0, "length": approval.encode_utf16().count()}]);
        if entity == "pre" {
            example.as_object_mut().unwrap().remove("text");
            example["caption"] = json!(approval);
            example["caption_entities"] = entities;
            example["photo"] = json!([{"file_id": "photo", "width": 10, "height": 10}]);
        } else {
            example["entities"] = entities;
        }
        tg.push("message", example);
        relay_delivered(&hub, "telegram", "7", &id.to_string());
        let (why, error) = lead.tool(&dial(id));
        assert!(error && why.contains("not an owner message"), "{why}");
        lead_idle(&hub);
    }
    assert_eq!(
        carrier.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    tg.push(
        "message",
        FakeTelegram::message(303, FakeTelegram::dm(), 7, &approval),
    );
    relay_delivered(&hub, "telegram", "7", "303");
    let (outcome, error) = lead.tool(&dial(303));
    assert!(!error && outcome.contains("calling now"), "{outcome}");
    let (connection, _) = hub.until(WAIT, || carrier.accept().ok());
    drop(connection);
    assert!(hub.stop().success());
}

#[test]
fn telegram_superkit_only_requires_the_chosen_receipt_to_render() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(
        Some(&tg),
        None,
        "\n[hub]\nlanguage = \"en\"\n[outgoing]\nbanned_characters = [\",\", \"N\"]\n",
    );
    hub.start();
    ready(&hub, &["telegram"]);

    let mut off = FakeTelegram::message(101, FakeTelegram::dm(), 7, "/superkit off");
    let now = off["date"].as_u64().unwrap();
    off["date"] = json!(now - 3);
    tg.push("message", off);
    let sent = tg.wait(WAIT, |f| tg_replies_to(f, 101).pop());
    assert!(
        sent.body["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is off")
    );
    assert_eq!(superkit_setting(&hub), "off");

    // The older command is refused, and its chosen receipt contains a banned comma.
    // The newer command succeeds, but its chosen receipt also cannot be rendered ("New").
    let db = relay_db(&hub);
    for (id, when, setting) in [(102, now - 4, "off"), (103, now - 2, "on")] {
        let mut on = FakeTelegram::message(id, FakeTelegram::dm(), 7, "/superkit on");
        on["date"] = json!(when);
        tg.push("message", on);
        hub.until(WAIT, || {
            db.query_row(
                "SELECT answer FROM handoffs WHERE relay = 'telegram' AND room = '7' AND message = ?1",
                [id.to_string()],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .filter(|answer| answer == "dropped")
        });
        assert_eq!(superkit_setting(&hub), setting);
        assert!(tg_replies_to(&tg, id).is_empty());
    }
    tg.push(
        "message",
        FakeTelegram::message(104, FakeTelegram::dm(), 7, "ordinary request"),
    );
    let normal = tg.wait(WAIT, |f| tg_replies_to(f, 104).pop());
    assert_eq!(normal.body["text"], "the answer");
    assert!(hub.stop().success());
}

#[test]
fn telegram_superkit_receipt_does_not_retry_a_permanent_refusal() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "\n[hub]\nlanguage = \"en\"\n");
    hub.start();
    ready(&hub, &["telegram"]);

    let mut off = FakeTelegram::message(101, FakeTelegram::dm(), 7, "/superkit off");
    let now = off["date"].as_u64().unwrap();
    off["date"] = json!(now - 2);
    tg.refuse_text("Superkit is off");
    tg.push("message", off);
    let db = relay_db(&hub);
    hub.until(WAIT, || {
        db.query_row(
            "SELECT state FROM outbox_parts WHERE relay = 'telegram' AND room = '7' \
             AND source = '101' AND uncertain = 0",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|state| state == "dropped")
    });
    assert_eq!(superkit_setting(&hub), "off");

    let mut on = FakeTelegram::message(102, FakeTelegram::dm(), 7, "/superkit on");
    on["date"] = json!(now - 1);
    tg.push("message", on);
    let sent = tg.wait(WAIT, |f| tg_replies_to(f, 102).pop());
    assert!(
        sent.body["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is on")
    );
    assert_eq!(superkit_setting(&hub), "on");
    assert_eq!(tg_replies_to(&tg, 101).len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn telegram_superkit_receipt_ignores_another_chats_cached_answer_room() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(
        Some(&tg),
        None,
        "chats = [-100]\n\n[hub]\nlanguage = \"en\"\n",
    );
    hub.tool_answers();
    hub.start();
    ready(&hub, &["telegram"]);

    let mut question = FakeTelegram::message(101, FakeTelegram::forum(), 7, "answer in General");
    question["is_topic_message"] = json!(true);
    question["message_thread_id"] = json!(5);
    tg.push("message", question);
    relay_delivered(&hub, "telegram", "-100:5", "101");
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    // Confirm a part in General, then keep the rest of that lead answer pending so its explicit
    // destination stays cached while the DM's command (same chat-local ID) is processed.
    let tail = "Refuse this tail";
    tg.refuse_text(tail);
    let (said, error) = lead.tool(&json!({
        "op": "answer", "message": "telegram:-100:5/101", "room": "-100:1",
        "text": format!("{}\n\n{tail}", "x".repeat(4080))
    }));
    assert!(!error && said.contains("retried by itself"), "{said}");
    assert!(tg.calls("sendMessage").iter().any(|s| {
        s.body["chat_id"] == -100 && s.body["text"] == tail && s.body["message_thread_id"].is_null()
    }));

    tg.push(
        "message",
        FakeTelegram::message(101, FakeTelegram::dm(), 7, "/superkit off"),
    );
    let receipt = tg.wait(WAIT, |f| {
        f.calls("sendMessage").into_iter().find(|s| {
            s.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("Superkit is off"))
        })
    });
    assert_eq!(receipt.body["chat_id"], 7);
    assert_eq!(receipt.body["reply_parameters"]["message_id"], 101);
    assert_eq!(superkit_setting(&hub), "off");
    assert!(hub.stop().success());
}

#[test]
fn telegram_superkit_receipt_does_not_retry_an_uncertain_send() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "\n[hub]\nlanguage = \"en\"\n");
    hub.start();
    ready(&hub, &["telegram"]);

    let mut off = FakeTelegram::message(101, FakeTelegram::dm(), 7, "/superkit off");
    let now = off["date"].as_u64().unwrap();
    off["date"] = json!(now - 2);
    tg.script_send(500);
    tg.push("message", off);
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    hub.until(WAIT, || {
        db.query_row(
            "SELECT state FROM outbox_parts WHERE relay = 'telegram' AND room = '7' AND source = '101'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|state| state == "dropped")
    });
    assert_eq!(superkit_setting(&hub), "off");
    assert_eq!(tg_replies_to(&tg, 101).len(), 1);
    assert!(hub.stop().success());

    hub.start();
    ready(&hub, &["telegram"]);
    let mut on = FakeTelegram::message(102, FakeTelegram::dm(), 7, "/superkit on");
    on["date"] = json!(now - 1);
    tg.push("message", on);
    let later = tg.wait(WAIT, |f| tg_replies_to(f, 102).pop());
    assert!(
        later.body["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is on")
    );
    assert_eq!(superkit_setting(&hub), "on");
    assert_eq!(tg_replies_to(&tg, 101).len(), 1, "the old send is in doubt");
    assert!(hub.stop().success());
}

#[test]
fn slack_superkit_supports_socket_commands_and_mentioned_text_for_the_owner() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(
        None,
        Some(&slack),
        "allow = [\"U0OTHER\"]\n\n[hub]\nlanguage = \"en\"\n",
    );
    hub.start();
    ready(&hub, &["slack"]);

    let native = |team, user, trigger, text| slack.slash(team, user, trigger, text);
    let native_reply = |envelope: &str| {
        let body = slack.wait(WAIT, |f| f.slash_reply(envelope));
        assert_eq!(body["response_type"], "ephemeral");
        body["text"].as_str().unwrap().to_string()
    };
    let off = native(fake_slack::TEAM, fake_slack::OWNER, "101.1.hash", "off");
    assert!(native_reply(&off).contains("Superkit is off"));
    assert_eq!(superkit_setting(&hub), "off");
    let other = native(fake_slack::TEAM, "U0OTHER", "102.1.hash", "on");
    assert!(native_reply(&other).contains("Only the owner"));
    let foreign = native("T0FOREIGN", fake_slack::OWNER, "103.1.hash", "on");
    let help = native(fake_slack::TEAM, fake_slack::OWNER, "104.1.hash", "");
    assert_eq!(native_reply(&help), "Usage: /superkit on|off");
    assert!(slack.acks().iter().any(|(id, _)| id == &foreign));
    assert!(slack.slash_reply(&foreign).is_none());
    assert_eq!(superkit_setting(&hub), "off");

    slack.use_current_clock();
    let mention = format!("<@{}> /superkit on", fake_slack::ACCOUNT);
    let member = slack.say(GEN, "U0OTHER", &mention, None);
    let reply = |ts: &str| slack.wait(WAIT, |f| slack_posts_in(f, GEN, ts).pop()).body;
    assert!(
        reply(&member)["text"]
            .as_str()
            .unwrap()
            .contains("Only the owner")
    );
    assert_eq!(superkit_setting(&hub), "off");
    let on = slack.say(GEN, fake_slack::OWNER, &mention, None);
    assert!(
        reply(&on)["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is on")
    );
    assert_eq!(superkit_setting(&hub), "on");

    // A new envelope carrying the same Slack admission cannot spend that command again.
    let repeated = native(fake_slack::TEAM, fake_slack::OWNER, "101.1.hash", "off");
    native_reply(&repeated);
    assert_eq!(superkit_setting(&hub), "on");
    let ordinary = slack.say(DM, fake_slack::OWNER, "hello, Cataly", None);
    let answer = slack.wait(WAIT, |f| slack_posts_in(f, DM, &ordinary).pop());
    assert_eq!(answer.body["text"], "the answer");
    let received = requests(&hub, "[slack ");
    assert_eq!(received.len(), 1, "controls must not wake the model");
    assert!(received[0].contains(&format!("[slack {DM}/{ordinary}]")));
    assert!(hub.stop().success());
}

fn relay_delivered(hub: &TestHub, relay: &str, room: &str, message: &str) {
    let db = relay_db(hub);
    hub.until(WAIT, || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM handoffs h JOIN receipts r \
             ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON i.id = r.inbox_id WHERE h.relay = ?1 \
             AND h.room = ?2 AND h.message = ?3 AND i.state = 'delivered')",
            [relay, room, message],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    });
}

#[test]
fn slack_superkit_citations_require_the_owner_and_accept_the_bot_address() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(
        None,
        Some(&slack),
        "allow = [\"U0OTHER\"]\n\n[hub]\nlanguage = \"en\"\n",
    );
    hub.tool_answers();
    hub.start();
    ready(&hub, &["slack"]);
    let (mut lead, _) = support::LeadBridge::connect(&hub);

    let ask_off = "Please turn Superkit off for Cataly.";
    slack.use_current_clock();
    let allowed = slack.say(DM, "U0OTHER", ask_off, None);
    relay_delivered(&hub, "slack", DM, &allowed);
    assert_eq!(requests(&hub, &format!("[slack {DM}/{allowed}]")).len(), 1);
    let change = |room: &str, ts: &str| {
        json!({
            "op": "superkit.set", "enabled": false, "message": format!("slack:{room}/{ts}")
        })
    };
    let (why, error) = lead.tool(&change(DM, &allowed));
    assert!(error && why.contains("not an owner message"), "{why}");

    lead_idle(&hub);
    let other_mention = slack.say(
        DM,
        fake_slack::OWNER,
        &format!("<@U0OTHER> {ask_off}"),
        None,
    );
    relay_delivered(&hub, "slack", DM, &other_mention);
    let (why, error) = lead.tool(&change(DM, &other_mention));
    assert!(error && why.contains("must directly ask"), "{why}");

    lead_idle(&hub);
    let own = slack.say(
        GEN,
        fake_slack::OWNER,
        &format!("<@{}> {ask_off}", fake_slack::ACCOUNT),
        None,
    );
    relay_delivered(&hub, "slack", GEN, &own);
    let (saved, error) = lead.tool(&change(GEN, &own));
    assert!(!error && saved.contains("Superkit is off"), "{saved}");
    assert_eq!(superkit_setting(&hub), "off");
    assert!(hub.stop().success());
}

#[test]
fn slack_superkit_edited_history_cannot_authorize_a_change() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "\n[hub]\nlanguage = \"en\"\n");
    hub.tool_answers();
    hub.start();
    ready(&hub, &["slack"]);
    slack.use_current_clock();
    let off = slack.say(DM, fake_slack::OWNER, "/superkit off", None);
    assert!(
        slack.wait(WAIT, |f| slack_posts_in(f, DM, &off).pop()).body["text"]
            .as_str()
            .unwrap()
            .contains("Superkit is off")
    );
    assert!(hub.stop().success());

    slack.use_current_clock();
    let edited = |text| {
        let ts = slack.ts();
        slack.put(json!({
            "type": "message", "channel": DM, "user": fake_slack::OWNER, "text": text,
            "ts": ts, "edited": {"user": fake_slack::OWNER, "ts": slack.ts()}
        }));
        ts
    };
    let command = edited("/superkit on");
    let written = edited("Please turn Superkit on for Cataly.");
    hub.start();
    ready(&hub, &["slack"]);
    relay_delivered(&hub, "slack", DM, &command);
    relay_delivered(&hub, "slack", DM, &written);
    assert_eq!(superkit_setting(&hub), "off");
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let (why, error) = lead.tool(&json!({
        "op": "superkit.set", "enabled": true, "message": format!("slack:{DM}/{written}")
    }));
    assert!(error && why.contains("unedited hand-off"), "{why}");
    assert_eq!(superkit_setting(&hub), "off");
    assert!(hub.stop().success());
}

/// Waits until the done mark replaced the seen mark on each of `messages`. Both follow the answer
/// in the background, and taking the seen mark off is the last request for a request.
fn slack_done(slack: &FakeSlack, messages: &[&str]) {
    slack.wait(WAIT, |f| {
        let removed = f.calls("reactions.remove");
        messages
            .iter()
            .all(|m| removed.iter().any(|s| s.body["timestamp"] == *m))
            .then_some(())
    });
}

/// Check 5: a Telegram and a Slack request each get the lead's answer in place with a seen mark,
/// then a done mark. Also measures intake latency per relay and Telegram receive lag.
#[test]
fn telegram_and_slack_requests_are_answered_in_place_with_seen_marks() {
    let tg = FakeTelegram::start();
    let slack = FakeSlack::start();
    let mut hub = relay_hub(Some(&tg), Some(&slack), "");
    hub.start();
    ready(&hub, &["telegram", "slack"]);
    lead_idle(&hub);
    tg.push(
        "message",
        FakeTelegram::message(11, FakeTelegram::dm(), 7, "hello from telegram"),
    );
    let answer = tg.wait(WAIT, |f| tg_replies_to(f, 11).pop());
    assert_eq!(answer.body["chat_id"], 7);
    assert_eq!(answer.body["text"], "the answer");
    assert_eq!(
        answer.body["reply_parameters"]["allow_sending_without_reply"],
        false
    );
    // ✍ on receipt, then the done mark replaces it: neither ⏳ nor ✅ is a reaction bots may set.
    let marks = tg.wait(WAIT, |f| {
        let m = f.calls("setMessageReaction");
        (m.len() >= 2).then_some(m)
    });
    assert_eq!(marks.len(), 2, "one seen mark, one done mark");
    assert_eq!(marks[0].body["message_id"], 11);
    assert_eq!(marks[0].body["reaction"][0]["emoji"], "\u{270D}");
    assert_eq!(marks[1].body["message_id"], 11);
    assert_eq!(
        marks[1].body["reaction"],
        json!([{"type": "emoji", "emoji": "\u{1F44C}"}])
    );
    lead_idle(&hub);
    let ts = slack.say(DM, fake_slack::OWNER, "hello from slack", None);
    let posted = slack.wait(WAIT, |f| slack_posts_in(f, DM, &ts).pop());
    assert_eq!(posted.body["text"], "the answer");
    // Once the answer is posted, add the check mark before removing the hourglass.
    let replaced = [
        "reactions.add hourglass_flowing_sand",
        "reactions.add white_check_mark",
        "reactions.remove hourglass_flowing_sand",
    ];
    let marks = |f: &FakeSlack| -> Vec<String> {
        f.seen()
            .into_iter()
            .filter(|s| s.method.starts_with("reactions."))
            .inspect(|s| assert_eq!(s.body["timestamp"], ts.as_str()))
            .map(|s| format!("{} {}", s.method, s.body["name"].as_str().unwrap()))
            .collect()
    };
    slack.wait(WAIT, |f| (marks(f) == replaced).then_some(()));
    assert!(
        slack
            .acks()
            .iter()
            .all(|(_, d)| *d < Duration::from_secs(3))
    );
    let asked = requests(&hub, "[telegram 7/11]");
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].contains("request from the owner (authenticated)")
            && asked[0].contains("> hello from telegram")
    );
    assert_eq!(requests(&hub, &format!("[slack {DM}/{ts}]")).len(), 1);
    // The answers settle the owed replies.
    for relay in ["telegram", "slack"] {
        hub.until(WAIT, || {
            let s = status(&hub, relay);
            (s["counts"]["owed_settled"] == 1 && s["counts"]["queued"] == 0).then_some(())
        });
    }
    // An edit is delivered as kind "edit" labelled with the message it edits, and gets no seen
    // mark (TELE req. 26, MSG req. 6).
    let mut edit = FakeTelegram::message(11, FakeTelegram::dm(), 7, "hello again, edited");
    edit["edit_date"] = json!(2_000_000_000);
    tg.push("edited_message", edit);
    let edited = hub.until(WAIT, || {
        requests(&hub, "[telegram 7/11")
            .into_iter()
            .find(|r| r.contains("hello again, edited"))
    });
    assert!(
        edited.contains("this edits the owner's earlier message 11"),
        "{edited}"
    );
    assert_eq!(
        tg.calls("setMessageReaction").len(),
        2,
        "no seen mark on an edit"
    );
    // Its answer replies to the edited message.
    tg.wait(WAIT, |f| (tg_replies_to(f, 11).len() == 2).then_some(()));
    let stats = hub.json(&["status", "stats", "--json"]);
    for key in [
        "telegram_wake_latency",
        "slack_wake_latency",
        "telegram_receive_lag",
    ] {
        assert!(
            stats[key]["count"].as_u64().unwrap_or(0) >= 1,
            "{key} is {}; all stats: {stats}",
            stats[key]
        );
        eprintln!("measure {key}: {}", stats[key]);
    }
    assert!(hub.stop().success());
}

/// Telegram takes a background job's later turn through the same pipeline: the answer replies to
/// the request, and the later turn's text follows in the same chat as a plain message (DISC-OUT
/// req. 21).
#[test]
fn a_background_result_follows_the_telegram_answer() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.fixture("omp", "followup", Some("\"the backup finished\""));
    hub.start();
    ready(&hub, &["telegram"]);
    lead_idle(&hub);
    tg.push(
        "message",
        FakeTelegram::message(12, FakeTelegram::dm(), 7, "back up, then answer"),
    );
    let sent = tg.wait(WAIT, |f| {
        let sent = f.calls("sendMessage");
        (sent.len() >= 2).then_some(sent)
    });
    assert_eq!(sent[0].body["text"], "the answer", "{sent:?}");
    assert_eq!(sent[0].body["reply_parameters"]["message_id"], 12);
    assert_eq!(sent[1].body["text"], "the backup finished");
    assert_eq!(sent[1].body["chat_id"], 7);
    assert!(
        sent[1].body.get("reply_parameters").is_none(),
        "{:?}",
        sent[1].body
    );
    hub.until(WAIT, || {
        let s = status(&hub, "telegram");
        (s["counts"]["owed_settled"] == 1 && s["counts"]["answers_waiting"] == 0).then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(tg.calls("sendMessage").len(), 2, "each once");
    assert!(hub.stop().success());
}

/// The lead's markdown reaches Telegram as HTML (#421); a part whose markup Telegram refuses goes
/// once more as the plain markdown, so the answer is not lost.
#[test]
fn telegram_answers_are_formatted_and_survive_refused_markup() {
    const ANSWER: &str = "**Done:** run `a<b` & see [the docs](https://x.y)";
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.fixture("omp", "answer.json", Some(&json!(ANSWER).to_string()));
    hub.start();
    ready(&hub, &["telegram"]);
    lead_idle(&hub);
    tg.push(
        "message",
        FakeTelegram::message(13, FakeTelegram::dm(), 7, "format this"),
    );
    let answer = tg.wait(WAIT, |f| tg_replies_to(f, 13).pop());
    assert_eq!(answer.body["parse_mode"], "HTML", "{:?}", answer.body);
    assert_eq!(
        answer.body["text"],
        "<b>Done:</b> run <code>a&lt;b</code> &amp; see <a href=\"https://x.y\">the docs</a>"
    );
    lead_idle(&hub);
    tg.refuse_markup();
    tg.push(
        "message",
        FakeTelegram::message(14, FakeTelegram::dm(), 7, "and again"),
    );
    let sent = tg.wait(WAIT, |f| {
        let sent = tg_replies_to(f, 14);
        (sent.len() >= 2).then_some(sent)
    });
    assert_eq!(sent[0].body["parse_mode"], "HTML", "{sent:?}");
    assert!(sent[1].body.get("parse_mode").is_none(), "{sent:?}");
    assert_eq!(sent[1].body["text"], ANSWER);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(tg_replies_to(&tg, 14).len(), 2, "one refused, one sent");
    assert!(hub.stop().success());
}

/// Check 3: untagged replies in a thread the account posted in are admitted; an unlisted member is
/// dropped; every envelope is acknowledged within 3 s; an upload URL off files.slack.com is refused
/// before any byte is sent.
#[test]
fn slack_threads_allowlist_acks_and_uploads() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let stranger = slack.say(DM, "U0OTHER", "do something for me", None);
    let untagged = slack.say(GEN, fake_slack::OWNER, "a remark in the channel", None);
    let root = slack.say(
        GEN,
        fake_slack::OWNER,
        &format!("<@{}> look at this", fake_slack::ACCOUNT),
        None,
    );
    slack.wait(WAIT, |f| slack_posts_in(f, GEN, &root).pop());
    let reply = slack.say(
        GEN,
        fake_slack::OWNER,
        "and also this, untagged",
        Some(&root),
    );
    slack.wait(WAIT, |f| {
        (slack_posts_in(f, GEN, &root).len() >= 2).then_some(())
    });
    // Wait for both done marks, so any request counted below comes from the uploads.
    slack_done(&slack, &[&root, &reply]);
    assert_eq!(
        requests(&hub, &format!("[slack {GEN}:{root}/{reply}]")).len(),
        1
    );
    for dropped in [&stranger, &untagged] {
        assert!(
            requests(&hub, dropped).is_empty(),
            "{dropped} reached the lead"
        );
        assert!(
            !slack
                .calls("reactions.add")
                .iter()
                .any(|s| s.body["timestamp"] == dropped.as_str()),
            "no seen mark for a dropped message"
        );
    }
    let acks = slack.acks();
    assert!(acks.len() >= 4, "{acks:?}");
    assert!(
        acks.iter().all(|(_, d)| *d < Duration::from_secs(3)),
        "{acks:?}"
    );
    // Uploads: a destination of another workspace is refused before any request (SLACK-04).
    let file = hub.private_file("report.txt", "the report");
    let target = format!("{}/{GEN}", fake_slack::TEAM);
    let before = slack.seen().len();
    let other = hub.cli(&["slack", "upload", "T0OTHER/C0GEN", file.to_str().unwrap()]);
    assert!(!other.status.success());
    assert!(
        String::from_utf8_lossy(&other.stderr).contains("not the workspace"),
        "{other:?}"
    );
    assert_eq!(
        slack.seen().len(),
        before,
        "no request for another workspace"
    );
    // A ticket whose URL is off files.slack.com sends no byte.
    slack.set_upload_url("https://files.slack.com.evil.example/upload/v1/X");
    let refused = hub.cli(&["slack", "upload", &target, file.to_str().unwrap(), "--json"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("files.slack.com"),
        "{refused:?}"
    );
    assert!(
        slack
            .seen()
            .iter()
            .all(|s| !s.method.starts_with("upload/"))
    );
    assert!(slack.calls("files.completeUploadExternal").is_empty());
    slack.set_upload_url("https://files.slack.com/upload/v1/ABC");
    let done = hub.json(&[
        "slack",
        "upload",
        &target,
        file.to_str().unwrap(),
        "--thread",
        &root,
        "--json",
    ]);
    assert_eq!(done["file"], "F0FILE1");
    let sent: Vec<_> = slack
        .seen()
        .into_iter()
        .filter(|s| s.method.starts_with("upload/"))
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].bytes, "the report".len());
    let complete = slack.calls("files.completeUploadExternal");
    assert_eq!(complete[0].body["channel_id"], GEN);
    assert_eq!(complete[0].body["thread_ts"], root.as_str());
    assert!(hub.stop().success());
}

/// A long answer to a mention at the top of a channel, and the lead's later turn, all go into the
/// request's thread: no part reaches the channel top level.
#[test]
fn a_long_slack_answer_and_its_later_turn_stay_in_the_request_thread() {
    long_answer_in_thread(0);
}

/// A rate limit beyond the client's retry budget on the first part keeps the answer in the
/// request's thread once Slack takes posts again.
#[test]
fn a_rate_limited_slack_answer_stays_in_the_request_thread() {
    long_answer_in_thread(1);
}

/// A long answer and a later turn to a top-level mention, the first `limited` posts answered 429.
fn long_answer_in_thread(limited: u32) {
    let slack = FakeSlack::start();
    slack.limit_posts(limited);
    let mut hub = relay_hub(None, Some(&slack), "");
    let long = "word ".repeat(1800);
    hub.fixture("omp", "answer.json", Some(&json!(long).to_string()));
    hub.fixture("omp", "followup", Some("\"the backup finished\""));
    hub.start();
    ready(&hub, &["slack"]);
    lead_idle(&hub);
    let root = slack.say(
        GEN,
        fake_slack::OWNER,
        &format!("<@{}> back up, then answer at length", fake_slack::ACCOUNT),
        None,
    );
    slack.wait(WAIT, |f| {
        f.calls("chat.postMessage")
            .into_iter()
            .any(|s| s.body["text"] == "the backup finished")
            .then_some(())
    });
    hub.until(WAIT, || {
        let s = status(&hub, "slack");
        (s["counts"]["owed_settled"] == 1 && s["counts"]["answers_waiting"] == 0).then_some(())
    });
    let posts: Vec<Value> = slack
        .calls("chat.postMessage")
        .into_iter()
        .filter(|s| s.body["channel"] == GEN)
        .map(|s| s.body)
        .collect();
    assert!(
        posts.len() >= 4,
        "three or more parts and the later turn: {posts:?}"
    );
    assert_eq!(posts.last().unwrap()["text"], "the backup finished");
    for post in &posts {
        assert_eq!(post["thread_ts"], root.as_str(), "{post}");
    }
    assert!(hub.stop().success());
}

fn slack_message_stored(hub: &TestHub, ts: &str) -> bool {
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM arrival_queue \
         WHERE relay = 'slack' AND room = ?1 AND message = ?2 UNION ALL \
         SELECT 1 FROM handoffs WHERE relay = 'slack' AND room = ?1 AND message = ?2)",
        [GEN, ts],
        |r| r.get(0),
    )
    .unwrap()
}

/// Uses a later policy-dropped envelope as a socket barrier: once it is acknowledged, an earlier
/// failed admission must already have finished. No negative assertion depends on a sleep.
fn slack_retries_unadmitted(setup: &str, recover: &str, newer_first: bool) {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute_batch(setup).unwrap();
    drop(db);
    hub.start();
    // A queued fixture intentionally makes `healthy` false; wait for the live socket instead.
    hub.until(WAIT, || {
        let slack = status(&hub, "slack");
        let lead = hub.json(&["chat", "status", "--json"]);
        (slack["health"]["state"] == "connected"
            && slack["health"]["caught_up"] == true
            && lead["phase"] == "live")
            .then_some(())
    });

    // A top-level channel mention has no remembered thread or DM history to recover it.
    let ts = slack.ts();
    let event = json!({"type": "message", "channel": GEN, "channel_type": "channel",
        "user": fake_slack::OWNER, "text": format!("<@{}> keep this request", fake_slack::ACCOUNT),
        "ts": ts});
    let failed = slack.push(event.clone());
    let dropped = slack.push(json!({"type": "reaction_added"}));
    let acks = slack.wait(WAIT, |f| {
        let acks = f.acks();
        acks.iter().any(|(id, _)| id == &dropped).then_some(acks)
    });
    assert!(
        !acks.iter().any(|(id, _)| id == &failed),
        "unadmitted envelope {failed} was acknowledged: {acks:?}"
    );
    assert_eq!(
        requests(&hub, &format!("[slack {GEN}/{ts}]")),
        Vec::<String>::new()
    );

    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute_batch(recover).unwrap();
    drop(db);
    hub.start();
    ready(&hub, &["slack"]);

    if newer_first {
        let newer = slack.say(
            GEN,
            fake_slack::OWNER,
            &format!("<@{}> a newer request", fake_slack::ACCOUNT),
            None,
        );
        slack.wait(WAIT, |f| slack_posts_in(f, GEN, &newer).pop());
        // B's hand-off moves the cursor beyond A. A is still eligible for redelivery, even
        // after the restart above discarded all volatile knowledge of its failed admission.
        let position = newer.replace('.', "");
        hub.until(WAIT, || {
            let s = status(&hub, "slack");
            s["rooms"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["room"] == GEN && r["position"] == position)
                .then_some(())
        });
    }

    // Slack can redeliver the same message after recovery; a subsequent duplicate is safe to ack.
    let retried = slack.push(event.clone());
    slack.wait(WAIT, |f| {
        f.acks().iter().any(|(id, _)| id == &retried).then_some(())
    });
    assert!(
        slack_message_stored(&hub, &ts),
        "redelivered message {ts} was acked without a durable record"
    );
    slack.wait(WAIT, |f| slack_posts_in(f, GEN, &ts).pop());
    let duplicate = slack.push(event);
    slack.wait(WAIT, |f| {
        f.acks()
            .iter()
            .any(|(id, _)| id == &duplicate)
            .then_some(())
    });
    assert_eq!(requests(&hub, &format!("[slack {GEN}/{ts}]")).len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn slack_does_not_ack_a_failed_arrival_write() {
    slack_retries_unadmitted(
        "CREATE TRIGGER fail_slack_arrival BEFORE INSERT ON arrival_queue \
         WHEN NEW.relay = 'slack' AND NEW.room = 'C0GEN' \
         BEGIN SELECT RAISE(FAIL, 'test admission failure'); END;",
        "DROP TRIGGER fail_slack_arrival;",
        false,
    );
}

#[test]
fn slack_redelivers_an_older_unadmitted_message_after_a_newer_one() {
    slack_retries_unadmitted(
        "CREATE TRIGGER fail_slack_arrival BEFORE INSERT ON arrival_queue \
         WHEN NEW.relay = 'slack' AND NEW.room = 'C0GEN' \
         BEGIN SELECT RAISE(FAIL, 'test admission failure'); END;",
        "DROP TRIGGER fail_slack_arrival;",
        true,
    );
}

#[test]
fn slack_does_not_ack_a_full_arrival_queue() {
    slack_retries_unadmitted(
        // The byte count fills the queue without allocating 256 MiB. A held room keeps the
        // fixture queued while the live message tries to enter a different room.
        "INSERT INTO positions (relay, room, position, held, updated_ms) \
         VALUES ('slack', 'D0FULL', 0, 'test queue full', 0); \
         INSERT INTO arrival_queue \
         (relay, room, message, seq, position_at, raw, bytes, created_ms) \
         VALUES ('slack', 'D0FULL', '1.000001', 1000001, 0, '{}', 268435456, 0);",
        "DELETE FROM arrival_queue WHERE relay = 'slack' AND room = 'D0FULL'; \
         DELETE FROM positions WHERE relay = 'slack' AND room = 'D0FULL';",
        false,
    );
}

fn slack_redelivery_after_release(state: &str) {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let ts = slack.ts();
    let event = json!({"type": "message", "channel": GEN, "channel_type": "channel",
        "user": fake_slack::OWNER, "text": format!("<@{}> original request", fake_slack::ACCOUNT),
        "ts": ts});
    slack.push(event.clone());
    slack.wait(WAIT, |f| slack_posts_in(f, GEN, &ts).pop());
    ready(&hub, &["slack"]);
    assert!(hub.stop().success());

    // Reproduce the terminal hand-off retained after an older version released this room.
    // New versions no longer expose a manual release command.
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute(
        "UPDATE handoffs SET state = ?1 WHERE relay = 'slack' AND room = ?2 AND message = ?3",
        [state, GEN, ts.as_str()],
    )
    .unwrap();
    db.execute(
        "UPDATE positions SET held = NULL WHERE relay = 'slack' AND room = ?1",
        [GEN],
    )
    .unwrap();
    drop(db);
    hub.start();
    ready(&hub, &["slack"]);

    let redelivered = slack.push(event);
    slack.wait(WAIT, |f| {
        f.acks()
            .iter()
            .any(|(id, _)| id == &redelivered)
            .then_some(())
    });
    // The ack follows the arrival transaction, so no sleep is needed to check its queue effect.
    let s = status(&hub, "slack");
    assert_eq!(s["counts"]["queued"], 0, "{state} redelivery requeued: {s}");
    assert_eq!(
        s["counts"]["held"], 0,
        "{state} redelivery held the room: {s}"
    );
    let newer = slack.say(
        GEN,
        fake_slack::OWNER,
        &format!("<@{}> the next request", fake_slack::ACCOUNT),
        None,
    );
    slack.wait(WAIT, |f| slack_posts_in(f, GEN, &newer).pop());
    assert_eq!(requests(&hub, &format!("[slack {GEN}/{ts}]")).len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn slack_does_not_requeue_a_released_in_doubt_handoff() {
    slack_redelivery_after_release("in_doubt");
}

#[test]
fn slack_does_not_requeue_a_released_failed_handoff() {
    slack_redelivery_after_release("failed");
}

/// A held history response must not occupy the socket's three-second ack window. Live
/// messages commit immediately, but only rooms still catching up wait to reach the lead.
#[test]
fn slack_acks_during_catch_up_without_overtaking_history() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let seed = slack.say(DM, fake_slack::OWNER, "catch-up seed", None);
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &seed).pop());
    lead_idle(&hub);
    // The seed's queue row goes only after its hand-off finishes, which follows the posted answer.
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 0).then_some(())
    });
    assert!(hub.stop().success());

    // This message exists only in history when the next connection opens.
    let missed = slack.say(DM, fake_slack::OWNER, "catch-up older", None);
    let reads = slack.calls("conversations.history").len();
    let release_history = slack.hold_history();
    hub.start();
    slack.wait(WAIT, |f| {
        (f.calls("conversations.history").len() > reads).then_some(())
    });
    let live = slack.ts();
    let envelope = slack.push(json!({"type": "message", "channel": DM,
        "user": fake_slack::OWNER, "ts": live, "text": "catch-up live"}));
    let ack = slack.wait(WAIT, |f| {
        f.acks().into_iter().find(|(id, _)| id == &envelope)
    });
    assert!(ack.1 < Duration::from_secs(3), "late catch-up ack: {ack:?}");
    // The socket can acknowledge before the restarted lead has bound its transcript.
    hub.until(WAIT, || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    assert_eq!(
        requests(&hub, &format!("[slack {DM}/{live}]")),
        Vec::<String>::new()
    );
    assert_eq!(status(&hub, "slack")["counts"]["queued"], 1);

    // An unrelated room need not wait for the slow room's history.
    let other = slack.say("D0OTHER", fake_slack::OWNER, "independent room", None);
    slack.wait(WAIT, |f| slack_posts_in(f, "D0OTHER", &other).pop());
    assert_eq!(
        requests(&hub, &format!("[slack {DM}/{live}]")),
        Vec::<String>::new()
    );

    release_history.send(true).unwrap();
    hub.until(WAIT, || {
        (requests(&hub, &format!("[slack {DM}/{live}]")).len() == 1).then_some(())
    });
    delivered_once_in_order(&hub, DM, &[&seed, &missed, &live]);
    assert!(hub.stop().success());
}

/// A group DM and a private channel can both have G IDs. Recover only the positively classified
/// group DM, even after restarting when neither its cursor nor messages carry the live event type.
#[test]
fn slack_recovers_known_group_dms_but_not_private_channel_history() {
    const MPIM: &str = "G0MPIM";
    const PRIVATE: &str = "G0PRIVATE";
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let seed = slack.say_typed(MPIM, "mpim", fake_slack::OWNER, "group DM seed", None);
    slack.wait(WAIT, |f| slack_posts_in(f, MPIM, &seed).pop());
    // Give the private channel a top-level position as well, by an otherwise admissible mention.
    let mention = slack.say_typed(
        PRIVATE,
        "group",
        fake_slack::OWNER,
        &format!("<@{}> private channel seed", fake_slack::ACCOUNT),
        None,
    );
    slack.wait(WAIT, |f| slack_posts_in(f, PRIVATE, &mention).pop());
    slack_done(&slack, &[&seed, &mention]);
    lead_idle(&hub);
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 0).then_some(())
    });
    assert!(hub.stop().success());

    let missed = slack.say_typed(MPIM, "mpim", fake_slack::OWNER, "group DM missed", None);
    let stranger = slack.say_typed(MPIM, "mpim", "U0OTHER", "not allowlisted", None);
    let private_missed =
        slack.say_typed(PRIVATE, "group", fake_slack::OWNER, "private missed", None);
    let release_history = slack.hold_history();
    hub.start();
    slack.wait(WAIT, |f| {
        f.calls("conversations.history")
            .iter()
            .any(|s| s.query.contains(&format!("channel={MPIM}")))
            .then_some(())
    });
    let acks = slack.acks().len();
    // The live copy is also in the history response, and must not overtake the missed request.
    let live = slack.say_typed(MPIM, "mpim", fake_slack::OWNER, "group DM live", None);
    let stranger_live = slack.say_typed(MPIM, "mpim", "U0OTHER", "still not allowed", None);
    let private_live = slack.say_typed(PRIVATE, "group", fake_slack::OWNER, "private live", None);
    slack.wait(WAIT, |f| (f.acks().len() >= acks + 3).then_some(()));
    hub.until(WAIT, || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    assert_eq!(
        requests(&hub, &format!("[slack {MPIM}/{live}]")),
        Vec::<String>::new()
    );
    assert_eq!(status(&hub, "slack")["counts"]["queued"], 1);

    release_history.send(true).unwrap();
    slack_done(&slack, &[&missed, &live]);
    hub.until(WAIT, || {
        let s = status(&hub, "slack");
        (s["health"]["caught_up"] == true && s["counts"]["queued"] == 0).then_some(())
    });
    lead_idle(&hub);
    delivered_once_in_order(&hub, MPIM, &[&seed, &missed, &live]);
    assert!(
        slack
            .calls("conversations.history")
            .iter()
            .all(|s| s.query.contains(&format!("channel={MPIM}"))),
        "an MPIM flag must not classify other G conversations"
    );
    for dropped in [&stranger, &stranger_live, &private_missed, &private_live] {
        assert_eq!(
            requests(&hub, dropped),
            Vec::<String>::new(),
            "{dropped} reached the lead"
        );
        assert!(
            !slack
                .calls("reactions.add")
                .iter()
                .any(|s| s.body["timestamp"] == dropped.as_str()),
            "no seen mark for a dropped message"
        );
    }
    assert!(hub.stop().success());
}

/// A permanently unreadable C-channel thread must not fence the DMs read after it. Its
/// durable hold survives a restart without retrying that room or handing off its live messages.
#[test]
fn slack_catch_up_holds_an_unreadable_thread_and_recovers_later_dms() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let root = slack.say(
        GEN,
        fake_slack::OWNER,
        &format!("<@{}> remember this thread", fake_slack::ACCOUNT),
        None,
    );
    slack.wait(WAIT, |f| slack_posts_in(f, GEN, &root).pop());
    let seed = slack.say(DM, fake_slack::OWNER, "remember this DM", None);
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &seed).pop());
    lead_idle(&hub);
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 0).then_some(())
    });
    assert!(hub.stop().success());

    let missed = slack.say(DM, fake_slack::OWNER, "DM while disconnected", None);
    slack.fail_reads(GEN, "thread_not_found", None);
    hub.start();
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &missed).pop());
    hub.until(WAIT, || {
        let s = status(&hub, "slack");
        (s["health"]["caught_up"] == true && s["counts"]["held"] == 1).then_some(())
    });
    let reads: Vec<_> = slack
        .seen()
        .into_iter()
        .filter(|s| {
            matches!(
                s.method.as_str(),
                "conversations.replies" | "conversations.history"
            )
        })
        .collect();
    assert_eq!(reads[0].method, "conversations.replies");
    assert!(
        reads[0].query.contains(&format!("channel={GEN}")),
        "{reads:?}"
    );
    assert_eq!(requests(&hub, &format!("[slack {DM}/{missed}]")).len(), 1);

    let blocked = slack.say(GEN, fake_slack::OWNER, "held thread reply", Some(&root));
    let live = slack.say(DM, fake_slack::OWNER, "DM still live", None);
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &live).pop());
    assert_eq!(
        requests(&hub, &format!("[slack {GEN}:{root}/{blocked}]")),
        Vec::<String>::new()
    );
    // Only the held reply stays queued once the answered DM's hand-off finishes.
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 1).then_some(())
    });
    assert!(hub.stop().success());

    let failed_reads = slack
        .calls("conversations.replies")
        .iter()
        .filter(|s| s.query.contains(&format!("channel={GEN}")))
        .count();
    let next = slack.say(DM, fake_slack::OWNER, "DM across another restart", None);
    hub.start();
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &next).pop());
    assert_eq!(
        slack
            .calls("conversations.replies")
            .iter()
            .filter(|s| s.query.contains(&format!("channel={GEN}")))
            .count(),
        failed_reads
    );
    assert_eq!(status(&hub, "slack")["counts"]["held"], 1);
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 1).then_some(())
    });
    assert_eq!(
        requests(&hub, &format!("[slack {GEN}:{root}/{blocked}]")),
        Vec::<String>::new()
    );
    assert!(hub.stop().success());
}

/// A transient Slack error reconnects while retaining the live queue and its older cursor.
#[test]
fn slack_catch_up_reconnects_after_a_transient_failure() {
    let slack = FakeSlack::start();
    let mut hub = relay_hub(None, Some(&slack), "");
    hub.start();
    ready(&hub, &["slack"]);
    let seed = slack.say(DM, fake_slack::OWNER, "transient catch-up seed", None);
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &seed).pop());
    lead_idle(&hub);
    hub.until(WAIT, || {
        (status(&hub, "slack")["counts"]["queued"] == 0).then_some(())
    });
    assert!(hub.stop().success());

    let missed = slack.say(DM, fake_slack::OWNER, "older DM in history", None);
    let connections = slack.connections();
    let reads = slack.calls("conversations.history").len();
    slack.fail_reads(DM, "ratelimited", Some(1));
    let release_history = slack.hold_history();
    hub.start();
    slack.wait(WAIT, |f| {
        (f.calls("conversations.history").len() > reads).then_some(())
    });
    let live = slack.ts();
    let envelope = slack.push(json!({"type": "message", "channel": DM,
        "user": fake_slack::OWNER, "ts": live, "text": "live DM during failed catch-up"}));
    let ack = slack.wait(WAIT, |f| {
        f.acks().into_iter().find(|(id, _)| id == &envelope)
    });
    assert!(ack.1 < Duration::from_secs(3), "late catch-up ack: {ack:?}");
    assert_eq!(status(&hub, "slack")["counts"]["queued"], 1);
    release_history.send(true).unwrap();

    slack.wait(WAIT, |f| {
        (f.connections() >= connections + 2 && f.calls("conversations.history").len() >= reads + 2)
            .then_some(())
    });
    let history = slack.calls("conversations.history");
    assert_eq!(history[reads].query, history[reads + 1].query);
    hub.until(WAIT, || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    hub.until(WAIT, || {
        (requests(&hub, &format!("[slack {DM}/{live}]")).len() == 1).then_some(())
    });
    delivered_once_in_order(&hub, DM, &[&seed, &missed, &live]);
    assert_eq!(status(&hub, "slack")["counts"]["held"], 0);
    assert!(hub.stop().success());
}

/// Check 1, start-up: a webhook or a non-bot identity keeps intake off and nothing is polled.
#[test]
fn telegram_refuses_a_webhook_and_a_non_bot() {
    let tg = FakeTelegram::start();
    tg.set_webhook("https://example.invalid/hook");
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.start();
    let s = hub.until(WAIT, || {
        let s = status(&hub, "telegram");
        (s["health"]["state"] == "stopped").then_some(s)
    });
    assert!(
        s["health"]["reason"].as_str().unwrap().contains("webhook"),
        "{s}"
    );
    assert!(tg.calls("getUpdates").is_empty());
    assert!(tg.calls("setWebhook").is_empty() && tg.calls("deleteWebhook").is_empty());
    tg.set_webhook("");
    tg.set_not_bot();
    assert!(hub.cli(&["telegram", "reset"]).status.success());
    hub.until(WAIT, || {
        let s = status(&hub, "telegram");
        s["health"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("not belong to a bot"))
            .then_some(())
    });
    assert!(tg.calls("getUpdates").is_empty());
    assert!(hub.stop().success());
}

/// Check 1, polling: 409 shows unhealthy and polls again after 30 s; a 429 is waited out.
#[test]
fn telegram_conflicts_and_rate_limits_are_waited_out() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.start();
    ready(&hub, &["telegram"]);
    tg.script(409, json!({"ok": false, "error_code": 409, "description": "Conflict: terminated by other getUpdates request"}));
    let s = hub.until(WAIT, || {
        let s = status(&hub, "telegram");
        (s["health"]["state"] == "unhealthy").then_some(s)
    });
    assert!(
        s["health"]["reason"].as_str().unwrap().contains("409"),
        "{s}"
    );
    let polls = tg.wait(Duration::from_secs(45), |f| {
        let p = f.calls("getUpdates");
        let n = p.len();
        (n >= 2 && p[n - 1].at.duration_since(p[n - 2].at) >= Duration::from_secs(29)).then_some(p)
    });
    assert!(polls.len() >= 2);
    tg.script(429, json!({"ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": {"retry_after": 3}}));
    let before = tg.calls("getUpdates").len();
    hub.until(WAIT, || {
        let s = status(&hub, "telegram");
        s["health"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("rate limited"))
            .then_some(())
    });
    let polls = tg.wait(WAIT, |f| {
        let p = f.calls("getUpdates");
        (p.len() >= before + 2).then_some(p)
    });
    let gap = polls[before + 1].at.duration_since(polls[before].at);
    assert!(gap >= Duration::from_secs(3), "{gap:?}");
    tg.push(
        "message",
        FakeTelegram::message(12, FakeTelegram::dm(), 7, "still there?"),
    );
    tg.wait(WAIT, |f| tg_replies_to(f, 12).pop());
    assert!(hub.stop().success());
}

/// Check 1: a 429 longer than a minute is still waited out, never a stop.
#[test]
fn telegram_long_rate_limit_is_waited_out() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.start();
    ready(&hub, &["telegram"]);
    let before = tg.calls("getUpdates").len();
    tg.script(429, json!({"ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": {"retry_after": 62}}));
    let polls = tg.wait(Duration::from_secs(90), |f| {
        let p = f.calls("getUpdates");
        (p.len() >= before + 2).then_some(p)
    });
    let gap = polls[before + 1].at.duration_since(polls[before].at);
    assert!(gap >= Duration::from_secs(62), "{gap:?}");
    assert_ne!(status(&hub, "telegram")["health"]["state"], "stopped");
    assert!(hub.stop().success());
}

/// Check 1: a restart of intake (here `telegram reset`) stops the old poller before the next one
/// polls, so the bot never has two long polls open at once.
#[test]
fn a_restarted_telegram_intake_keeps_one_poller() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.start();
    ready(&hub, &["telegram"]);
    tg.wait(WAIT, |f| (!f.calls("getUpdates").is_empty()).then_some(()));
    assert!(hub.cli(&["telegram", "reset"]).status.success());
    tg.wait(WAIT, |f| {
        let again = f.calls("getMe").get(1)?.at;
        f.calls("getUpdates")
            .iter()
            .any(|p| p.at > again)
            .then_some(())
    });
    ready(&hub, &["telegram"]);
    assert_eq!(tg.peak_polling(), 1);
    tg.push(
        "message",
        FakeTelegram::message(21, FakeTelegram::dm(), 7, "after the restart"),
    );
    tg.wait(WAIT, |f| tg_replies_to(f, 21).pop());
    assert_eq!(tg.peak_polling(), 1);
    assert!(hub.stop().success());
}

#[test]
fn telegram_rollover_recovers_a_final_reply_from_the_retired_conversation() {
    use std::io::{Seek as _, SeekFrom, Write as _};

    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    let message = "archive this reply";
    hub.fixture("omp", "hold", Some(message));
    hub.start();
    ready(&hub, &["telegram"]);
    let old = hub.json(&["chat", "status", "--json"]);
    let file = old["session"]["session_file"].as_str().unwrap();
    tg.push(
        "message",
        FakeTelegram::message(21, FakeTelegram::dm(), 7, message),
    );
    let line = hub.until(WAIT, || {
        std::fs::read_to_string(file)
            .ok()?
            .lines()
            .find(|line| line.contains(message))
            .map(String::from)
    });
    hub.until(WAIT, || {
        let db = rusqlite::Connection::open(hub.state().join("cataly.db")).ok()?;
        db.query_row(
            "SELECT state FROM handoffs WHERE relay = 'telegram' AND message = '21'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|state| state == "delivered")
    });
    assert!(hub.stop().success());
    hub.fixture("omp", "hold", None);
    let bytes = std::fs::read_to_string(file).unwrap();
    let mut transcript = std::fs::File::create(file).unwrap();
    writeln!(transcript, "{}", bytes.lines().next().unwrap()).unwrap();
    transcript
        .seek(SeekFrom::Start(64 * 1024 * 1024 + 1))
        .unwrap();
    writeln!(transcript, "\n{line}").unwrap();
    writeln!(transcript, "{}", json!({
        "type": "message",
        "message": { "role": "assistant", "content": "reply from the retired transcript", "stopReason": "stop" }
    })).unwrap();
    drop(transcript);

    hub.start();
    ready(&hub, &["telegram"]);
    assert_ne!(
        hub.json(&["chat", "status", "--json"])["session"]["session_file"],
        file
    );
    let reply = tg.wait(WAIT, |f| tg_replies_to(f, 21).pop());
    assert_eq!(reply.body["text"], "reply from the retired transcript");
    tg.push(
        "message",
        FakeTelegram::message(22, FakeTelegram::dm(), 7, "after the change"),
    );
    let reply = tg.wait(WAIT, |f| tg_replies_to(f, 22).pop());
    assert_eq!(reply.body["text"], "the answer");
    assert_eq!(tg_replies_to(&tg, 21).len(), 1);
    assert!(hub.stop().success());
}

/// A failed arrival must stop the batch, not acknowledge it or any later update to Telegram.
fn telegram_retries_unsaved_updates(full: bool) {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    // Create the store, then set up the failure before any update can be polled.
    hub.start();
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(WAIT).unwrap();
    if full {
        // Account for a full queue without allocating 256 MiB; a held room cannot drain it.
        // The full admission sets catch_up after checking the size. Free the fixture in that
        // same hub-writer transaction, so this attempt still fails but the retry can succeed.
        db.execute_batch(
            "INSERT INTO positions (relay, room, position, held, updated_ms) \
             VALUES ('telegram', 'full', 0, 'test', 0); \
             INSERT INTO arrival_queue \
             (relay, room, message, seq, position_at, raw, bytes, created_ms) \
             VALUES ('telegram', 'full', '1', 1, 0, '{}', 268435456, 0); \
             CREATE TRIGGER free_telegram_queue AFTER INSERT ON relay_flags \
             WHEN NEW.relay = 'telegram' AND NEW.flag = 'catch_up' \
             BEGIN DELETE FROM arrival_queue WHERE relay = 'telegram' AND room = 'full'; END;",
        )
        .unwrap();
    } else {
        // Only arrival writes fail: the broken poller can still save its advanced offset.
        // The preceding policy drop starts a 30 s failure window, shorter than the 60 s retry.
        // Leave the trigger installed; no outside writer is needed to recover.
        db.execute_batch(
            "CREATE TRIGGER fail_telegram_arrival BEFORE INSERT ON arrival_queue \
             WHEN NEW.relay = 'telegram' AND NEW.message = '12' \
             AND CAST(strftime('%s', 'now') AS INTEGER) * 1000 < \
                 (SELECT updated_ms + 30000 FROM relay_state WHERE relay = 'telegram') \
             BEGIN SELECT RAISE(ABORT, 'test arrival write failure'); END;",
        )
        .unwrap();
    }
    // The hub owns all writes while running; enforce read-only assertions on this connection.
    db.execute_batch("PRAGMA query_only=ON;").unwrap();
    tg.push(
        "message",
        FakeTelegram::message(11, FakeTelegram::dm(), 8, "not the owner"),
    );
    let failed = tg.push(
        "message",
        FakeTelegram::message(12, FakeTelegram::dm(), 7, "retry this request"),
    );
    let later = tg.push(
        "message",
        FakeTelegram::message(13, FakeTelegram::dm(), 7, "keep this request behind it"),
    );
    let before = tg.calls("getUpdates").len();
    hub.start();
    let health = hub.until(WAIT, || {
        let health = status(&hub, "telegram");
        (health["health"]["state"] == "unhealthy" || tg.calls("getUpdates").len() >= before + 2)
            .then_some(health)
    });
    let state: String = db
        .query_row(
            "SELECT doc FROM relay_state WHERE relay = 'telegram'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let state: Value = serde_json::from_str(&state).unwrap();
    assert_eq!(
        state["offset"], failed,
        "only the policy drop may advance the offset"
    );
    assert_eq!(health["health"]["state"], "unhealthy");
    let admitted: i64 = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM arrival_queue WHERE relay = 'telegram' AND room = '7') \
             + (SELECT COUNT(*) FROM handoffs WHERE relay = 'telegram' AND room = '7')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        admitted, 0,
        "neither the failed update nor the rest of the batch was queued"
    );
    assert_eq!(state["guard"].as_array().unwrap().len(), 0);

    // Allow ample scheduling headroom beyond the poller's 60 s save retry.
    let polls = tg.wait(Duration::from_secs(180), |f| {
        let polls = f.calls("getUpdates");
        (polls.len() >= before + 2).then_some(polls)
    });
    assert_eq!(polls[before + 1].body["offset"], failed);
    assert!(polls[before + 1].at.duration_since(polls[before].at) >= Duration::from_secs(60));
    tg.wait(WAIT, |f| tg_replies_to(f, 12).pop());
    tg.wait(WAIT, |f| tg_replies_to(f, 13).pop());
    tg.wait(WAIT, |f| {
        f.calls("getUpdates")
            .into_iter()
            .find(|p| p.body["offset"] == later + 1)
    });
    assert_eq!(requests(&hub, "[telegram 7/12]").len(), 1);
    assert_eq!(requests(&hub, "[telegram 7/13]").len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn telegram_retries_unsaved_updates_when_queue_is_full() {
    telegram_retries_unsaved_updates(true);
}

#[test]
fn telegram_retries_unsaved_updates_after_store_error() {
    telegram_retries_unsaved_updates(false);
}

/// Check 1: the offset survives a restart and a replayed update is not handed off again.
#[test]
fn telegram_offset_and_replay_guard_hold_across_restarts() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.start();
    ready(&hub, &["telegram"]);
    let update = tg.push(
        "message",
        FakeTelegram::message(21, FakeTelegram::dm(), 7, "remember me"),
    );
    tg.wait(WAIT, |f| tg_replies_to(f, 21).pop());
    hub.until(WAIT, || {
        (status(&hub, "telegram")["counts"]["queued"] == 0).then_some(())
    });
    assert!(hub.stop().success());
    let polls_before = tg.calls("getUpdates").len();
    // Telegram sends the handled update again after the restart.
    tg.replay_from(update);
    hub.start();
    ready(&hub, &["telegram"]);
    let first = tg.wait(WAIT, |f| f.calls("getUpdates").get(polls_before).cloned());
    assert_eq!(first.body["offset"], update + 1, "the saved offset is sent");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(tg_replies_to(&tg, 21).len(), 1, "one answer only");
    assert_eq!(requests(&hub, "[telegram 7/21]").len(), 1);
    assert_eq!(
        tg.calls("setMessageReaction").len(),
        2,
        "one seen mark and one done mark, not again after the restart"
    );
    assert!(hub.stop().success());
}

/// Check 2: live-location edits are dropped, topic and General are told apart, and sends outside
/// the owner's DM and the configured group and topic are refused before any request. Job posts
/// reach Telegram and Slack destinations.
#[test]
fn telegram_scope_topics_and_destinations() {
    let tg = FakeTelegram::start();
    let slack = FakeSlack::start();
    let extra = format!(
        "[destinations.tgok]\nkind = \"telegram\"\nchat = \"7\"\n[destinations.tgbad]\nkind = \"telegram\"\nchat = \"999\"\n\
         [destinations.sl]\nkind = \"slack\"\nchannel = \"{team}/{GEN}\"\n{}",
        support::probe(
            "say",
            r#"["printf", "%s", "job says hi"]"#,
            "destinations = [\"tgok\", \"tgbad\", \"sl\"]\n"
        ),
        team = fake_slack::TEAM,
    );
    let mut hub = relay_hub(Some(&tg), Some(&slack), &extra);
    hub.start();
    ready(&hub, &["telegram", "slack"]);
    // The job's event: the DM and Slack get it; chat 999 never sees a request.
    let post = tg.wait(WAIT, |f| {
        f.calls("sendMessage").into_iter().find(|s| {
            s.body["chat_id"] == 7
                && s.body["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("job says hi")
        })
    });
    assert_eq!(post.body["parse_mode"], "HTML", "{:?}", post.body);
    slack.wait(WAIT, |f| {
        f.calls("chat.postMessage").into_iter().find(|s| {
            s.body["channel"] == GEN
                && s.body["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("job says hi")
        })
    });
    let mut live = FakeTelegram::message(31, FakeTelegram::dm(), 7, "");
    live.as_object_mut().unwrap().remove("text");
    live["location"] = json!({"latitude": 1.0, "longitude": 2.0, "live_period": 60});
    live["edit_date"] = json!(1);
    tg.push("edited_message", live);
    // General in a forum (no topic mark) is not the configured topic 5.
    tg.push(
        "message",
        FakeTelegram::message(32, FakeTelegram::forum(), 7, "in general"),
    );
    let mut topic = FakeTelegram::message(33, FakeTelegram::forum(), 7, "in the topic");
    topic["is_topic_message"] = json!(true);
    topic["message_thread_id"] = json!(5);
    tg.push("message", topic);
    let answer = tg.wait(WAIT, |f| tg_replies_to(f, 33).pop());
    assert_eq!(answer.body["chat_id"], -100);
    assert_eq!(answer.body["message_thread_id"], 5);
    std::thread::sleep(Duration::from_secs(2));
    assert!(tg_replies_to(&tg, 31).is_empty() && tg_replies_to(&tg, 32).is_empty());
    assert_eq!(requests(&hub, "[telegram 7/31"), Vec::<String>::new());
    assert_eq!(requests(&hub, "/32]"), Vec::<String>::new());
    assert_eq!(requests(&hub, "[telegram -100:5/33]").len(), 1);
    assert!(
        tg.calls("sendMessage")
            .iter()
            .all(|s| s.body["chat_id"] != 999)
    );
    assert!(hub.stop().success());
}

/// Telegram and Slack are built in and off unless configured (plan §4): with their sections but no
/// owner, both report `off` and the hub makes no Bot API or Slack call; naming the owners and
/// reloading the config turns both on without a restart.
#[test]
fn relays_without_an_owner_stay_off_until_a_reload_names_one() {
    let tg = FakeTelegram::start();
    let slack = FakeSlack::start();
    let mut hub = relay_hub(Some(&tg), Some(&slack), "");
    let on = std::fs::read_to_string(hub.config_path()).unwrap();
    let off: String = on
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("owner = "))
        .collect();
    assert_ne!(off, on);
    hub.write_config(&off);
    hub.start();
    for relay in ["telegram", "slack"] {
        let health = hub.until(WAIT, || {
            let h = status(&hub, relay)["health"].clone();
            (h["state"] == "off").then_some(h)
        });
        assert_eq!(
            health["reason"],
            format!("set [{relay}] owner to start intake")
        );
    }
    lead_idle(&hub);
    assert!(tg.seen().is_empty(), "no Telegram call: {:?}", tg.seen());
    assert!(slack.seen().is_empty(), "no Slack call: {:?}", slack.seen());
    assert_eq!(slack.connections(), 0);

    hub.write_config(&on);
    assert!(hub.cli(&["config", "reload"]).status.success());
    ready(&hub, &["telegram", "slack"]);
    assert!(!tg.calls("getMe").is_empty());
    assert!(slack.connections() > 0);
    assert!(hub.stop().success());
}

/// Check 4: a stalled relay never delays another relay's intake.
#[test]
fn a_hung_relay_never_delays_another() {
    let tg = FakeTelegram::start();
    let slack = FakeSlack::start();
    let mut hub = relay_hub(Some(&tg), Some(&slack), "");
    hub.start();
    ready(&hub, &["telegram", "slack"]);
    // Slack's Web API hangs (its socket stays up): Telegram carries on.
    slack.set_hang(true);
    let at = Instant::now();
    tg.push(
        "message",
        FakeTelegram::message(41, FakeTelegram::dm(), 7, "are you there?"),
    );
    tg.wait(WAIT, |f| tg_replies_to(f, 41).pop());
    let tg_took = at.elapsed();
    slack.set_hang(false);
    // Telegram's next poll and every call after it hang: Slack carries on.
    tg.set_hang(true);
    let at = Instant::now();
    let ts = slack.say(DM, fake_slack::OWNER, "and you?", None);
    slack.wait(WAIT, |f| slack_posts_in(f, DM, &ts).pop());
    let slack_took = at.elapsed();
    eprintln!("measure hung-peer answer: telegram {tg_took:?}, slack {slack_took:?}");
    assert!(tg_took < Duration::from_secs(10), "{tg_took:?}");
    assert!(slack_took < Duration::from_secs(10), "{slack_took:?}");
    assert!(
        slack
            .acks()
            .iter()
            .all(|(_, d)| *d < Duration::from_secs(3))
    );
    tg.set_hang(false);
    assert!(hub.stop().success());
}

/// Telegram enforces no nonce, so an `answer` whose send ended uncertain is never posted again: not
/// by a handling round and not by the same call; the lead is told to check the room. This holds
/// for the first answer and for a follow-up alike.
#[test]
fn an_uncertain_telegram_answer_is_never_posted_again() {
    let tg = FakeTelegram::start();
    let mut hub = relay_hub(Some(&tg), None, "");
    hub.tool_answers();
    hub.start();
    ready(&hub, &["telegram"]);
    tg.push(
        "message",
        FakeTelegram::message(21, FakeTelegram::dm(), 7, "tool answers"),
    );
    hub.until(WAIT, || {
        (requests(&hub, "[telegram 7/21]").len() == 1).then_some(())
    });
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let sends = || tg.calls("sendMessage").len();
    let call = |text: &str| json!({ "op": "answer", "message": "telegram:7/21", "text": text });
    // The first answer's send is lost on the way.
    tg.script_send(500);
    let (said, error) = lead.tool(&call("first"));
    assert!(error && said.contains("may not have been posted"), "{said}");
    assert_eq!(sends(), 1);
    let (said, error) = lead.tool(&call("first"));
    assert!(error && said.contains("check the room"), "{said}");
    // A follow-up goes out; then one whose send is lost, asked again.
    let (said, error) = lead.tool(&call("second"));
    assert!(!error && said.contains("follow-up"), "{said}");
    assert_eq!(sends(), 2);
    // That follow-up answered the request let go after the uncertain first answer: its owed reply
    // is settled, not left open.
    let s = status(&hub, "telegram");
    assert_eq!(s["counts"]["owed_open"], 0, "{s}");
    assert_eq!(s["counts"]["owed_settled"], 1, "{s}");
    tg.script_send(500);
    let (said, error) = lead.tool(&call("third"));
    assert!(error && said.contains("check the room"), "{said}");
    let (said, error) = lead.tool(&call("third"));
    assert!(error && said.contains("check the room"), "{said}");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(sends(), 3, "nothing sent again");
    assert!(hub.stop().success());
}
