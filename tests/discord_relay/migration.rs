use serde_json::json;

use super::{
    BOT, CH, FakeDiscord, LeadBridge, OWNER, TestHub, WAIT, ask_tool_lead, button, lane_in_thread,
    lead_idle, now_id, question, ready, session_file, status, tool_hub,
};

/// The first post-upgrade run hands the requests a 0.2.10 lead left open to Cataly once, with its
/// restart notice, and ignores the archived question ledger. Recovery reports live counts, a reply
/// to an old question is an ordinary lane message, and a new OMP ask works.
#[test]
fn restart_hands_open_requests_over_once_and_omp_ask_still_answers() {
    let fake = FakeDiscord::start();
    let mut hub = tool_hub(&fake, &["ask"]);
    let work = hub.root.join("work");
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let config = format!(
        "[hub]\nlanguage = \"en\"\n{config}[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        work.display()
    );
    hub.write_config(&config);
    hub.start();
    ready(&hub);
    let thread = lane_in_thread(&hub, &fake, 800_000_000_000_000_501, &work);
    let lanes = hub.json(&["status", "work", "--json"]);
    let lane_file = lanes[0]["session_file"].as_str().unwrap();
    let answered = ask_tool_lead(&hub, &fake, 800_000_000_000_000_530, "please finish this");
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (said, error) = lead.tool(&json!({
        "op": "answer", "message": format!("discord:{CH}/{answered}"), "text": "finished"
    }));
    assert!(!error && said.contains("posted as its reply"), "{said}");
    drop(lead);
    ask_tool_lead(&hub, &fake, 800_000_000_000_000_531, "open message body");
    lead_idle(&hub);
    hub.until(WAIT, || {
        let counts = &status(&hub)["counts"];
        (counts["owed_open"] == 1 && counts["owed_settled"] == 1).then_some(())
    });
    let lead_file = session_file(&hub);
    hub.until(WAIT, || (recovery_count(&hub) == 1).then_some(()));
    assert!(hub.stop().success());

    let (db, old_card) = archive_legacy(&hub, &fake, &thread);

    let prompts = hub.root.join("bin/omp-data/prompts");
    let past = std::fs::read_to_string(&prompts).unwrap();
    // New turns can automatically post; the pending pre-restart message must still be counted.
    hub.write_config(&config.replace("answers = \"tool\"", "answers = \"final\""));
    hub.start();
    ready(&hub);
    assert_eq!(session_file(&hub), lead_file);
    let notice = "Restarted: 1 work sessions resumed, 1 messages awaiting replies";
    let resumed = hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "hub.resumed" && e["text"] == notice)
    });
    assert_eq!(resumed["urgent"], false, "{resumed}");
    let handed = resumed["body"].as_str().unwrap_or_default();
    assert!(handed.contains("Wait for the owner to ask"), "{resumed}");
    for request in ["#1 archived request body", "#2 second archived request"] {
        assert!(handed.contains(request), "{resumed}");
    }
    assert_eq!(recovery_count(&hub), 2);
    let preview = format!("[event] {notice}");
    let queued = super::startup_note(&hub);
    assert_eq!(queued["wakes"], false, "{queued}");
    assert_eq!(
        std::fs::read_to_string(&prompts).unwrap(),
        past,
        "startup does not prompt OMP"
    );

    fake.press(OWNER, &thread, old_card, "cy:aa710b32:0");
    let refused = fake.wait(WAIT, |f| f.calls("POST", "/callback").into_iter().next());
    assert_eq!(refused.body["type"], 4, "{refused:?}");
    let marker = "ordinary reply in the work thread";
    let mut reply = FakeDiscord::message(&thread, now_id(), OWNER, marker);
    reply["message_reference"] = json!({"message_id": old_card, "channel_id": thread});
    fake.say(reply);
    hub.until(WAIT, || {
        std::fs::read_to_string(lane_file)
            .ok()?
            .contains(marker)
            .then_some(())
    });

    let source = now_id();
    fake.say(FakeDiscord::message(CH, source, OWNER, "please ASK me"));
    let card = question(&fake);
    fake.press(OWNER, CH, card["id"].as_str().unwrap(), &button(&card, 0));
    let reference = source.to_string();
    fake.wait(WAIT, |f| {
        f.bot_messages(CH).into_iter().find(|m| {
            m["message_reference"]["message_id"] == reference && m["content"] == "picked Red"
        })
    });
    let text = std::fs::read_to_string(lead_file).unwrap();
    assert!(text.contains(&preview));
    assert!(
        text.contains("#1 archived request body"),
        "open requests not handed over"
    );
    for retired in [marker, "Archived question", "[recap]"] {
        assert!(
            !text.contains(retired),
            "legacy content reached the lead: {retired}"
        );
    }
    assert_eq!(recovery_count(&hub), 2, "one notice per start");
    assert!(hub.stop().success());
    assert_archived(&db);
    assert_no_second_handover(&mut hub);
}

/// The list goes once: the next start's notice carries no requests.
fn assert_no_second_handover(hub: &mut TestHub) {
    hub.start();
    ready(hub);
    let again = hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .filter(|e| e["kind"] == "hub.resumed")
            .nth(2)
    });
    assert!(again["body"].is_null(), "{again}");
    assert!(hub.stop().success());
}

fn recovery_count(hub: &TestHub) -> usize {
    hub.events()
        .into_iter()
        .filter(|e| e["kind"] == "hub.resumed")
        .count()
}

fn archive_legacy(
    hub: &TestHub,
    fake: &FakeDiscord,
    thread: &str,
) -> (rusqlite::Connection, &'static str) {
    let card = "800000000000000510";
    let mut message = FakeDiscord::message(thread, card.parse().unwrap(), BOT, "Archived question");
    message["components"] = json!([{"type": 1, "components": [
        {"type": 2, "style": 2, "label": "A", "custom_id": "cy:aa710b32:0"}
    ]}]);
    fake.put(message);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute_batch(
        "INSERT INTO requests (id, title, source, created_ms, updated_ms) VALUES
            (1, 'archived request body', 'discord:600000000000000001/800000000000000520', 1, 1),
            (2, 'second archived request', 'discord:600000000000000001/800000000000000521', 1, 1);
         INSERT INTO job_memory (job, subject, condition, dry, value, updated_ms) VALUES
            ('@onboarding', 'consent', 'answer', 0, 'no', 1),
            ('@onboarding', 'phase', 'value', 0, 'done', 1);",
    )
    .unwrap();
    db.execute(
        r#"INSERT INTO questions (id, text, source, options, room, message, state, created_ms)
         VALUES ('aa710b32', 'Archived question', ?1, '["A","B"]', ?2, ?3, 'open', 1)"#,
        [
            format!("discord:{thread}/800000000000000509").as_str(),
            thread,
            card,
        ],
    )
    .unwrap();
    db.execute_batch("PRAGMA query_only=ON;").unwrap();
    (db, card)
}

fn assert_archived(db: &rusqlite::Connection) {
    let legacy: (i64, i64, i64, String, String) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM requests),
                (SELECT COUNT(*) FROM requests WHERE closed_ms IS NULL),
                (SELECT COUNT(*) FROM questions),
                (SELECT state FROM questions WHERE id = 'aa710b32'),
                (SELECT value FROM job_memory
                 WHERE job = '@onboarding' AND subject = 'consent' AND condition = 'answer')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!((legacy.0, legacy.1, legacy.2), (2, 2, 1));
    assert_eq!(legacy.3, "open");
    assert_eq!(legacy.4, "no");
}
