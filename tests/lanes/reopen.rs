use super::recovery::db;
use super::*;

fn reopen_in_background(hub: &TestHub, key: &str, note: &str) -> UnixStream {
    let mut stream = UnixStream::connect(hub.socket()).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        stream,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{"op":"reopen","key":key,"note":note}})
    )
    .unwrap();
    stream
}

fn reopen_count(hub: &TestHub, key: &str) -> i64 {
    db(hub)
        .query_row(
            "SELECT count(*) FROM lane_history WHERE key=?1 AND note LIKE 'reopened with run %'",
            [key],
            |row| row.get(0),
        )
        .unwrap()
}

fn prompt_count(hub: &TestHub, note: &str) -> usize {
    std::fs::read_to_string(data(hub).join("prompts"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(note))
        .count()
}

#[test]
fn interrupted_reopen_finishes_one_run_goal_and_note_on_the_same_episode() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "reopen-stop", &json!({}));
    lane(&hub, "stop", &json!({"key":"reopen-stop","reason":"later"})).unwrap();
    let before = record(&hub, "reopen-stop");
    stall_resumes(&hub);
    let request = reopen_in_background(&hub, "reopen-stop", "DURABLE-REOPEN-NOTE");
    hub.until(WAIT, || {
        data(&hub).join("resume-started").exists().then_some(())
    });
    let episode: i64 = db(&hub)
        .query_row(
            "SELECT started_ms FROM startup_episodes WHERE target='lane:reopen-stop'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    hub.stop();
    drop(request);
    std::fs::rename(hub.root.join("bin/omp-real"), hub.root.join("bin/omp")).unwrap();
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "reopen-stop");
        (rec["state"] == "running" && prompt_count(&hub, "DURABLE-REOPEN-NOTE") == 1).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_ne!(after["run_id"], before["run_id"]);
    assert_eq!(goal(&hub, &after["session_id"]), "active");
    assert_eq!(reopen_count(&hub, "reopen-stop"), 1);
    let continued: i64 = db(&hub).query_row("SELECT count(*) FROM lane_history WHERE key='reopen-stop' AND note LIKE 'continued; goal %'", [], |row| row.get(0)).unwrap();
    assert_eq!(continued, 1);
    let final_episode: (i64, String) = hub.until(WAIT, || {
        let value: (i64, String) = db(&hub)
            .query_row(
                "SELECT started_ms,state FROM startup_episodes WHERE target='lane:reopen-stop'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (value.1 == "bound").then_some(value)
    });
    assert_eq!(final_episode.0, episode);
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "reopen-stop")["live"] == true).then_some(())
    });
    assert_eq!(record(&hub, "reopen-stop")["run_id"], after["run_id"]);
    assert_eq!(reopen_count(&hub, "reopen-stop"), 1);
    assert_eq!(prompt_count(&hub, "DURABLE-REOPEN-NOTE"), 1);
    hub.stop();
}

#[test]
fn an_in_doubt_reopen_note_is_never_resent_after_hub_stop() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "uncertain-note", &json!({}));
    lane(
        &hub,
        "stop",
        &json!({"key":"uncertain-note","reason":"later"}),
    )
    .unwrap();
    let before = record(&hub, "uncertain-note");
    let file = before["session_file"].as_str().unwrap();
    let contents = std::fs::read(file).unwrap();
    hub.fixture("omp", "noentry", Some(""));
    let request = reopen_in_background(&hub, "uncertain-note", "UNCERTAIN-REOPEN-NOTE");
    hub.until(WAIT, || {
        (prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE") == 1).then_some(())
    });
    let mut transcript = std::fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(transcript, "{{broken").unwrap();
    drop(transcript);
    hub.stop();
    drop(request);
    hub.fixture("omp", "noentry", None);
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "uncertain-note")["live"] == true).then_some(())
    });
    hub.until(WAIT, || {
        let count: i64 = db(&hub).query_row("SELECT count(*) FROM inbox WHERE target='uncertain-note' AND state='in_doubt' AND text LIKE '%UNCERTAIN-REOPEN-NOTE%'", [], |row| row.get(0)).unwrap();
        (count == 1).then_some(())
    });
    assert_eq!(
        record(&hub, "uncertain-note")["session_id"],
        before["session_id"]
    );
    assert_eq!(reopen_count(&hub, "uncertain-note"), 1);
    assert_eq!(prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE"), 1);
    let status = hub.json(&["status", "work", "uncertain-note", "--json"]);
    assert!(
        status[0]["delivery_doubt"]
            .as_str()
            .unwrap()
            .contains("in doubt"),
        "{status}"
    );
    hub.stop();
    std::fs::write(file, contents).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "uncertain-note")["live"] == true).then_some(())
    });
    assert_eq!(prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE"), 1);
    assert_eq!(reopen_count(&hub, "uncertain-note"), 1);
    hub.stop();
}

#[test]
fn a_legacy_owner_paused_lane_stays_down_after_restart() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "paused", &json!({}));
    let before = record(&hub, "paused");
    hub.stop();
    db(&hub).execute(
        "UPDATE lanes SET state='held', record=json_set(record, '$.state', 'held', '$.held_by', 'owner', '$.hold_reason', 'legacy owner pause') WHERE key='paused'",
        [],
    ).unwrap();
    let launches = std::fs::read(data(&hub).join("launch")).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let after = record(&hub, "paused");
    assert_eq!(after["live"], false);
    assert_eq!(after["state"], "held");
    assert_eq!(after["reason"], "legacy owner pause");
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(std::fs::read(data(&hub).join("launch")).unwrap(), launches);
    hub.stop();
}
