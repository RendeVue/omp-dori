use super::*;

fn threaded_hub(fake: &FakeDiscord) -> TestHub {
    fake.channel(CH, 0, None);
    let hub = workspace_hub(None);
    let config = fs::read_to_string(hub.config_path()).unwrap().replace(
        "[lanes]\n",
        &format!(
            "[lanes]\ncwd = \"{}\"\n",
            hub.root.join("missing").display()
        ),
    );
    let token = hub.private_file("token", "fake-token");
    hub.write_config(&format!(
        "{config}\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{}",
        hub.root.join("home").display(),
        fake.config(&token, OWNER, &[CH]),
    ));
    hub
}

fn admit_owner_request(fake: &FakeDiscord, hub: &TestHub, message: u64, text: &str) {
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    fake.say(FakeDiscord::message(CH, message, OWNER, text));
    let prompts = hub.root.join("bin/omp-data/prompts");
    hub.until(WAIT, || {
        fs::read_to_string(&prompts)
            .is_ok_and(|log| log.contains(text))
            .then_some(())
    });
}

fn assert_post_was_recorded(db: &rusqlite::Connection, key: &str) {
    let posted: Option<i64> = db
        .query_row(
            "SELECT json_extract(record, '$.watch.thread_post_ms') FROM lanes WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        posted.is_some(),
        "confirmed kickoff was not recorded for {key}"
    );
}

fn retry_after_owner_message_retention(
    hub: &TestHub,
    bridge: &mut Bridge,
    session: &Value,
    input: Value,
    worker_lanes: &Path,
    message: u64,
) {
    let root = worker_lanes.parent().unwrap();
    let blocked = root.join("settings");
    fs::write(&blocked, "fixture temporarily blocks the worker overlay").unwrap();
    let (text, error) = lead_tool(bridge, session, "admitted", input.clone());
    assert!(error && text.contains("retry the original open"), "{text}");
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM owed_replies WHERE relay = 'discord' AND room = ?1 AND message = ?2",
            [CH, &message.to_string()]
        )
        .unwrap(),
        1
    );
    fs::rename(blocked, root.join("retained-settings")).unwrap();
    let (text, error) = lead_tool(bridge, session, "original", input);
    assert!(!error && text.contains("started"), "{text}");
}

#[test]
fn a_failed_lead_open_keeps_its_original_thread_kickoff_and_owner_admission() {
    let fake = FakeDiscord::start();
    let mut hub = threaded_hub(&fake);
    let worker = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &worker, "dev@box", &[]);
    start(&mut hub);
    let (mut bridge, meta) = lead_bridge(&hub);
    let message = 800_000_000_000_000_103;
    let citation = format!("discord:{CH}/{message}");
    admit_owner_request(&fake, &hub, message, "Open a lane on box.");
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let input = from_schema(
        &meta,
        "cataly",
        &[
            ("op", json!("work.open")),
            ("key", json!("via-lead")),
            ("title", json!("Work without Git")),
            ("request", json!("Work.")),
            ("worker", json!("box")),
            ("workspace", json!("empty")),
            ("checks", json!([{ "kind": "command", "argv": ["true"] }])),
            ("thread_from", json!(citation)),
            ("kickoff", json!("Starting the requested check on box.")),
            ("message", json!(citation)),
        ],
    );

    let mut invalid = input.clone();
    invalid["thread_from"] = json!("invalid route");
    let (text, error) = lead_tool(&mut bridge, &meta["session"], "invalid-route", invalid);
    assert!(
        error && text.contains("thread_from must be discord"),
        "{text}"
    );
    assert!(!worker_lanes(&worker, &hub_id).join("via-lead").exists());

    let used = format!("lane.open:via-lead:{citation}");
    db.execute(
        "INSERT INTO once_ids (target, identity, at_ms) VALUES ('#owner', ?1, 1000 * unixepoch())",
        [&used],
    )
    .unwrap();
    let (text, error) = lead_tool(&mut bridge, &meta["session"], "used-word", input.clone());
    assert!(error && text.contains("already used"), "{text}");
    assert!(!worker_lanes(&worker, &hub_id).join("via-lead").exists());
    assert!(fake.calls("POST", "/threads").is_empty());
    db.execute(
        "DELETE FROM once_ids WHERE target = '#owner' AND identity = ?1",
        [&used],
    )
    .unwrap();

    db.execute_batch(
        "CREATE TRIGGER fail_owner_spend BEFORE INSERT ON once_ids WHEN NEW.target = '#owner' \
         BEGIN SELECT RAISE(ABORT, 'fixture rejected owner admission'); END;",
    )
    .unwrap();

    let (text, error) = lead_tool(&mut bridge, &meta["session"], "first", input.clone());
    assert!(
        error && text.contains("fixture rejected owner admission"),
        "{text}"
    );
    assert!(record(&hub, "via-lead").is_null());
    db.execute_batch("DROP TRIGGER fail_owner_spend").unwrap();
    for (call, changed) in [
        ("different-route", vec!["thread_from", "kickoff"]),
        ("different-kickoff", vec!["kickoff"]),
    ] {
        let mut different = input.clone();
        for field in changed {
            different.as_object_mut().unwrap().remove(field);
        }
        let (text, error) = lead_tool(&mut bridge, &meta["session"], call, different);
        assert!(error && text.contains("pending empty workspace"), "{text}");
    }

    retry_after_owner_message_retention(
        &hub,
        &mut bridge,
        &meta["session"],
        input,
        &worker_lanes(&worker, &hub_id),
        message,
    );
    let rec = running(&hub, "via-lead");
    workspace_dir(&rec, &worker_lanes(&worker, &hub_id), "via-lead");
    assert_eq!(rec["thread"], json!(format!("discord:{message}")));
    let thread = fake.bot_messages(&message.to_string());
    let is_kickoff = |m: &Value| m["content"] == "Starting the requested check on box.";
    assert!(thread.first().is_some_and(is_kickoff), "{thread:?}");
    let posted = thread.iter().filter(|m| is_kickoff(m)).count();
    assert_eq!(posted, 1, "the repaired start sends exactly one kickoff");
    assert_post_was_recorded(&db, "via-lead");
    assert!(hub.stop().success());
}

