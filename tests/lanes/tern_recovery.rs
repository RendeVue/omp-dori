use super::*;
use std::os::unix::fs::DirBuilderExt as _;

const SESSION: &str = "0b6f2c1e-5a4d-4c3b-9a2e-1f0e9d8c7b6a";

fn bridge_block(hub: &TestHub, file: &Path, number: usize) -> std::thread::JoinHandle<()> {
    let block: Value = hub.until(WAIT, || {
        std::fs::read_to_string(data(hub).join("tui.jsonl"))
            .ok()?
            .lines()
            .nth(number)
            .and_then(|line| serde_json::from_str(line).ok())
    });
    let socket = hub.socket();
    let file = file.to_path_buf();
    std::thread::spawn(move || {
        let mut wire = UnixStream::connect(socket).unwrap();
        wire.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(wire.try_clone().unwrap());
        let mut sequence = 1;
        let hello = json!({"v":1,"id":sequence,"method":"bridge.hello", "params":{
            "ext":1,"token":block["token"],"session":SESSION,"file":file,
            "pid":block["pid"],"agent":"main","idle":true,"model":"fake/primary",
            "model_resolution_version":1
        }});
        writeln!(wire, "{hello}").unwrap();
        let mut status = "active";
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let response: Value = serde_json::from_str(&line).unwrap();
            let cmd = &response["item"]["cmd"];
            let Some(op) = cmd["op"].as_str() else {
                continue;
            };
            match op {
                "goal" => {
                    status = if cmd["action"] == "pause" {
                        "paused"
                    } else {
                        "active"
                    }
                }
                "deliver" => {
                    let mut transcript = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&file)
                        .unwrap();
                    let entry = json!({"type":"custom_message","customType":"cataly-delivery","content":cmd["text"],"display":true,"details":{"delivery":cmd["id"]}});
                    writeln!(transcript, "{entry}").unwrap();
                    if file.with_extension("owner-pause").exists() {
                        std::fs::remove_file(file.with_extension("owner-pause")).unwrap();
                        status = "paused";
                    }
                }
                "shutdown" => {
                    let killed = Command::new("kill")
                        .arg(block["pid"].to_string())
                        .output()
                        .unwrap();
                    assert!(killed.status.success(), "{killed:?}");
                }
                "state" | "model.resolve" | "interrupt" => {}
                other => panic!("unexpected command {other}: {cmd}"),
            }
            sequence += 1;
            let mut reply = json!({"v":1,"id":sequence,"method":"bridge.reply","params":{
                "n":cmd["n"],"idle":true,"session":SESSION,"file":file,
                "goal":{"status":status,"objective":"Work."}
            }});
            if op == "model.resolve" {
                // Stock OMP resolving `fake/primary`: no suffix, nothing requested.
                reply["params"]["model_resolution"] = json!({"version":1,"selector":cmd["selector"],
                    "provider":"fake","id":"primary","thinking":{"requested":null,"observed":"high"}});
            }
            writeln!(wire, "{reply}").unwrap();
            // A delivered wake starts a turn; the owner's pause in the terminal lands in it, and
            // the turn ends.
            if op == "deliver" {
                let mut event = |mut params: Value| {
                    sequence += 1;
                    params["session"] = json!(SESSION);
                    writeln!(
                        wire,
                        "{}",
                        json!({"v":1,"id":sequence,"method":"bridge.event","params":params})
                    )
                    .unwrap();
                };
                event(json!({"kind":"agent_start"}));
                if status == "paused" {
                    event(json!({"kind":"goal_updated","status":"paused","objective":"Work."}));
                }
                event(json!({"kind":"agent_end","will_continue":false}));
            }
            if op == "shutdown" {
                sequence += 1;
                writeln!(wire, "{}", json!({"v":1,"id":sequence,"method":"bridge.event","params":{"session":SESSION,"kind":"session_shutdown"}})).unwrap();
                return;
            }
        }
    })
}