#[test]
fn cancelling_an_offline_threaded_workspace_releases_its_unallocated_key() {
    let fake = FakeDiscord::start();
    let mut hub = threaded_hub(&fake);
    let worker = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &worker, "dev@box", &[]);
    hub.fixture("ssh", "down", Some(""));
    start(&mut hub);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let message = 800_000_000_000_000_104;
    fake.say(FakeDiscord::message(
        CH,
        message,
        OWNER,
        "Open a workspace later.",
    ));
    let key = "cancel-offline";
    let mut input = open_input(key);
    input["request_id"] = json!("cancelled-open");
    input["thread_from"] = json!(format!("discord:{CH}/{message}"));
    let queued = lane(&hub, "open", &input).unwrap();
    assert!(
        queued["outcome"].as_str().unwrap().starts_with("queued:"),
        "{queued}"
    );
    lane(&hub, "cancel", &json!({ "key": key })).unwrap();
    let reply = lane(&hub, "open", &input).unwrap();
    assert_eq!(reply["outcome"], "cancelled", "{reply}");

    input["request_id"] = json!("corrected-open");
    input["request"] = json!("Use the corrected request.");
    let corrected = lane(&hub, "open", &input).unwrap();
    assert!(
        corrected["outcome"]
            .as_str()
            .unwrap()
            .starts_with("queued:"),
        "{corrected}"
    );
    assert_eq!(fake.calls("POST", "/threads").len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn a_repaired_threaded_workspace_keeps_kickoff_first_and_reports_its_model() {
    let fake = FakeDiscord::start();
    let mut hub = threaded_hub(&fake);
    let worker = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &worker, "dev@box", &[]);
    let lanes = worker_lanes(&worker, &hub_id);
    let root = lanes.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .unwrap();
    let blocked = root.join("settings");
    fs::write(&blocked, "fixture blocks a fresh start").unwrap();
    start(&mut hub);
    let message = 800_000_000_000_000_105;
    let thread_id = message.to_string();
    admit_owner_request(&fake, &hub, message, "Open a lane and check the model.");
    let key = "held-model";
    let mut input = open_input(key);
    input["thread_from"] = json!(format!("discord:{CH}/{message}"));
    input["kickoff"] = json!("I opened the requested worker lane.");
    let why = lane(&hub, "open", &input).unwrap_err();
    assert!(why.contains("retry the original open"), "{why}");
    assert_eq!(fake.bot_messages(&thread_id), Vec::<Value>::new());
    fs::rename(&blocked, root.join("retained-settings")).unwrap();
    let worker_data = worker.root.join("bin/omp-data");
    fs::write(worker_data.join("model"), "fake/other\n").unwrap();
    let worker_reply = json!("The worker completed its first turn.");
    fs::write(worker_data.join("answer.json"), worker_reply.to_string()).unwrap();

    let result = lane(&hub, "open", &input).unwrap();
    // A headless session on another model keeps working; the check is reported (O11).
    assert_eq!(result["outcome"], "started", "{result}");
    assert!(
        result["worker"]
            .as_str()
            .unwrap()
            .contains("empty workspace"),
        "{result}"
    );
    // The worker's first reply can arrive before or after the open call returns.
    let thread = hub.until(WAIT, || {
        let thread = fake.bot_messages(&thread_id);
        thread
            .iter()
            .any(|m| m["content"] == worker_reply)
            .then_some(thread)
    });
    assert_eq!(thread.len(), 2, "{thread:?}");
    assert_eq!(thread[0]["content"], input["kickoff"], "{thread:?}");
    assert_eq!(thread[1]["content"], worker_reply, "{thread:?}");
    let rec = hub.until(WAIT, || {
        let rec = record(&hub, key);
        rec["model_check"].is_string().then_some(rec)
    });
    assert_eq!(rec["state"], "running", "{rec}");
    assert!(rec["session_id"].is_string(), "{rec}");
    assert!(hub.stop().success());
}