fn open_terminal_lane(owner_paused: bool) -> (TestHub, PathBuf, std::thread::JoinHandle<()>) {
    let (mut hub, work) = lane_hub("");
    let tern = hub.install_fake("tern");
    hub.fixture("omp", "tui", Some(""));
    hub.fixture(
        "omp",
        "usage.json",
        Some(
            &json!({
                "generatedAt":1, "reports":[{"provider":"fake","limits":[{
                    "id":"fake:5h","label":"5h","scope":{"provider":"fake","windowId":"5h"},
                    "amount":{"used":1,"limit":100,"unit":"percent"}
                }]}],"accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}
            })
            .to_string(),
        ),
    );
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}\n[sessions]\nruntime = \"tern\"\ntern = \"{}\"\n",
        tern.display()
    ));
    start(&mut hub);
    let directory = std::fs::canonicalize(hub.state())
        .unwrap()
        .join("sessions/lanes/tern-lane");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let file = directory.join(format!("2026-11-25T10-00-00-000Z_{SESSION}.jsonl"));
    std::fs::write(&file, format!("{}\n", json!({"type":"session","version":3,"id":SESSION,"cwd":std::fs::canonicalize(work).unwrap()}))).unwrap();
    if owner_paused {
        std::fs::write(file.with_extension("owner-pause"), "").unwrap();
    }
    let params = json!({"op":"open","key":"tern-lane","title":"Tern lane","brief":"Work.","checks":[{"kind":"command","argv":["true"]}]});
    let mut opening = UnixStream::connect(hub.socket()).unwrap();
    opening.set_read_timeout(Some(WAIT)).unwrap();
    opening.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        opening,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":params})
    )
    .unwrap();
    let first = bridge_block(&hub, &file, 0);
    let mut line = String::new();
    BufReader::new(opening).read_line(&mut line).unwrap();
    let opened: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(opened["ok"]["outcome"], "started", "{opened}");
    let before = record(&hub, "tern-lane");
    assert_eq!(before["live"], true);
    assert_eq!(before["state"], "running");
    (hub, file, first)
}

#[test]
fn tern_lane_reconciles_its_exit_journal_after_block_shutdown() {
    let (mut hub, file, first) = open_terminal_lane(false);
    let before = record(&hub, "tern-lane");
    hub.stop();
    first.join().unwrap();
    // Simulate a crash after the runtime journal was saved but before the lane snapshot caught up.
    rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .execute("UPDATE lanes SET record=json_set(record, '$.startup_cleanup', 'unknown') WHERE key='tern-lane'", [])
        .unwrap();
    start(&mut hub);
    let second = bridge_block(&hub, &file, 1);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "tern-lane");
        (rec["live"] == true && rec["lost"].is_null()).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(after["run_id"], before["run_id"]);
    hub.stop();
    second.join().unwrap();
}

#[test]
fn terminal_pause_keeps_the_answer_until_stop_and_explicit_reopen() {
    let (mut hub, file, bridge) = open_terminal_lane(true);
    hub.until(WAIT, || {
        let status = hub.json(&["status", "work", "tern-lane", "--json"]);
        (status[0]["goal"] == "paused").then_some(())
    });
    lane(
        &hub,
        "send",
        &json!({"key":"tern-lane","text":"TERMINAL-ANSWER"}),
    )
    .unwrap();
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("TERMINAL-ANSWER")
    );
    let alert = hub.until(WAIT, || {
        events_of(&hub, "work.alert")
            .into_iter()
            .find(|event| event.to_string().contains("아직 받지 못하고"))
    });
    let detail = alert_detail(&hub, "아직 받지 못하고").unwrap();
    assert!(detail.contains("terminal"), "{alert} {detail}");
    lane(
        &hub,
        "stop",
        &json!({"key":"tern-lane","reason":"owner stopped waiting"}),
    )
    .unwrap();
    bridge.join().unwrap();
    assert_eq!(record(&hub, "tern-lane")["live"], false);
    let mut reopening = UnixStream::connect(hub.socket()).unwrap();
    reopening.set_read_timeout(Some(WAIT)).unwrap();
    reopening.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        reopening,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{"op":"reopen","key":"tern-lane"}})
    )
    .unwrap();
    let resumed = bridge_block(&hub, &file, 1);
    let mut line = String::new();
    BufReader::new(reopening).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert!(reply.get("ok").is_some(), "{reply}");
    hub.until(WAIT, || {
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("TERMINAL-ANSWER")
            .then_some(())
    });
    hub.stop();
    resumed.join().unwrap();
}
