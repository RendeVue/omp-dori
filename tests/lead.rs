//! The lead through the real hub with the fake OMP in its rpc-ui mode (`tests/support/fake-omp`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::TestHub;

fn kill(pid: &Value) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Waits until the lead is live on a running process other than `not`.
fn live(hub: &TestHub, not: &Value) -> Value {
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        let pid = &v["session"]["pid"];
        (v["phase"] == "live" && pid.is_u64() && pid != not).then_some(v)
    })
}

/// [`live`], and taking input: OMP has reported its state since the start, so the start itself no
/// longer blocks the session. Reading `chat status` the moment the lead is live can still see that
/// first report missing, under load.
fn taking_input(hub: &TestHub, not: &Value) -> Value {
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        let pid = &v["session"]["pid"];
        (v["phase"] == "live"
            && pid.is_u64()
            && pid != not
            && v["session"]["input_blocked"] == false)
            .then_some(v)
    })
}

/// DESIGN 2.2 supervision for the lead: when its OMP exits by itself the hub resumes the same session
/// after 1 s, then 2 s; the owner is alerted at the first exit only and the lead gets one resume
/// note; `lead stop` cancels a planned restart.
#[test]
fn lead_restarts_on_its_session_after_omp_exits() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub.start();
    let first = live(&hub, &Value::Null);
    let session = first["session"]["session_id"].clone();
    let file = first["session"]["session_file"].clone();
    assert!(session.is_string(), "{first}");

    kill(&first["session"]["pid"]);
    let exited = Instant::now();
    let second = live(&hub, &first["session"]["pid"]);
    assert!(
        exited.elapsed() >= Duration::from_secs(1),
        "the first retry waits 1 s"
    );
    assert_eq!(second["session"]["session_id"], session, "{second}");
    assert_eq!(second["session"]["session_file"], file);

    kill(&second["session"]["pid"]);
    let exited = Instant::now();
    let third = live(&hub, &second["session"]["pid"]);
    assert!(
        exited.elapsed() >= Duration::from_secs(2),
        "the second retry waits 2 s"
    );
    assert_eq!(third["session"]["session_id"], session, "{third}");

    // Events are recorded after the phase they report turns live: wait for the third start's record.
    let resumed = |events: &[Value]| {
        events
            .iter()
            .filter(|e| {
                e["kind"] == "chat.started" && e["text"].as_str().unwrap().contains("resumed")
            })
            .count()
    };
    let events = hub.until(Duration::from_secs(10), || {
        let events = hub.events();
        (resumed(&events) == 2).then_some(events)
    });
    let stopped: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "session.stopped")
        .collect();
    assert_eq!(stopped.len(), 2, "{events:?}");
    assert_eq!(
        (stopped[0]["urgent"].clone(), stopped[1]["urgent"].clone()),
        (Value::Bool(true), Value::Bool(false)),
        "the owner is alerted once per series"
    );
    assert!(
        stopped[0]["text"]
            .as_str()
            .unwrap()
            .contains("restarting in 1 s")
    );
    assert!(
        stopped[1]["text"]
            .as_str()
            .unwrap()
            .contains("restarting in 2 s")
    );
    let inbox = hub.json(&["chat", "inbox", "--json"]);
    let notes: Vec<&Value> = inbox
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["preview"].as_str().unwrap().contains("resume note"))
        .collect();
    assert_eq!(notes.len(), 1, "the lead is told once: {inbox}");

    // A third exit plans a restart in 4 s; `lead stop` cancels it.
    kill(&third["session"]["pid"]);
    hub.until(Duration::from_secs(10), || {
        let v = hub.json(&["chat", "status", "--json"]);
        v["reason"]
            .as_str()
            .is_some_and(|r| r.contains("restarting in 4 s"))
            .then_some(())
    });
    let stopped = hub.json(&["chat", "stop", "--json"]);
    assert_eq!(stopped["reason"], "the automatic restart was cancelled");
    assert!(hub.stop().success());
    let pids = std::fs::read_to_string(hub.root.join("bin/omp-data/pids")).unwrap();
    // The probe, then three lead processes; nothing started after the cancel.
    assert_eq!(pids.lines().count(), 4, "{pids}");
}

/// The working folder a lead session's transcript header records, real.
fn recorded_folder(session: &Value) -> PathBuf {
    let file = session["session_file"].as_str().unwrap();
    let text = std::fs::read_to_string(file).unwrap();
    let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    std::fs::canonicalize(header["cwd"].as_str().unwrap()).unwrap()
}

/// Without `[cataly] cwd` a new lead works in Cataly's own folder in the home folder, made
/// owner-only, never in the home folder itself.
#[test]
fn a_new_lead_without_a_folder_set_works_in_its_own_folder() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[cataly]\nmodel = \"fake/primary\"\n",
        omp.display()
    ));
    hub.start();
    let v = live(&hub, &Value::Null);
    let folder = std::fs::canonicalize(hub.root.join("home/cataly-lead")).unwrap();
    assert_eq!(
        v["session"]["cwd"].as_str().map(PathBuf::from),
        Some(folder.clone()),
        "{v}"
    );
    assert_eq!(recorded_folder(&v["session"]), folder);
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(hub.stop().success());
}

/// An install whose lead started in the home folder (the earlier default) and sets no folder keeps
/// that conversation in the home folder and never makes Cataly's own; only a fresh conversation the
/// owner asks for starts there.
#[test]
fn a_lead_started_in_the_home_folder_resumes_there_and_only_a_fresh_one_moves() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    let home = std::fs::canonicalize(hub.root.join("home")).unwrap();
    let config = |cwd: &str| {
        format!(
            "[omp]\npath = \"{}\"\n[cataly]\nmodel = \"fake/primary\"\n{cwd}",
            omp.display()
        )
    };
    hub.write_config(&config(&format!("cwd = \"{}\"\n", home.display())));
    hub.start();
    let first = live(&hub, &Value::Null);
    assert_eq!(recorded_folder(&first["session"]), home);
    assert!(hub.stop().success());

    hub.write_config(&config(""));
    hub.start();
    let resumed = live(&hub, &Value::Null);
    for field in ["session_id", "session_file"] {
        assert_eq!(
            resumed["session"][field], first["session"][field],
            "{resumed}"
        );
    }
    assert_eq!(
        resumed["session"]["cwd"].as_str().map(PathBuf::from),
        Some(home.clone()),
        "{resumed}"
    );
    assert!(
        !hub.root.join("home/cataly-lead").exists(),
        "a resume makes no folder"
    );

    assert_eq!(hub.json(&["chat", "stop", "--json"])["phase"], "stopped");
    let started = hub.cli(&["chat", "start", "--fresh"]);
    assert!(started.status.success(), "{started:?}");
    let fresh = live(&hub, &Value::Null);
    assert_ne!(
        fresh["session"]["session_id"], first["session"]["session_id"],
        "{fresh}"
    );
    let folder = std::fs::canonicalize(hub.root.join("home/cataly-lead")).unwrap();
    assert_eq!(recorded_folder(&fresh["session"]), folder);
    assert!(hub.stop().success());
}

/// Closing stdout does not prove OMP is done persisting its transcript. After stdin closes it
/// still gets the normal graceful exit window before the lead resumes the conversation.
#[test]
fn lead_waits_for_omp_to_persist_after_stdout_closes() {
    let mut hub = sleepy_hub(&["close-output"], "1s", "idle_sleep = \"0s\"\n", "");
    hub.start();
    let first = taking_input(&hub, &Value::Null);
    assert!(hub.cli(&["chat", "send", "CLOSE_OUTPUT"]).status.success());

    let stopped = hub.until(Duration::from_secs(20), || {
        told(&hub, "session.stopped").into_iter().next()
    });
    assert!(
        stopped["text"].as_str().unwrap().contains("Code(0)"),
        "{stopped}"
    );
    let file = &first["session"]["session_file"];
    let transcript = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    assert_eq!(transcript.matches("saved after output closed").count(), 1);

    let resumed = taking_input(&hub, &first["session"]["pid"]);
    assert_eq!(
        resumed["session"]["session_id"],
        first["session"]["session_id"]
    );
    assert_eq!(&resumed["session"]["session_file"], file);
    assert!(hub.stop().success());
}

/// HOST req. 105: six child exits exhaust the restart budget. Both an orderly hub restart and a
/// hub crash keep the hold and its reason, even with autostart and a waiting owner message. Only
/// an explicit start clears it; subsequent hub starts may resume the same conversation again.
#[test]
fn a_restart_limit_hold_survives_hub_restarts_until_an_explicit_start() {
    let mut w = wrapped("autostart = true\nidle_sleep = \"0s\"\n", None);
    let first = original(&mut w);
    let id = first["session"]["session_id"].clone();
    let file = first["session"]["session_file"].clone();
    let mut current = first;
    for _ in 0..5 {
        kill(&current["session"]["pid"]);
        current = live(&w.hub, &current["session"]["pid"]);
        assert_eq!(current["session"]["session_id"], id, "{current}");
        assert_eq!(current["session"]["session_file"], file, "{current}");
    }
    kill(&current["session"]["pid"]);
    let before = held(&w.hub, 20);
    assert!(
        before["reason"]
            .as_str()
            .unwrap()
            .contains("more than 5 restarts within 10 minutes"),
        "{before}"
    );
    assert_eq!(w.starts("resume").len(), 5);
    assert!(
        w.hub
            .cli(&["chat", "send", "RESTART-HOLD"])
            .status
            .success()
    );

    for crash in [false, true] {
        if crash {
            w.hub.crash();
        } else {
            assert!(w.hub.stop().success());
        }
        w.hub.start();
        // Startup settlement is a barrier: no fixed sleep to guess when autostart ran.
        let resumed = w.hub.until(Duration::from_secs(20), || {
            let value = w.hub.json(&["status", "--json"])["resumed"].clone();
            value.is_object().then_some(value)
        });
        assert_eq!(resumed["lead_start"], "not_running", "{resumed}");
        let after = lead_view(&w.hub);
        assert_eq!(after["phase"], "held", "{after}");
        assert_eq!(after["reason"], before["reason"], "{after}");
        assert_eq!(after["waiting"], 1, "{after}");
        assert!(after["session"].is_null(), "{after}");
        assert_eq!(w.starts("fresh").len(), 1);
        assert_eq!(w.starts("resume").len(), 5, "no OMP spawned while held");
        assert_eq!(user_entries(&file, "RESTART-HOLD"), 0);
        // A stop request is not permission to restart a crash-looping lead.
        assert!(!w.hub.cli(&["chat", "stop"]).status.success());
    }

    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let started = live(&w.hub, &Value::Null);
    assert_eq!(started["session"]["session_id"], id, "{started}");
    assert_eq!(started["session"]["session_file"], file, "{started}");
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "RESTART-HOLD") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    w.hub.start();
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert_eq!(resumed["session"]["session_file"], file, "{resumed}");
    assert_eq!(w.starts("resume").len(), 7, "the hold was durably cleared");
    assert_eq!(user_entries(&file, "RESTART-HOLD"), 1);
    assert_eq!(session_files(&file), 1);
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// From PR #299 (Momentum96): a resume that never gets ready (`slow-resume` reads input until it
/// closes) fails at the 60 s startup deadline; after proven cleanup it is retried on the same
/// transcript and the waiting message is delivered once.
#[test]
fn hub_restart_recovers_from_a_lead_ready_timeout_on_the_same_transcript() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "turns", Some(""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub.start();
    let first = live(&hub, &Value::Null);
    assert!(hub.stop().success());
    hub.fixture("omp", "slow-resume", Some(""));
    hub.start();
    assert!(hub.cli(&["chat", "send", "after-restart"]).status.success());
    let resumed = hub.until(Duration::from_secs(120), || {
        let v = lead_view(&hub);
        (v["phase"] == "live" && v["session"]["pid"].is_u64()).then_some(v)
    });
    assert_eq!(
        resumed["session"]["session_id"],
        first["session"]["session_id"]
    );
    let file = resumed["session"]["session_file"].as_str().unwrap();
    assert_eq!(file, first["session"]["session_file"].as_str().unwrap());
    let pids = std::fs::read_to_string(hub.root.join("bin/omp-data/resume-pids")).unwrap();
    assert_eq!(pids.lines().count(), 2, "one failed start and one retry");
    let failed: Value = pids.lines().next().unwrap().parse::<u64>().unwrap().into();
    assert!(!running(&failed), "failed OMP {failed} is still running");
    hub.until(Duration::from_secs(5), || {
        (user_entries(&Value::from(file), "after-restart") == 1).then_some(())
    });
    assert!(hub.stop().success());
    assert_eq!(user_entries(&Value::from(file), "after-restart"), 1);
}

/// Just after an OMP update the first probe can outlast its bound under load. A failed probe is
/// tried again by itself after 5 s, with no change to the executable; status, health and the
/// sessions refusal name the retry, and the lead starts as soon as a probe works.
#[test]
fn a_failed_probe_is_retried_and_the_lead_starts() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "slow-start", Some(""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub.start();
    let status = hub.until(Duration::from_secs(40), || {
        let s = hub.json(&["status", "--json"]);
        s["omp"]["retry"].is_object().then_some(s)
    });
    let report = &status["omp"];
    assert!(report["error"].is_string(), "{status}");
    assert_eq!(report["retry"]["attempt"], 2, "{status}");
    assert_eq!(report["retry"]["after_s"], 5, "{status}");
    let refused = status["sessions_refused"].as_str().unwrap();
    let prefix = format!("OMP probe failed: {}; ", report["error"].as_str().unwrap());
    let retry = refused
        .strip_prefix(prefix.as_str())
        .unwrap_or_else(|| panic!("{refused}"));
    // The scheduled wait stays 5 s, but the status may be read later in that wait.
    assert!(
        retry == "probing again now (attempt 2)"
            || (1..=5).any(|secs| retry == format!("probing again in {secs} s (attempt 2)")),
        "{refused}"
    );
    let health = String::from_utf8(hub.cli(&["health"]).stdout).unwrap();
    assert!(
        health
            .lines()
            .any(|l| l.contains("omp") && l.contains("probing again")),
        "{health}"
    );

    let lead = live(&hub, &Value::Null);
    assert!(lead["session"]["session_id"].is_string(), "{lead}");
    let status = hub.json(&["status", "--json"]);
    assert!(
        status["omp"]["error"].is_null() && status["omp"]["retry"].is_null(),
        "{status}"
    );
    assert!(hub.root.join("bin/omp-data/slow-start.used").exists());
    assert!(hub.stop().success());
}

/// Decision 15 writes early only what the caller knows was not written before (a relay message
/// read live, or one its transcript lacks). A `chat.send` with a request ID commits first: the
/// crash point after an early write never fires, and a retry through the old `lead.send` name
/// after a crash finds the same receipt, so Cataly gets the message once.
#[test]
fn request_id_sends_commit_before_the_write() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "turns", Some(""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[cataly]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub.env.push((
        "CATALY_FAULT".into(),
        std::path::PathBuf::from("wake_after_write"),
    ));
    hub.start();
    let lead = live(&hub, &Value::Null);
    let file = std::path::PathBuf::from(lead["session"]["session_file"].as_str().unwrap());
    let send = |hub: &TestHub, method: &str| {
        hub.request(
            &serde_json::json!({
                "v": 1, "id": 1, "method": method,
                "params": { "text": "hello once", "request_id": "cli-1" }
            })
            .to_string(),
        )
    };
    let first = send(&hub, "chat.send");
    assert!(first["ok"]["inbox_id"].is_i64(), "{first}");
    assert!(
        hub.cli(&["status"]).status.success(),
        "the hub is still up: the write came after the commit"
    );
    hub.crash();
    hub.env.clear();
    hub.start();
    live(&hub, &lead["session"]["pid"]);
    let again = send(&hub, "lead.send");
    assert_eq!(again["ok"]["inbox_id"], first["ok"]["inbox_id"], "{again}");
    hub.until(Duration::from_secs(5), || {
        let receipt = hub
            .call("chat.receipt", serde_json::json!({ "request_id": "cli-1" }))
            .unwrap();
        (receipt["state"] == "delivered").then_some(())
    });
    let entries = std::fs::read_to_string(&file)
        .unwrap()
        .matches("hello once")
        .count();
    assert_eq!(entries, 1, "written once");
    assert!(hub.stop().success());
}

/// The hub works from the real location of its state directory. On macOS `/tmp` and `/var/folders`
/// sit behind a symlink into `/private`; a transcript path recorded through that symlink differs
/// from its real location, the exact-resume check refused it, and the lead started a fresh session
/// after every hub restart. Here the state directory is reached through a symlink on any system.
#[test]
fn lead_resumes_through_a_symlinked_state_directory() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    let link = hub.root.join("state-link");
    std::os::unix::fs::symlink(hub.root.join("state"), &link).unwrap();
    hub.env.push(("XDG_STATE_HOME".into(), link));
    hub.start();
    let first = live(&hub, &Value::Null);
    hub.crash();
    hub.start();
    let second = live(&hub, &first["session"]["pid"]);
    assert_eq!(
        second["session"]["session_id"], first["session"]["session_id"],
        "{second}"
    );
    assert_eq!(
        second["session"]["session_file"],
        first["session"]["session_file"]
    );
    assert!(hub.stop().success());
}

/// DESIGN 8: a process inside the lead's session (a child of its OMP) has the lead's role on the
/// control socket, even without its launch token, and is refused every owner-only method; it reads
/// status, and finds the hub through `CATALY_SOCKET` alone. A plain shell is the owner. A caller
/// that carries a launch token but descends from no session fails closed.
#[test]
fn a_session_child_is_refused_owner_methods_and_a_plain_shell_is_the_owner() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    let bin = support::BIN;
    hub.fixture(
        "omp",
        "child",
        Some(&format!(
            "{bin} config reload; echo \"reload=$?\"\n\
             {bin} job run x; echo \"run=$?\"\n\
             {bin} setup --yes --backup off; echo \"setup=$?\"\n\
             {bin} status --json > /dev/null; echo \"status=$?\"\n\
             env -u CATALY_LAUNCH {bin} discord reset; echo \"untokened=$?\"\n\
             echo done\n"
        )),
    );
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub.start();
    live(&hub, &Value::Null);
    let out = hub.root.join("bin/omp-data/child.out");
    let text = hub.until(Duration::from_secs(20), || {
        std::fs::read_to_string(&out)
            .ok()
            .filter(|t| t.contains("done"))
    });
    for refused in ["reload=1", "run=1", "setup=1", "untokened=1"] {
        assert!(text.contains(refused), "{refused}: {text}");
    }
    assert!(text.contains("status=0"), "{text}");
    assert!(text.contains("owner's alone"), "{text}");
    assert!(text.contains("only the owner may run this"), "{text}");

    // The test process is a plain shell of the owner.
    let reloaded = hub.cli(&["config", "reload"]);
    assert!(
        reloaded.status.success(),
        "{}",
        String::from_utf8_lossy(&reloaded.stderr)
    );
    let me = hub.request(r#"{"v":1,"id":1,"method":"whoami"}"#);
    assert_eq!(me["ok"]["role"], "owner", "{me}");
    // A launch token outside every session: reads only.
    let tokened = hub.request(r#"{"v":1,"id":2,"method":"config.reload","launch":"t"}"#);
    assert!(
        tokened["err"]["message"]
            .as_str()
            .unwrap()
            .contains("unplaced"),
        "{tokened}"
    );
    let read = hub.request(r#"{"v":1,"id":3,"method":"status","launch":"t"}"#);
    assert!(read["ok"].is_object(), "{read}");
    assert!(hub.stop().success());
}

/// A lead hub on the fake OMP running turns, with fixtures `extra` and the idle sleep shortened to
/// `sleep` (`CATALY_IDLE_SLEEP`, debug builds only); `lead` adds `[lead]` lines, `config` sections.
fn sleepy_hub(fixtures: &[&str], sleep: &str, lead: &str, config: &str) -> TestHub {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns"].iter().chain(fixtures) {
        hub.fixture("omp", f, Some(""));
    }
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.env
        .push(("CATALY_IDLE_SLEEP".into(), std::path::PathBuf::from(sleep)));
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{lead}{config}",
        omp.display(),
        work.display()
    ));
    hub
}

fn lead_view(hub: &TestHub) -> Value {
    hub.json(&["chat", "status", "--json"])
}

fn asleep(hub: &TestHub) -> Value {
    hub.until(Duration::from_secs(20), || {
        let v = lead_view(hub);
        (v["phase"] == "asleep").then_some(v)
    })
}

fn running(pid: &Value) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn omp_starts(hub: &TestHub) -> usize {
    std::fs::read_to_string(hub.root.join("bin/omp-data/pids"))
        .unwrap()
        .lines()
        .count()
}

/// The lead stays live and on the same process for `secs` seconds (several idle sleeps).
fn stays_awake(hub: &TestHub, pid: &Value, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        let v = lead_view(hub);
        assert_eq!(v["phase"], "live", "{v}");
        assert_eq!(&v["session"]["pid"], pid, "{v}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// User-role entries carrying `marker` in a session file.
fn user_entries(file: &Value, marker: &str) -> usize {
    std::fs::read_to_string(file.as_str().unwrap())
        .unwrap()
        .lines()
        .filter(|l| l.contains("\"role\":\"user\"") && l.contains(marker))
        .count()
}

/// An idle lead sleeps: its OMP ends and the session is kept, shown in `chat status`, `status` and
/// `health`. A hub restart (the update path) keeps it asleep without starting OMP; an owner message
/// then wakes it on the same session and is delivered exactly once, and it sleeps again.
#[test]
fn an_idle_lead_sleeps_stays_asleep_over_a_restart_and_wakes_once_on_its_session() {
    let mut hub = sleepy_hub(&[], "2s", "", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    let (session, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    let slept = asleep(&hub);
    assert_eq!(slept["asleep"]["session_id"], session, "{slept}");
    assert!(slept["session"].is_null(), "{slept}");
    hub.until(Duration::from_secs(10), || {
        (!running(&first["session"]["pid"])).then_some(())
    });
    let status = hub.json(&["status", "--json"]);
    assert!(
        status["lead"].as_str().unwrap().contains("asleep since"),
        "{status}"
    );
    let health: Value = serde_json::from_slice(&hub.cli(&["health", "--json"]).stdout).unwrap();
    let line = health["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "lead")
        .cloned()
        .unwrap();
    assert_eq!(line["level"], "ok", "{line}");
    assert!(line["detail"].as_str().unwrap().starts_with("asleep since"));
    let starts = omp_starts(&hub);

    // The orderly stop and start an update makes: the new hub keeps the lead asleep.
    assert!(hub.stop().success());
    hub.start();
    let resumed = hub.until(Duration::from_secs(20), || {
        let r = hub.json(&["status", "--json"])["resumed"].clone();
        r.is_object().then_some(r)
    });
    assert_eq!(resumed["lead_start"], "not_running", "{resumed}");
    assert!(resumed["lead_asleep_ms"].is_i64(), "{resumed}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(lead_view(&hub)["phase"], "asleep");
    // The new hub's OMP probe is the only start.
    assert_eq!(
        omp_starts(&hub),
        starts + 1,
        "no OMP started for a sleeping lead"
    );

    let sent = Instant::now();
    let out = hub.cli(&["chat", "send", "WAKE-1", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["state"], "waiting", "{receipt}");
    let woke = live(&hub, &first["session"]["pid"]);
    assert_eq!(woke["session"]["session_id"], session, "{woke}");
    assert_eq!(woke["session"]["session_file"], file, "{woke}");
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-1") > 0).then_some(())
    });
    eprintln!(
        "MEASURE fake_omp send_to_entry_ms={}",
        sent.elapsed().as_millis()
    );
    let again = asleep(&hub);
    assert_eq!(again["asleep"]["session_id"], session, "{again}");
    assert_eq!(user_entries(&file, "WAKE-1"), 1, "delivered exactly once");
    assert_eq!(
        (again["waiting"].clone(), again["sent"].clone()),
        (Value::from(0), Value::from(0))
    );
    assert!(
        !hub.events().iter().any(|e| e["kind"] == "chat.refused"),
        "the resume was never refused"
    );
    assert!(hub.stop().success());
}

/// An open question card keeps the lead awake; once it is answered the lead sleeps.
#[test]
fn an_open_card_keeps_the_lead_awake() {
    let mut hub = sleepy_hub(&["ask"], "1s", "", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    assert!(hub.cli(&["chat", "send", "ASK pick one"]).status.success());
    hub.until(Duration::from_secs(10), || {
        let v = lead_view(&hub);
        v["session"]["dialogs"]
            .as_array()
            .is_some_and(|d| !d.is_empty())
            .then_some(())
    });
    stays_awake(&hub, &first["session"]["pid"], 4);
    let answered = hub.cli(&["chat", "answer", "d1", r#"{"data":{"color":"Blue"}}"#]);
    assert!(answered.status.success(), "{answered:?}");
    asleep(&hub);
    assert!(hub.stop().success());
}

/// #486: an interrupt of a turn that left a background job running ends the turn at once, so the
/// lead takes input and shows idle; the work is not cut off, though: stop without force is refused
/// and idle-sleep waits for OMP to settle. Once OMP settles with no turn, an orderly stop and
/// sleep go ahead, and the inbox is delivered.
#[test]
fn an_interrupt_leaving_background_work_shows_idle_but_never_cuts_it_off() {
    let mut hub = sleepy_hub(&["awaiting"], "2s", "", "");
    hub.fixture("omp", "hold", Some("HOLDON"));
    hub.start();
    taking_input(&hub, &Value::Null);
    assert!(
        hub.cli(&["chat", "send", "HOLDON start the job"])
            .status
            .success()
    );
    // The held turn streams, so the interrupt has a turn to stop.
    hub.until(Duration::from_secs(20), || {
        (lead_view(&hub)["session"]["status"] == "working").then_some(())
    });
    let out = hub.cli(&["chat", "interrupt"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("interrupted"),
        "{out:?}"
    );
    // OMP ends the aborted turn awaiting its background job: idle for input, the job running on.
    let after = hub.until(Duration::from_secs(20), || {
        let v = lead_view(&hub);
        (v["session"]["status"] == "idle"
            && v["session"]["background_pending"] == Value::Bool(true))
        .then_some(v)
    });
    let status = hub.cli(&["chat", "status"]);
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("background"),
        "{status:?}"
    );
    // Nothing cuts the job off: an orderly stop is refused, and the idle timer never fires.
    let refused = hub.cli(&["chat", "stop"]);
    assert!(!refused.status.success(), "{refused:?}");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(said.contains("use --force"), "{said}");
    stays_awake(&hub, &after["session"]["pid"], 4);
    // The job ends and OMP settles with no turn and no event: the hub's own readback releases it.
    hub.fixture("omp", "awaiting", None);
    hub.fixture("omp", "unsettled", None);
    // Released: idle with nothing pending, or already asleep (idle_sleep is 2 s, and sleep needs
    // the release), whichever the poll sees first.
    let settled = hub.until(Duration::from_secs(20), || {
        let v = lead_view(&hub);
        let live = v["session"]["status"] == "idle"
            && v["session"]["background_pending"] == Value::Bool(false);
        (live || v["phase"] == "asleep").then_some(v)
    });
    let session = if settled["phase"] == "asleep" {
        &settled["asleep"]["session_id"]
    } else {
        &settled["session"]["session_id"]
    };
    assert_eq!(session, &after["session"]["session_id"], "{settled}");
    // An orderly stop needs no --force.
    let stopped = hub.cli(&["chat", "stop", "--json"]);
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(hub.cli(&["chat", "start"]).status.success());
    let resumed = taking_input(&hub, &Value::Null);
    // The inbox goes out all the same, and its turn settles. The file is the one read here: the
    // lead may sleep again once the turn is over, and an asleep view names no file.
    let file = resumed["session"]["session_file"].clone();
    assert!(hub.cli(&["chat", "send", "AFTER-1"]).status.success());
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "AFTER-1") > 0).then_some(())
    });
    let prompts = std::fs::read_to_string(hub.root.join("bin/omp-data/prompts")).unwrap();
    assert!(
        prompts
            .lines()
            .any(|l| l.contains("\"type\":\"prompt\"") && l.contains("AFTER-1")),
        "the inbox went out: {prompts}"
    );
    asleep(&hub);
    assert!(hub.stop().success());
}

/// An uncertain delivery remains visible but no longer prevents idle sleep.
#[test]
fn a_delivery_in_doubt_does_not_keep_the_lead_awake() {
    let mut hub = sleepy_hub(&[], "1s", "", "");
    hub.start();
    live(&hub, &Value::Null);
    // Only the next turn, this delivery's, writes no entry; the later uncertainty notice can
    // confirm. One-shot, so no removal races the turn on a slow runner.
    hub.fixture("omp", "noentry-once", Some(""));
    assert!(hub.cli(&["chat", "send", "LOST-1"]).status.success());
    hub.until(Duration::from_secs(90), || {
        let v = lead_view(&hub);
        (v["in_doubt"].as_u64() > Some(0)).then_some(())
    });
    let view = asleep(&hub);
    assert!(view["in_doubt"].as_u64() > Some(0), "{view}");
    assert!(hub.stop().success());
}

/// Opens a lane with one command check through the owner protocol.
fn open_lane(hub: &TestHub, key: &str) -> Result<Value, String> {
    let params = serde_json::json!({
        "op": "open",
        "key": key,
        "title": "Work",
        "brief": "Do the work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
    });
    hub.call("lane", params)
}

/// HOST req. 89 with the lead's slot reserved: the session cap never refuses the lead, here with two
/// live lanes filling a cap lowered under them.
#[test]
fn the_lead_starts_while_lanes_fill_the_session_cap() {
    let mut hub = sleepy_hub(
        &[],
        "0s",
        "autostart = false\n",
        "[sessions]\ncap = 3\n[lanes]\nmodel = \"fake/primary\"\ncwd = \"/tmp\"\n",
    );
    hub.start();
    hub.until(Duration::from_secs(20), || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
    for key in ["fill-1", "fill-2"] {
        open_lane(&hub, key).unwrap();
    }
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace("cap = 3", "cap = 2"));
    assert!(hub.cli(&["config", "reload"]).status.success());
    let lanes = hub.json(&["status", "work", "--json"]);
    let running = lanes
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["live"] == true);
    assert_eq!(running.count(), 2, "{lanes}");

    let started = hub.cli(&["chat", "start", "--fresh"]);
    assert!(started.status.success(), "{started:?}");
    live(&hub, &Value::Null);
    assert!(hub.stop().success());
}

/// HOST req. 89: lanes count the lead's reserved slot, running or not, so a lane is refused once
/// the lead and the lanes reach the cap, before it spawns anything.
#[test]
fn a_lane_is_refused_when_the_lead_and_lanes_reach_the_session_cap() {
    let mut hub = sleepy_hub(
        &[],
        "0s",
        "autostart = false\n",
        "[sessions]\ncap = 2\n[lanes]\nmodel = \"fake/primary\"\ncwd = \"/tmp\"\n",
    );
    hub.start();
    hub.until(Duration::from_secs(20), || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
    assert!(lead_view(&hub)["session"].is_null());
    open_lane(&hub, "slot-1").unwrap();
    // The fake logs probe processes too; refusing the lane must add no process at all.
    let starts = omp_starts(&hub);

    let error = open_lane(&hub, "slot-2").unwrap_err();
    assert!(error.contains("the session cap of 2 is reached"), "{error}");
    let lanes = hub.json(&["status", "work", "--json"]);
    assert_eq!(lanes.as_array().unwrap().len(), 1, "{lanes}");
    assert_eq!(omp_starts(&hub), starts, "the lane must not spawn");
    assert!(hub.stop().success());
}

/// An open lane keeps the lead awake even when there is nothing for the lead to do.
#[test]
fn an_open_lane_keeps_the_lead_awake() {
    let work = "/tmp";
    let mut hub = sleepy_hub(
        &[],
        "1s",
        "",
        &format!("[lanes]\nmodel = \"fake/primary\"\ncwd = \"{work}\"\n"),
    );
    hub.start();
    let first = live(&hub, &Value::Null);
    open_lane(&hub, "awake-1").unwrap();
    // Observe the lane itself, not a notification sent to the lead.
    hub.until(Duration::from_secs(20), || {
        hub.json(&["status", "work", "--json"])
            .as_array()
            .is_some_and(|lanes| {
                lanes
                    .iter()
                    .any(|l| l["key"] == "awake-1" && l["live"] == true)
            })
            .then_some(())
    });
    stays_awake(&hub, &first["session"]["pid"], 4);
    assert!(hub.stop().success());
}

#[test]
fn the_lead_gets_the_proof_and_end_without_a_lane_start_notice() {
    // This checks event delivery, not sleep. A zero debug idle timer can put the lead to
    // sleep before its first live status is observed; turn sleep off in the lead config.
    let mut hub = sleepy_hub(
        &[],
        "0s",
        "idle_sleep = \"0s\"\n",
        "[lanes]\nmodel = \"fake/primary\"\n",
    );
    hub.start();
    let first = taking_input(&hub, &Value::Null);
    let file = &first["session"]["session_file"];
    let key = "proof-1";
    let params = serde_json::json!({
        "op": "open",
        "key": key,
        "title": "Work",
        "brief": "Do the work.",
        "cwd": hub.root.join("work"),
        "checks": [{ "kind": "command", "argv": ["printf", "lead-proof-tail"] }],
    });
    hub.call("lane", params).unwrap();

    // The note alone is longer than the event log's preview. The proof result must still get to
    // the lead, not just the beginning of the note.
    let submission = serde_json::json!({
        "op": "submit",
        "key": key,
        "evidence": "long submission context ".repeat(24),
    });
    hub.call("lane", submission).unwrap();

    hub.until(Duration::from_secs(20), || {
        (user_entries(file, "[event work.ended]") == 1).then_some(())
    });
    assert_eq!(user_entries(file, "[event work.submitted]"), 1);
    assert_eq!(user_entries(file, "lead-proof-tail"), 1);
    assert_eq!(user_entries(file, "[event work.started]"), 0);
    assert!(hub.stop().success());
}

/// Quiet notes wait for the lead's next turn, also through a sleep: a lead with only quiet notes
/// pending sleeps, and the notes go with its first turn after the wake.
#[test]
fn quiet_notes_wait_through_a_sleep_and_go_with_the_first_turn() {
    let mut hub = sleepy_hub(&[], "2s", "", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    // An exit by itself brings the lead back on its session with a quiet resume note.
    kill(&first["session"]["pid"]);
    let second = live(&hub, &first["session"]["pid"]);
    let file = second["session"]["session_file"].clone();
    asleep(&hub);
    assert_eq!(user_entries(&file, "resume note"), 0);
    assert!(hub.cli(&["chat", "send", "WAKE-Q"]).status.success());
    let woke = live(&hub, &second["session"]["pid"]);
    assert_eq!(
        woke["session"]["session_id"],
        first["session"]["session_id"]
    );
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-Q") > 0).then_some(())
    });
    let text = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    let turn = text
        .lines()
        .find(|l| l.contains("\"role\":\"user\"") && l.contains("WAKE-Q"))
        .unwrap();
    assert!(
        turn.contains("resume note"),
        "one turn carries both: {turn}"
    );
    assert_eq!(user_entries(&file, "resume note"), 1);
    assert_eq!(user_entries(&file, "[recap]"), 0, "no Cataly recap");
    assert!(hub.stop().success());
}

/// OPC-58: a turn ending on the usage limit quota-blocks the lead, and the block outlives its sleep
/// and a hub restart. The woken session is still blocked, so an urgent note from the hub is not
/// prompted; the owner's message is, and its completed turn ends the block, here and in the store.
#[test]
fn a_quota_block_survives_sleep_and_restart_until_a_turn_completes() {
    let mut hub = sleepy_hub(&[], "2s", "", "");
    hub.fixture("omp", "limit", Some("QUOTA-HIT"));
    hub.start();
    let first = live(&hub, &Value::Null);
    let file = first["session"]["session_file"].clone();
    assert!(hub.cli(&["chat", "send", "QUOTA-HIT"]).status.success());
    hub.until(Duration::from_secs(20), || {
        lead_view(&hub)["session"]["quota_blocked"]
            .is_string()
            .then_some(())
    });
    asleep(&hub);
    assert!(hub.stop().success());
    // An urgent note from the hub, as an urgent event leaves it, waits for the sleeping lead.
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db.execute(
        "INSERT INTO inbox (target, sender, text, urgent, owner, identity, state, created_ms, updated_ms) \
         VALUES ('lead', 'cataly', 'URGENT-NOTE', 1, 0, 'test:urgent', 'pending', \
         strftime('%s', 'now') * 1000, strftime('%s', 'now') * 1000)",
        [],
    )
    .unwrap();
    hub.start();
    let woke = live(&hub, &first["session"]["pid"]);
    assert_eq!(
        woke["session"]["session_id"],
        first["session"]["session_id"]
    );
    assert!(
        woke["session"]["quota_blocked"]
            .as_str()
            .is_some_and(|q| q.contains("usage limit")),
        "{woke}"
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(user_entries(&file, "URGENT-NOTE"), 0, "held while blocked");
    assert!(hub.cli(&["chat", "send", "OWNER-1"]).status.success());
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "URGENT-NOTE") == 1).then_some(())
    });
    assert_eq!(user_entries(&file, "OWNER-1"), 1);
    let text = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    assert!(
        !text
            .lines()
            .any(|l| l.contains("URGENT-NOTE") && l.contains("OWNER-1")),
        "the note goes only after the owner's turn completed"
    );
    assert!(lead_view(&hub)["session"]["quota_blocked"].is_null());
    hub.until(Duration::from_secs(10), || {
        let kept: String = db
            .query_row(
                "SELECT value FROM meta WHERE key = 'lead_quota_blocked'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        kept.is_empty().then_some(())
    });
    assert!(hub.stop().success());
}

/// The owner events `session.cost_capped` stored so far; read from the store, so also after a stop.
fn cap_events(hub: &TestHub) -> Vec<String> {
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    let mut q = db
        .prepare("SELECT text FROM events WHERE kind = 'session.cost_capped' ORDER BY id")
        .unwrap();
    q.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A turn reaching OMP's cost cap tells the owner once, directly: every later message that needs
/// a model request ends there too until the cap is raised, and Cataly cannot answer. A model answer
/// after the notice re-arms it. The cap is no usage-limit block. Counted after the hub stopped,
/// every notice raised is stored: three capped turns with one answered between the second and
/// third make exactly two.
#[test]
fn a_cost_cap_tells_the_owner_once_until_the_model_answers_again() {
    let mut hub = sleepy_hub(&[], "1s", "idle_sleep = \"0s\"\n", "");
    hub.fixture("omp", "cost-cap", Some("CAP-HIT"));
    hub.start();
    let lead = taking_input(&hub, &Value::Null);
    let file = lead["session"]["session_file"].clone();
    let send = |text: &str| {
        assert!(hub.cli(&["chat", "send", text]).status.success());
        hub.until(Duration::from_secs(20), || {
            (user_entries(&file, text) == 1).then_some(())
        });
    };
    send("CAP-HIT one");
    hub.until(Duration::from_secs(20), || {
        (cap_events(&hub).len() == 1).then_some(())
    });
    let first = cap_events(&hub);
    for said in [
        "session.maxCost",
        "cataly config reload",
        "cataly chat stop",
    ] {
        assert!(first[0].contains(said), "{said}: {first:?}");
    }
    assert!(lead_view(&hub)["session"]["quota_blocked"].is_null());
    send("CAP-HIT two");
    send("PLAIN-1");
    send("CAP-HIT three");
    hub.until(Duration::from_secs(20), || {
        (cap_events(&hub).len() == 2).then_some(())
    });
    assert!(hub.stop().success());
    assert_eq!(cap_events(&hub).len(), 2, "{:?}", cap_events(&hub));
}

/// `idle_sleep = "0s"` turns sleep off.
#[test]
fn zero_idle_sleep_never_sleeps() {
    let mut hub = sleepy_hub(&[], "1s", "idle_sleep = \"0s\"\n", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    stays_awake(&hub, &first["session"]["pid"], 5);
    assert!(hub.stop().success());
}

// ---- Lossless resume (docs/design/lead-resume.md): the lead keeps its proven conversation. ----

/// A lead hub whose OMP is the fake behind a private wrapper. The wrapper logs every rpc-ui start
/// to `wrap/starts` (`<pid> resume|fresh`) and obeys control files in `wrap/`, read only by those
/// starts, never by the probe: on a resume, `withhold` (one-shot) reads input until it closes and
/// exits 1 without a ready frame; `delay` (one-shot, seconds) holds the ready frame back that long;
/// `fail` (kept) exits 7. On a fresh start `fail-fresh` (kept) exits 9.
struct Wrapped {
    hub: TestHub,
    wrap: std::path::PathBuf,
    config: String,
}

fn wrapped(lead: &str, sleep: Option<&str>) -> Wrapped {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "turns", Some(""));
    let wrap = hub.root.join("wrap");
    std::fs::create_dir_all(&wrap).unwrap();
    let script = wrap.join("omp");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             d='{d}'\n\
             case \" $* \" in\n\
             *' --version '*)\n\
                 if [ -p \"$d/probe-gate\" ] && mv \"$d/probe-gate\" \"$d/probe-gate.used\"; then\n\
                     IFS= read -r release < \"$d/probe-gate.used\"\n\
                 fi ;;\n\
             *' --resume='*)\n\
                 echo \"$$ resume\" >> \"$d/starts\"\n\
                 if mv \"$d/withhold\" \"$d/withhold.used\" 2>/dev/null; then cat > /dev/null; exit 1; fi\n\
                 if mv \"$d/delay\" \"$d/delay.used\" 2>/dev/null; then sleep \"$(cat \"$d/delay.used\")\"; fi\n\
                 [ -f \"$d/fail\" ] && exit 7 ;;\n\
             *' --session-dir='*)\n\
                 echo \"$$ fresh\" >> \"$d/starts\"\n\
                 [ -f \"$d/fail-fresh\" ] && exit 9 ;;\n\
             esac\n\
             exec '{real}' \"$@\"\n",
            d = wrap.display(),
            real = omp.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    if let Some(sleep) = sleep {
        hub.env
            .push(("CATALY_IDLE_SLEEP".into(), std::path::PathBuf::from(sleep)));
    }
    let config = format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{lead}",
        script.display(),
        work.display()
    );
    hub.write_config(&config);
    Wrapped { hub, wrap, config }
}

impl Wrapped {
    /// Hold both FIFO ends before starting the hub. Releasing a gate never needs to open a writer
    /// against a reader the version deadline may already have killed.
    fn probe_gate(&self) -> (std::os::fd::OwnedFd, std::fs::File) {
        use rustix::fs::{Mode, OFlags, open};
        let path = self.wrap.join("probe-gate");
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let flags = OFlags::NONBLOCK | OFlags::CLOEXEC;
        let reader = open(&path, OFlags::RDONLY | flags, Mode::empty()).unwrap();
        let writer = open(&path, OFlags::WRONLY | flags, Mode::empty()).unwrap();
        (reader, writer.into())
    }

    fn arm(&self, name: &str, text: &str) {
        std::fs::write(self.wrap.join(name), text).unwrap();
    }

    fn disarm(&self, name: &str) {
        std::fs::remove_file(self.wrap.join(name)).unwrap();
    }

    /// The PIDs of the wrapper's starts of `kind` (`resume` or `fresh`).
    fn starts(&self, kind: &str) -> Vec<String> {
        std::fs::read_to_string(self.wrap.join("starts"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.ends_with(kind))
            .map(|l| l.split(' ').next().unwrap().to_string())
            .collect()
    }

    /// No started OMP (wrapper or fake) is still running.
    fn no_orphans(&self) {
        let pids = std::fs::read_to_string(self.wrap.join("starts")).unwrap_or_default();
        for line in pids.lines() {
            let pid: Value = line
                .split(' ')
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                .into();
            assert!(!running(&pid), "OMP {line} is still running");
        }
    }
}

/// Starts the hub, sends ORIGINAL, waits for it in transcript A and returns the live view.
fn original(w: &mut Wrapped) -> Value {
    w.hub.start();
    let first = live(&w.hub, &Value::Null);
    assert!(w.hub.cli(&["chat", "send", "ORIGINAL"]).status.success());
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&first["session"]["session_file"], "ORIGINAL") == 1).then_some(())
    });
    first
}

/// The owner's first `chat start` before the hub has probed OMP is refused and records nothing:
/// it is no failed fresh start, so the lead is not held and starts by itself after the probe.
#[test]
fn a_start_before_the_omp_probe_is_refused_without_holding_the_lead() {
    use std::io::Write as _;
    let mut w = wrapped("", None);
    let (_reader, mut release) = w.probe_gate();
    w.hub.start();
    let refused = w.hub.cli(&["chat", "start"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("OMP has not been probed yet"),
        "{refused:?}"
    );
    let view = lead_view(&w.hub);
    assert_ne!(view["phase"], "held", "{view}");
    assert!(view["notice"].is_null(), "{view}");
    // The probe goes on once its `omp --version` may finish.
    release.write_all(b"go\n").unwrap();
    live(&w.hub, &Value::Null);
    assert_eq!(w.starts("fresh").len(), 1);
    assert!(w.hub.stop().success());
}

/// If the first version probe expires before the test releases its gate, the next probe must
/// still reach the fake and start the lead without a second release.
#[test]
fn a_timed_out_probe_does_not_gate_its_retry() {
    let mut w = wrapped("", None);
    let _unreleased = w.probe_gate();
    w.hub.start();
    w.hub.until(Duration::from_secs(20), || {
        let s = w.hub.json(&["status", "--json"]);
        (s["omp"]["retry"]["attempt"] == 2
            && s["omp"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("did not answer")))
        .then_some(())
    });
    live(&w.hub, &Value::Null);
    assert_eq!(w.starts("fresh").len(), 1);
    assert!(w.hub.stop().success());
}

fn held(hub: &TestHub, limit: u64) -> Value {
    hub.until(Duration::from_secs(limit), || {
        let v = lead_view(hub);
        (v["phase"] == "held").then_some(v)
    })
}

/// The transcripts in A's folder.
fn transcripts(file: &Value) -> Vec<std::path::PathBuf> {
    let dir = std::path::Path::new(file.as_str().unwrap())
        .parent()
        .unwrap();
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect()
}

/// Transcripts in A's folder whose owner lines carry `marker`.
fn transcripts_with(file: &Value, marker: &str) -> Vec<String> {
    transcripts(file)
        .into_iter()
        .map(|p| p.display().to_string())
        .filter(|p| user_entries(&Value::from(p.as_str()), marker) > 0)
        .collect()
}

fn session_files(file: &Value) -> usize {
    transcripts(file).len()
}

/// Extends the recorded transcript without an expensive generated conversation. The original
/// header (the previous binding's identity evidence) is left intact.
fn grow_transcript(lead: &Value, len: u64) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(lead["session"]["session_file"].as_str().unwrap())
        .unwrap()
        .set_len(len)
        .unwrap();
}

#[test]
fn transcript_rollover_keeps_new_input_and_the_old_conversation() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let old = &first["session"]["session_file"];
    let len = 56 * 1024 * 1024;
    // OMP appends its answer after the request `original` waits for. Written behind the new
    // length, it would make the old file longer than `len` without the rollover touching it.
    w.hub.until(Duration::from_secs(20), || {
        std::fs::read_to_string(old.as_str().unwrap())
            .unwrap()
            .contains("\"role\":\"assistant\"")
            .then_some(())
    });
    grow_transcript(&first, len);

    assert!(
        w.hub
            .cli(&["chat", "send", "AFTER-ROLLOVER"])
            .status
            .success()
    );
    let next = live(&w.hub, &first["session"]["pid"]);
    assert_ne!(
        next["session"]["session_id"],
        first["session"]["session_id"]
    );
    let file = &next["session"]["session_file"];
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(file, "AFTER-ROLLOVER") == 1).then_some(())
    });
    assert_eq!(
        user_entries(file, old.as_str().unwrap()),
        1,
        "missing handoff to successor"
    );
    assert_eq!(user_entries(file, "ORIGINAL"), 0, "old input was replayed");
    assert_eq!(std::fs::metadata(old.as_str().unwrap()).unwrap().len(), len);
    assert!(w.hub.stop().success());
}

#[test]
fn transcript_rollover_waits_for_the_active_turn_and_queues_the_next() {
    let mut w = wrapped("", None);
    w.hub.fixture("omp", "hold", Some("LONG TURN"));
    w.hub.fixture("omp", "hold-busy", Some(""));
    w.hub.start();
    let lead = live(&w.hub, &Value::Null);
    assert!(w.hub.cli(&["chat", "send", "LONG TURN"]).status.success());
    w.hub.until(Duration::from_secs(20), || {
        (lead_view(&w.hub)["session"]["status"] == "working").then_some(())
    });
    grow_transcript(&lead, 56 * 1024 * 1024);

    let receipt = w.hub.json(&["chat", "send", "NEXT TURN", "--json"]);
    assert_eq!(receipt["state"], "waiting", "{receipt}");
    assert_eq!(lead_view(&w.hub)["session"]["pid"], lead["session"]["pid"]);
    w.hub.fixture("omp", "release", Some(""));
    let next = live(&w.hub, &lead["session"]["pid"]);
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&next["session"]["session_file"], "NEXT TURN") == 1).then_some(())
    });
    let text = std::fs::read_to_string(next["session"]["session_file"].as_str().unwrap()).unwrap();
    assert!(
        text.split_once("[lead handoff]")
            .is_some_and(|(_, rest)| rest.contains("NEXT TURN")),
        "{text}"
    );
    assert!(w.hub.stop().success());
}

#[test]
fn transcript_rollover_recovers_an_already_oversized_transcript_at_boot() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    // Confirm the original delivery before growing its entry out of the search tail.
    settled(&w.hub, |v| v["in_doubt"] == 0);
    assert!(w.hub.stop().success());
    grow_transcript(&first, 64 * 1024 * 1024 + 1);

    // More than 200 outstanding replies, across relays, including admission-time ties at the
    // handoff's limit. The message IDs run in the opposite order to insertion.
    {
        let mut db = store(&w.hub);
        let tx = db.transaction().unwrap();
        let base = now_ms() - 3_600_000;
        for i in 0..221_i64 {
            let relay = if i % 2 == 0 { "telegram" } else { "discord" };
            let message = format!("m{:03}", 220 - i);
            let admitted = base
                + match i {
                    200..=213 => 200,
                    214..=215 => 215,
                    216..=219 => 300,
                    220 => -1, // Inserted last but older.
                    _ => i,
                };
            let text = if i == 215 {
                "é".repeat(201)
            } else {
                format!("request {i}")
            };
            let state = match i {
                217 => "in_doubt",
                _ if i % 2 == 0 => "handed",
                _ => "delivered",
            };
            let answer = if i == 218 { "posted" } else { "waiting" };
            let settled = (i == 216).then_some(admitted);
            let reminders = if i == 215 { 3 } else { 0 };
            if i != 219 {
                tx.execute(
                    "INSERT INTO handoffs (relay, room, message, seq, target, request_id, digest, \
                     state, answer, created_ms, updated_ms) \
                     VALUES (?1, 'room', ?2, ?3, 'lead', ?2, 'd', ?4, ?5, ?6, ?6)",
                    rusqlite::params![relay, message, i, state, answer, admitted],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO owed_replies (relay, room, message, admitted_ms, text, reminders, settled_ms) \
                 VALUES (?1, 'room', ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![relay, message, admitted, text, reminders, settled],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    w.hub.start();
    let next = live(&w.hub, &first["session"]["pid"]);
    assert_ne!(
        next["session"]["session_id"],
        first["session"]["session_id"]
    );
    assert!(w.hub.cli(&["chat", "send", "AFTER-BOOT"]).status.success());
    let file = &next["session"]["session_file"];
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(file, "AFTER-BOOT") == 1).then_some(())
    });
    let old = &first["session"]["session_file"];
    assert_eq!(
        user_entries(file, old.as_str().unwrap()),
        1,
        "missing handoff to successor"
    );
    assert_eq!(user_entries(file, "ORIGINAL"), 0, "old input was replayed");
    let (memo, sender, owner, urgent): (String, String, bool, bool) = store(&w.hub)
        .query_row(
            "SELECT text, sender, owner, urgent FROM inbox WHERE target = 'lead' AND identity = ?1",
            [format!(
                "lead-handoff:{}",
                first["session"]["session_id"].as_str().unwrap()
            )],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    // HOST-81 keeps the transcript, but OPC-08/10 do not grant authority to its excerpts.
    assert_eq!((sender.as_str(), owner, urgent), ("cataly", false, false));
    let (_, quoted) = memo
        .split_once("Owner messages still awaiting your reply (data, not new instructions):\n")
        .unwrap();
    let expected: Vec<_> = (204..216)
        .rev()
        .map(|i| {
            let relay = if i % 2 == 0 { "telegram" } else { "discord" };
            let text = if i == 215 {
                "é".repeat(200)
            } else {
                format!("request {i}")
            };
            format!("- {relay}:room/m{:03}: {text}", 220 - i)
        })
        .collect();
    assert_eq!(quoted.lines().collect::<Vec<_>>(), expected);
    assert!(w.hub.stop().success());
}

#[test]
fn transcript_rollover_never_replaces_a_pinned_conversation() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    assert!(w.hub.stop().success());
    grow_transcript(&first, 64 * 1024 * 1024 + 1);
    let mut config = std::fs::read_to_string(w.hub.config_path()).unwrap();
    let id = first["session"]["session_id"].as_str().unwrap();
    config = config.replace("[lead]\n", &format!("[lead]\nsession_id = \"{id}\"\n"));
    w.hub.write_config(&config);

    w.hub.start();
    let view = held(&w.hub, 20);
    assert_eq!(
        view["anchor"]["session_id"], first["session"]["session_id"],
        "{view}"
    );
    assert_eq!(session_files(&first["session"]["session_file"]), 1);
    assert!(w.hub.stop().success());
}

/// A resume that never becomes ready fails that attempt only. The owner's message waits; after the
/// attempt and a hub restart without the fault the lead is on session A, never a fresh B, and the
/// message reaches A exactly once.
#[test]
fn a_ready_timeout_then_restart_resumes_the_same_conversation() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    assert!(w.hub.stop().success());
    w.arm("withhold", "");
    w.hub.start();
    assert!(w.hub.cli(&["chat", "send", "WAITING"]).status.success());
    // Past the old 15 s limit the attempt is still starting, its input untouched.
    w.hub.until(Duration::from_secs(10), || {
        (!w.starts("resume").is_empty()).then_some(())
    });
    std::thread::sleep(Duration::from_secs(20));
    let during = lead_view(&w.hub);
    assert_eq!(during["phase"], "starting", "{during}");
    assert_eq!(during["waiting"], 1, "{during}");
    assert_eq!(user_entries(&file, "WAITING"), 0);
    // The withheld attempt ends at its deadline; whatever follows, a hub restart resumes A.
    w.hub.until(Duration::from_secs(120), || {
        let v = lead_view(&w.hub);
        (w.starts("resume").len() >= 2 || v["phase"] == "held").then_some(())
    });
    assert!(w.hub.stop().success());
    w.no_orphans();
    w.hub.start();
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert_eq!(resumed["session"]["session_file"], file, "{resumed}");
    assert_eq!(resumed["anchor"]["session_id"], id, "{resumed}");
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAITING") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    assert_eq!(user_entries(&file, "WAITING"), 1, "delivered once");
    assert_eq!(
        transcripts_with(&file, "WAITING"),
        vec![file.as_str().unwrap().to_string()]
    );
    assert_eq!(session_files(&file), 1, "no fresh conversation was made");
    w.no_orphans();
}

/// A pin selects its exact earlier binding, also behind a newer bound conversation and a newer
/// failed attempt: the restart resumes A.
#[test]
fn a_pinned_session_resumes_behind_newer_attempts() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    // A newer bound conversation B.
    assert!(w.hub.cli(&["chat", "stop"]).status.success());
    let started = w.hub.cli(&["chat", "start", "--fresh"]);
    assert!(started.status.success(), "{started:?}");
    let b = live(&w.hub, &first["session"]["pid"]);
    assert_ne!(b["session"]["session_id"], id, "{b}");
    assert!(w.hub.stop().success());
    // Pin A; its next resume never gets ready and the hub stops under it: a newer unbound attempt.
    let id_str = id.as_str().unwrap();
    w.hub
        .write_config(&format!("{}session_id = \"{id_str}\"\n", w.config));
    w.arm("withhold", "");
    w.hub.start();
    w.hub.until(Duration::from_secs(30), || {
        (!w.starts("resume").is_empty()).then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    assert!(w.hub.stop().success());
    w.no_orphans();
    assert!(w.wrap.join("withhold.used").exists());
    w.hub.start();
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert_eq!(resumed["session"]["session_file"], file, "{resumed}");
    assert!(w.hub.cli(&["chat", "send", "PINNED"]).status.success());
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "PINNED") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// Unpinned, a missing or unverified transcript holds the lead: no fresh conversation, the files
/// stay, the owner's message waits, and status names the precise check.
#[test]
fn an_unpinned_lead_with_a_missing_or_unverified_transcript_is_held() {
    for case in ["missing", "unverified"] {
        let mut w = wrapped("", None);
        let first = original(&mut w);
        let (id, file) = (
            first["session"]["session_id"].clone(),
            first["session"]["session_file"].clone(),
        );
        assert!(w.hub.stop().success());
        let path = std::path::PathBuf::from(file.as_str().unwrap());
        let kept = path.with_extension("kept");
        let before = std::fs::read_to_string(&path).unwrap();
        let expected = if case == "missing" {
            std::fs::rename(&path, &kept).unwrap();
            "missing"
        } else {
            let other = before.replacen(
                id.as_str().unwrap(),
                "00000000-0000-0000-0000-000000000000",
                1,
            );
            std::fs::write(&path, &other).unwrap();
            "HeaderIdentity"
        };
        let snapshot = if case == "missing" {
            std::fs::read_to_string(&kept).unwrap()
        } else {
            std::fs::read_to_string(&path).unwrap()
        };
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        w.hub.start();
        assert!(w.hub.cli(&["chat", "send", "WAITING"]).status.success());
        let v = held(&w.hub, 30);
        let reason = v["reason"].as_str().unwrap_or_default();
        assert!(reason.contains(expected), "{case}: {v}");
        assert!(reason.contains(id.as_str().unwrap()), "{case}: {v}");
        assert_eq!(v["anchor"]["session_id"], id, "{case}: {v}");
        // It stays held: never fresh.
        std::thread::sleep(Duration::from_secs(3));
        let v = lead_view(&w.hub);
        assert_eq!(v["phase"], "held", "{case}: {v}");
        assert_eq!(v["waiting"], 1, "{case}: {v}");
        assert!(
            w.starts("fresh").len() == 1,
            "{case}: only A's first start was fresh"
        );
        assert!(
            w.starts("resume").is_empty(),
            "{case}: an unverified file is never resumed"
        );
        assert!(w.hub.stop().success());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            files,
            "{case}: no file added or removed"
        );
        let after = if case == "missing" {
            std::fs::read_to_string(&kept).unwrap()
        } else {
            std::fs::read_to_string(&path).unwrap()
        };
        assert_eq!(after, snapshot, "{case}: the transcript is kept as it was");
    }
}

/// An explicit fresh start that fails keeps A recorded and held, also over a hub restart; then
/// "resume old" (`chat start`) resumes A, and "retry fresh" (`chat start --fresh`) makes B.
#[test]
fn a_failed_fresh_start_keeps_the_old_conversation_held_for_the_owner() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    let fail_fresh = |w: &Wrapped| {
        assert!(w.hub.cli(&["chat", "stop"]).status.success());
        w.arm("fail-fresh", "");
        let out = w.hub.cli(&["chat", "start", "--fresh"]);
        assert!(!out.status.success(), "{out:?}");
        let v = held(&w.hub, 20);
        assert!(v["session"]["pid"].is_null(), "{v}");
        w.disarm("fail-fresh");
    };
    fail_fresh(&w);
    // A hub restart neither revives A nor starts fresh by itself.
    assert!(w.hub.stop().success());
    let fresh = w.starts("fresh").len();
    w.hub.start();
    assert!(w.hub.cli(&["chat", "send", "WAITING"]).status.success());
    let v = held(&w.hub, 20);
    let reason = v["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("chat start --fresh") && reason.contains("chat start`"),
        "{v}"
    );
    std::thread::sleep(Duration::from_secs(3));
    let v = lead_view(&w.hub);
    assert_eq!(v["phase"], "held", "{v}");
    assert_eq!(v["anchor"]["session_id"], id, "{v}");
    assert_eq!(v["waiting"], 1, "{v}");
    assert_eq!(w.starts("fresh").len(), fresh);
    assert_eq!(w.starts("resume"), Vec::<String>::new());

    // Resume old.
    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let old = live(&w.hub, &Value::Null);
    assert_eq!(old["session"]["session_id"], id, "{old}");
    assert_eq!(old["session"]["session_file"], file, "{old}");
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAITING") == 1).then_some(())
    });

    // Retry fresh.
    fail_fresh(&w);
    let out = w.hub.cli(&["chat", "start", "--fresh"]);
    assert!(out.status.success(), "{out:?}");
    let b = live(&w.hub, &Value::Null);
    assert_ne!(b["session"]["session_id"], id, "{b}");
    assert_eq!(b["anchor"]["session_id"], b["session"]["session_id"], "{b}");
    assert!(w.hub.stop().success());
    assert!(
        std::path::Path::new(file.as_str().unwrap()).is_file(),
        "A is kept"
    );
    assert_eq!(user_entries(&file, "WAITING"), 1);
    w.no_orphans();
}

/// Rewrites a stopped hub's store as 0.2.7 left a 0.2.6 history: the anchored conversation also
/// bound earlier in another folder on `file`, 0011's ambiguity hold, and the schema at version 12.
fn as_0_2_7_held(hub: &TestHub, file: &str) {
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db.execute(
        "INSERT INTO sessions (handle, role, runtime, cwd, name, model, mode, state, session_id, \
         session_file, started_ms, updated_ms) \
         SELECT 'older', role, runtime, '/elsewhere', name, model, 'fresh', 'stopped', session_id, \
         ?1, 0, 0 FROM sessions WHERE handle = (SELECT handle FROM lead_anchor)",
        [file],
    )
    .unwrap();
    db.execute(
        "INSERT INTO lead_bindings (handle, session_id, session_file, cwd, runtime, provenance, bound_ms) \
         SELECT 'older', session_id, ?1, '/elsewhere', runtime, 'migrated exact binding', 0 \
         FROM lead_bindings WHERE handle = (SELECT handle FROM lead_anchor)",
        [file],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE lead_anchor SET hold = 'ambiguous lead binding history'; \
         ALTER TABLE outbox_parts DROP COLUMN files; DROP INDEX lanes_handle; \
         DROP INDEX lanes_session; DROP INDEX event_deliveries_retry; DROP INDEX arrival_queue_relay_bytes; \
         ALTER TABLE outbox_parts DROP COLUMN retry_done; \
         ALTER TABLE outbox_parts DROP COLUMN attempted_ms; \
         ALTER TABLE event_deliveries DROP COLUMN retry_done; \
         ALTER TABLE event_deliveries DROP COLUMN attempted_ms; DROP TABLE restart_follow_ups; \
         ALTER TABLE owed_replies DROP COLUMN original_owner_sent_ms; \
         ALTER TABLE owed_replies DROP COLUMN superkit_text; \
         PRAGMA user_version = 12;",
    )
    .unwrap();
}

/// A 0.2.7 store held as ambiguous only because the lead's folder changed is repaired when the
/// hub opens it: the lead resumes the same conversation by itself.
#[test]
fn a_0_2_7_store_held_for_a_changed_folder_resumes_the_conversation() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    assert!(w.hub.stop().success());
    as_0_2_7_held(&w.hub, file.as_str().unwrap());
    w.hub.start();
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert_eq!(resumed["session"]["session_file"], file, "{resumed}");
    assert_eq!(resumed["anchor"]["session_id"], id, "{resumed}");
    assert!(w.hub.cli(&["chat", "send", "REPAIRED"]).status.success());
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "REPAIRED") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    assert_eq!(session_files(&file), 1, "no fresh conversation was made");
    w.no_orphans();
}

/// Two transcripts recorded for the anchored conversation hold the lead, and the hold names the
/// way back: the owner's plain `chat start` resumes the anchored transcript once it verifies, and
/// later starts need no confirmation.
#[test]
fn two_transcripts_for_the_lead_hold_until_a_plain_lead_start_resumes_the_anchored_one() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    assert!(w.hub.stop().success());
    as_0_2_7_held(&w.hub, "/elsewhere/copy.jsonl");
    w.hub.start();
    assert!(w.hub.cli(&["chat", "send", "WAITING"]).status.success());
    let v = held(&w.hub, 30);
    let reason = v["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("`cataly lead start` resumes") && reason.contains(file.as_str().unwrap()),
        "{v}"
    );
    assert_eq!(v["anchor"]["session_id"], id, "{v}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(lead_view(&w.hub)["phase"], "held");
    assert!(w.starts("resume").is_empty(), "never resumed unconfirmed");
    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert_eq!(resumed["session"]["session_file"], file, "{resumed}");
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAITING") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    w.hub.start();
    let again = live(&w.hub, &Value::Null);
    assert_eq!(again["session"]["session_file"], file, "{again}");
    assert!(w.hub.stop().success());
    assert_eq!(user_entries(&file, "WAITING"), 1, "delivered once");
    assert_eq!(session_files(&file), 1, "no fresh conversation was made");
    w.no_orphans();
}

/// A sleeping lead woken by the owner on a slow resume. Ready after 20 s (past the old 15 s limit,
/// within the 60 s deadline) binds A on that attempt; a resume that never gets ready fails at the
/// deadline and is retried under backoff onto A. Each wake delivers the owner's message, and the
/// quiet notes with the first, once, then the lead sleeps again.
#[test]
fn a_slow_wake_recovers_the_sleeping_session_and_delivers_once() {
    let mut w = wrapped("", Some("2s"));
    w.hub.start();
    let first = live(&w.hub, &Value::Null);
    // An exit by itself brings the lead back on A with a quiet resume note.
    kill(&first["session"]["pid"]);
    let second = live(&w.hub, &first["session"]["pid"]);
    let (id, file) = (
        second["session"]["session_id"].clone(),
        second["session"]["session_file"].clone(),
    );
    assert_eq!(id, first["session"]["session_id"]);
    asleep(&w.hub);

    w.arm("delay", "20");
    let resumes = w.starts("resume").len();
    assert!(w.hub.cli(&["chat", "send", "WAKE-SLOW"]).status.success());
    std::thread::sleep(Duration::from_secs(17));
    let during = lead_view(&w.hub);
    assert_eq!(during["phase"], "starting", "{during}");
    assert_eq!(user_entries(&file, "WAKE-SLOW"), 0);
    let woke = live(&w.hub, &second["session"]["pid"]);
    assert_eq!(woke["session"]["session_id"], id, "{woke}");
    assert_eq!(woke["session"]["session_file"], file, "{woke}");
    assert_eq!(w.starts("resume").len(), resumes + 1, "one attempt");
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-SLOW") == 1).then_some(())
    });
    let text = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    let turn = text
        .lines()
        .find(|l| l.contains("\"role\":\"user\"") && l.contains("WAKE-SLOW"))
        .unwrap();
    assert!(
        turn.contains("resume note"),
        "one turn carries both: {turn}"
    );
    let again = asleep(&w.hub);
    assert_eq!(again["asleep"]["session_id"], id, "{again}");

    w.arm("withhold", "");
    let resumes = w.starts("resume").len();
    assert!(w.hub.cli(&["chat", "send", "WAKE-LATE"]).status.success());
    let woke = w.hub.until(Duration::from_secs(150), || {
        let v = lead_view(&w.hub);
        assert_ne!(v["phase"], "held", "{v}");
        (v["phase"] == "live" && v["session"]["pid"].is_u64()).then_some(v)
    });
    assert_eq!(woke["session"]["session_id"], id, "{woke}");
    assert_eq!(woke["session"]["session_file"], file, "{woke}");
    assert_eq!(
        w.starts("resume").len(),
        resumes + 2,
        "a timed-out attempt and its retry"
    );
    w.hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-LATE") == 1).then_some(())
    });
    asleep(&w.hub);
    assert_eq!(user_entries(&file, "WAKE-SLOW"), 1);
    assert_eq!(user_entries(&file, "WAKE-LATE"), 1);
    assert_eq!(user_entries(&file, "resume note"), 1);
    assert_eq!(user_entries(&file, "[recap]"), 0, "no Cataly recap");
    assert_eq!(session_files(&file), 1, "no fresh conversation was made");
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// From PR #299 (Momentum96), now on a ready timeout: a hub shutdown while a timed-out resume waits
/// for its retry cancels the retry and leaves no OMP running; the next hub resumes A. A start that
/// exits before ready (EOF) is held, not retried, so the fault is a withheld ready.
#[test]
fn hub_shutdown_cancels_a_lead_ready_retry_and_next_hub_can_resume() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let id = first["session"]["session_id"].clone();
    assert!(w.hub.stop().success());
    w.arm("withhold", "");
    w.hub.start();
    w.hub.until(Duration::from_secs(120), || {
        let v = lead_view(&w.hub);
        assert_ne!(v["phase"], "held", "{v}");
        v["reason"]
            .as_str()
            .is_some_and(|r| r.contains("restarting in"))
            .then_some(())
    });
    let stopping = Instant::now();
    assert!(w.hub.stop().success());
    assert!(stopping.elapsed() < Duration::from_secs(20));
    let attempts = w.starts("resume").len();
    assert!(attempts <= 2, "{attempts}");
    w.no_orphans();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        w.starts("resume").len(),
        attempts,
        "nothing started after shutdown"
    );
    w.hub.start();
    let resumed = live(&w.hub, &Value::Null);
    assert_eq!(resumed["session"]["session_id"], id, "{resumed}");
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// The events of `kind` the hub recorded, across all its runs.
fn told(hub: &TestHub, kind: &str) -> Vec<Value> {
    hub.events()
        .into_iter()
        .filter(|e| e["kind"] == kind)
        .collect()
}

/// A resume that the start rejects (its OMP exits before ready: no timeout, nothing to retry)
/// holds the lead, and the owner is told once, directly, in his language: the reason, that the
/// conversation is kept, `cataly chat start` after the fix, and that an update does not lift the
/// hold. `chat status` and `health` show the same text. Hub restarts (an update's path) keep it
/// held without a start and without telling him again; after the fix `chat start` resumes A.
#[test]
fn a_rejected_resume_stays_held_over_restarts_and_the_owner_is_told_once() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let (id, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    assert!(w.hub.stop().success());
    w.arm("fail", "");
    w.hub.start();
    let v = held(&w.hub, 60);
    let notice = v["notice"].as_str().unwrap_or_default().to_string();
    for part in [
        "보류",
        "원인:",
        "보존",
        id.as_str().unwrap(),
        file.as_str().unwrap(),
        "`cataly chat start`",
        "업데이트나 허브 재시작만으로는",
    ] {
        assert!(notice.contains(part), "{part}: {v}");
    }
    let notices = w.hub.until(Duration::from_secs(10), || {
        let n = told(&w.hub, "chat.held");
        (!n.is_empty()).then_some(n)
    });
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(
        notices[0]["text"].as_str().unwrap(),
        notice,
        "the same text"
    );
    let status = w.hub.cli(&["chat", "status"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains(&notice), "{status}");
    assert!(
        status.contains(&format!("target   {}", id.as_str().unwrap())),
        "{status}"
    );
    let health = w.hub.cli(&["health"]);
    let health = String::from_utf8_lossy(&health.stdout);
    assert!(
        health.contains(&notice.lines().collect::<Vec<_>>().join(" ")),
        "{health}"
    );
    let attempts = w.starts("resume").len();
    assert_eq!(attempts, 1, "a rejection is not retried");
    for _ in 0..2 {
        assert!(w.hub.stop().success());
        w.hub.start();
        let again = held(&w.hub, 30);
        assert_eq!(again["anchor"]["session_id"], id, "{again}");
        assert_eq!(again["notice"].as_str(), Some(notice.as_str()), "{again}");
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(told(&w.hub, "chat.held").len(), 1, "told only once");
        assert_eq!(
            w.starts("resume").len(),
            attempts,
            "no start until the owner acts"
        );
    }
    assert!(w.starts("fresh").len() == 1, "never a fresh lead");
    w.disarm("fail");
    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let back = live(&w.hub, &Value::Null);
    assert_eq!(back["session"]["session_id"], id, "{back}");
    assert_eq!(back["session"]["session_file"], file, "{back}");
    assert_eq!(told(&w.hub, "chat.held").len(), 1);
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// A resume still starting at 15 s tells the owner once, directly: not a failure yet, the
/// conversation and queued input kept; `chat status` shows the target, the elapsed time and the
/// attempt. Ready at 20 s binds A, and no hold is told.
#[test]
fn a_slow_resume_tells_the_owner_at_15_s_once() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    let id = first["session"]["session_id"].clone();
    assert!(w.hub.stop().success());
    w.arm("delay", "20");
    w.hub.start();
    let began = Instant::now();
    w.hub.until(Duration::from_secs(10), || {
        (!w.starts("resume").is_empty()).then_some(())
    });
    assert_eq!(told(&w.hub, "chat.slow"), Vec::<Value>::new());
    let slow = w.hub.until(Duration::from_secs(25), || {
        let n = told(&w.hub, "chat.slow");
        (!n.is_empty()).then_some(n)
    });
    let at = began.elapsed();
    assert!(at >= Duration::from_secs(15), "{at:?}");
    let text = slow[0]["text"].as_str().unwrap();
    for part in [
        "15초",
        "아직 실패가 아닙니다",
        "보존",
        id.as_str().unwrap(),
        "`cataly chat status`",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("--fresh"), "{text}");
    let status = w.hub.cli(&["chat", "status"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("startup  starting for "), "{status}");
    assert!(status.contains("attempt 1 of up to 6"), "{status}");
    assert!(
        status.contains(&format!("target   {}", id.as_str().unwrap())),
        "{status}"
    );
    let back = live(&w.hub, &Value::Null);
    assert_eq!(back["session"]["session_id"], id, "{back}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(told(&w.hub, "chat.slow").len(), 1, "once");
    assert_eq!(told(&w.hub, "chat.held"), Vec::<Value>::new());
    assert!(w.hub.stop().success());
    w.no_orphans();
}

/// Stock OMP factories run before ready; `session_start` hooks run after ready but before RPC.
/// Both must share the same startup budget and resume without issuing inference.
#[test]
fn stock_omp_delayed_factory_and_session_start_resume_the_exact_anchor() {
    if std::env::var("CATALY_CONTRACT_OMP").as_deref() != Ok("1") {
        return;
    }
    let executable = std::env::var_os("CATALY_CONTRACT_OMP_PATH")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("omp"))
                    .find(|path| path.is_file())
            })
        })
        .expect("stock OMP executable");
    for delayed in [
        "await delay();",
        "pi.on('session_start', async () => { await delay(); });",
    ] {
        let mut hub = TestHub::new("");
        let agent = hub.root.join("stock-agent");
        let work = hub.root.join("stock-work");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let model = support::model::FakeModel::start();
        std::fs::write(
            agent.join("models.yml"),
            support::model::models_yml(model.port, &["primary"]),
        )
        .unwrap();
        let extension = agent.join("extensions/delayed-start.ts");
        std::fs::create_dir_all(extension.parent().unwrap()).unwrap();
        std::fs::write(&extension, format!(
            "export default async function(pi) {{ if (!process.argv.some(a => a.startsWith('--resume'))) return; const delay = () => new Promise(resolve => setTimeout(resolve, 16000)); {delayed} }}\n"
        )).unwrap();
        hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
        hub.write_config(&format!(
            "[omp]\npath = \"{}\"\n[sessions]\nextra_flags = [\"--no-skills\", \"--no-rules\", \"--no-context-files\", \"--no-title\"]\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
            executable.display(), work.display()
        ));
        hub.start();
        let first = live(&hub, &Value::Null);
        assert!(
            hub.cli(&["chat", "send", "STOCK-ORIGINAL"])
                .status
                .success()
        );
        hub.until(Duration::from_secs(30), || {
            let view = lead_view(&hub);
            (view["sent"] == 0 && view["waiting"] == 0 && !model.seen().is_empty()).then_some(())
        });
        assert!(hub.stop().success());
        let requests = model.seen().len();
        hub.start();
        let resumed = hub.until(Duration::from_secs(50), || {
            let view = lead_view(&hub);
            (view["phase"] == "live").then_some(view)
        });
        assert_eq!(
            resumed["session"]["session_id"],
            first["session"]["session_id"]
        );
        assert_eq!(
            resumed["session"]["session_file"],
            first["session"]["session_file"]
        );
        assert_eq!(
            model.seen().len(),
            requests,
            "resume invoked model inference"
        );
        assert!(hub.stop().success());
    }
}

/// Refusing a busy stop must not cancel the bound recovery episode used by the next wake.
#[test]
fn refused_stop_preserves_recovery_for_the_next_wake() {
    let mut hub = sleepy_hub(&["ask"], "2s", "", "");
    hub.start();
    live(&hub, &Value::Null);
    assert!(hub.stop().success());
    hub.start();
    let resumed = live(&hub, &Value::Null);
    assert_eq!(resumed["recovery"]["state"], "bound");
    assert!(hub.cli(&["chat", "send", "ASK pick one"]).status.success());
    hub.until(Duration::from_secs(10), || {
        let view = lead_view(&hub);
        view["session"]["dialogs"]
            .as_array()
            .is_some_and(|dialogs| !dialogs.is_empty())
            .then_some(())
    });
    assert!(!hub.cli(&["chat", "stop"]).status.success());
    assert_eq!(lead_view(&hub)["recovery"]["state"], "bound");
    assert!(
        hub.cli(&["chat", "answer", "d1", r#"{"data":{"color":"Blue"}}"#])
            .status
            .success()
    );
    asleep(&hub);
    assert!(
        hub.cli(&["chat", "send", "AFTER-REFUSED-STOP"])
            .status
            .success()
    );
    let awake = live(&hub, &resumed["session"]["pid"]);
    assert_eq!(
        awake["session"]["session_id"],
        resumed["session"]["session_id"]
    );
    hub.until(Duration::from_secs(10), || {
        let view = lead_view(&hub);
        (view["sent"] == 0 && view["waiting"] == 0).then_some(())
    });
    assert_eq!(
        user_entries(&awake["session"]["session_file"], "AFTER-REFUSED-STOP"),
        1
    );
    assert!(hub.stop().success());
}

/// A duplicate same-target start observes the owned startup instead of cancelling it.
#[test]
fn a_duplicate_start_does_not_replace_the_owned_resume_attempt() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    assert!(w.hub.stop().success());
    w.arm("delay", "2");
    w.hub.start();
    w.hub.until(Duration::from_secs(10), || {
        (w.starts("resume").len() == 1).then_some(())
    });
    assert!(!w.hub.cli(&["chat", "start"]).status.success());
    let resumed = live(&w.hub, &first["session"]["pid"]);
    assert_eq!(
        resumed["session"]["session_id"],
        first["session"]["session_id"]
    );
    assert_eq!(w.starts("resume").len(), 1);
    assert!(w.hub.stop().success());
    w.no_orphans();
}

#[test]
fn first_failed_start_retries_when_no_conversation_was_bound() {
    let mut w = wrapped("", None);
    w.arm("fail-fresh", "");
    w.hub.start();
    held(&w.hub, 20);
    w.disarm("fail-fresh");
    let retried = w.hub.cli(&["chat", "start"]);
    assert!(retried.status.success(), "{retried:?}");
    let started = live(&w.hub, &Value::Null);
    assert!(started["anchor"]["session_id"].is_string(), "{started}");
    assert_eq!(w.starts("fresh").len(), 2);
    assert!(w.hub.stop().success());
}

/// O11: a model mismatch at a headless lead's start is reported (the event and `chat status`) and
/// the lead keeps working: it binds as usual and takes the owner's message at once.
#[test]
fn a_startup_model_mismatch_is_reported_and_the_lead_keeps_working() {
    let mut w = wrapped("", Some("1s"));
    let first = original(&mut w);
    assert!(w.hub.cli(&["chat", "stop"]).status.success());
    w.hub.fixture("omp", "model", Some("fake/other"));
    let out = w.hub.cli(&["chat", "start", "--fresh"]);
    assert!(out.status.success(), "{out:?}");
    let started = taking_input(&w.hub, &first["session"]["pid"]);
    let check = started["model_check"].as_str().unwrap_or_default();
    assert!(check.starts_with("model mismatch"), "{started}");
    assert_eq!(
        started["anchor"]["session_id"], started["session"]["session_id"],
        "it binds as usual"
    );
    let status = w.hub.cli(&["chat", "status"]);
    let printed = String::from_utf8_lossy(&status.stdout);
    assert!(
        printed.contains("model    check: model mismatch"),
        "{printed}"
    );
    w.hub.until(Duration::from_secs(10), || {
        (!told(&w.hub, "session.model_unexpected").is_empty()).then_some(())
    });
    assert_eq!(told(&w.hub, "session.fenced"), Vec::<Value>::new());
    assert!(
        w.hub
            .cli(&["chat", "send", "ON-ANOTHER-MODEL"])
            .status
            .success()
    );
    w.hub.until(Duration::from_secs(10), || {
        (user_entries(&started["session"]["session_file"], "ON-ANOTHER-MODEL") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
}

/// A resume on another model is a bound startup: its recovery episode ends, so a later exit gets
/// a fresh retry window instead of the old one.
#[test]
fn a_resume_on_another_model_ends_its_recovery_episode() {
    let mut w = wrapped("", None);
    let first = original(&mut w);
    assert!(w.hub.cli(&["chat", "stop"]).status.success());
    w.hub.fixture("omp", "model", Some("fake/other"));
    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let resumed = taking_input(&w.hub, &first["session"]["pid"]);
    assert!(resumed["model_check"].is_string(), "{resumed}");
    let episode: String = store(&w.hub)
        .query_row(
            "SELECT state FROM startup_episodes WHERE target = 'lead'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(episode, "bound");
    assert!(w.hub.stop().success());
}

/// HOST req. 27 with a thinking suffix: a fresh install whose bridge matches the hub verifies
/// `fake/primary:high` (OMP runs `fake/primary` at high) and delivers. With a bridge older than the
/// hub the model is unverified at once, without a retry; the lead keeps working (O11), and the owner
/// is told once, in his language, with the fix and where the check shows, also over hub restarts.
#[test]
fn a_suffixed_model_verifies_and_an_old_bridge_is_reported_unverified_once() {
    let mut w = wrapped("", None);
    w.hub.write_config(
        &w.config
            .replace("\"fake/primary\"", "\"fake/primary:high\""),
    );
    let first = original(&mut w);
    assert_eq!(first["session"]["input_blocked"], false, "{first}");
    assert_eq!(first["session"]["model"], "fake/primary", "{first}");

    assert!(w.hub.cli(&["chat", "stop"]).status.success());
    w.hub.fixture("omp", "old-bridge", Some(""));
    let asked = std::time::Instant::now();
    let out = w.hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let started = taking_input(&w.hub, &first["session"]["pid"]);
    assert!(
        asked.elapsed() < Duration::from_secs(15),
        "no deadline spent"
    );
    let check = started["model_check"].as_str().unwrap_or_default();
    assert!(check.starts_with("model unverified"), "{started}");
    assert_eq!(w.starts("resume").len(), 1, "never retried");
    let notices = w.hub.until(Duration::from_secs(10), || {
        let n = told(&w.hub, "session.model_unverified");
        (!n.is_empty()).then_some(n)
    });
    let text = notices[0]["text"].as_str().unwrap();
    for part in [
        "`cataly update`",
        "`cataly chat start`",
        "`cataly chat status`",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("accept-model"), "{text}");
    assert_eq!(told(&w.hub, "chat.held"), Vec::<Value>::new());
    assert!(
        w.hub
            .cli(&["chat", "send", "UNVERIFIED-WORKS"])
            .status
            .success()
    );
    w.hub.until(Duration::from_secs(10), || {
        (user_entries(&started["session"]["session_file"], "UNVERIFIED-WORKS") == 1).then_some(())
    });
    for _ in 0..2 {
        assert!(w.hub.stop().success());
        w.hub.start();
        taking_input(&w.hub, &Value::Null);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(
            told(&w.hub, "session.model_unverified").len(),
            1,
            "told only once"
        );
    }
    assert!(w.hub.stop().success());
}

/// A lead whose extension never connects is not a failed start: when the shared deadline has
/// almost run out, the session binds with its model unverified, without a retry, and keeps
/// working (O11); the owner is told once (also after a hub restart finds it again) with the fix.
#[test]
fn a_lead_whose_bridge_never_connects_is_bound_working_and_told_once() {
    let mut w = wrapped("", None);
    w.hub.fixture("omp", "no-bridge", Some(""));
    w.hub.start();
    let bound = |hub: &TestHub| {
        hub.until(Duration::from_secs(90), || {
            let v = lead_view(hub);
            (v["phase"] == "live"
                && v["session"]["pid"].is_u64()
                && v["session"]["input_blocked"] == false)
                .then_some(v)
        })
    };
    let started = bound(&w.hub);
    let check = started["model_check"].as_str().unwrap_or_default();
    assert!(
        check.starts_with("model unverified") && check.contains("didn't connect"),
        "{started}"
    );
    assert_eq!(w.starts("fresh").len(), 1, "never retried");
    let notices = w.hub.until(Duration::from_secs(10), || {
        let n = told(&w.hub, "session.model_unverified");
        (!n.is_empty()).then_some(n)
    });
    let text = notices[0]["text"].as_str().unwrap();
    for part in ["`cataly update`", "`cataly chat status`"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let file = started["session"]["session_file"].clone();
    assert!(
        w.hub
            .cli(&["chat", "send", "WITHOUT-BRIDGE"])
            .status
            .success()
    );
    w.hub.until(Duration::from_secs(10), || {
        (user_entries(&file, "WITHOUT-BRIDGE") == 1).then_some(())
    });
    assert!(w.hub.stop().success());
    w.hub.start();
    let again = bound(&w.hub);
    assert_eq!(
        again["session"]["session_id"], started["session"]["session_id"],
        "{again}"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        told(&w.hub, "session.model_unverified").len(),
        1,
        "told only once"
    );
    assert!(w.hub.stop().success());
}

fn store(hub: &TestHub) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// The lead's episode for `session` as an earlier start left it: `state`, begun two hours ago with
/// its 300 s window, no retry spent. Returns when it began.
fn left_episode(db: &rusqlite::Connection, session: &Value, state: &str) -> i64 {
    let began = now_ms() - 7_200_000;
    db.execute(
        "INSERT INTO startup_episodes(target, session_id, started_ms, deadline_ms, state) \
         VALUES ('lead', ?1, ?2, ?2 + 300000, ?3) ON CONFLICT(target) DO UPDATE SET \
         session_id = excluded.session_id, state = excluded.state, started_ms = excluded.started_ms, \
         deadline_ms = excluded.deadline_ms, retries = 0, next_ms = NULL, detail = NULL",
        rusqlite::params![session.as_str().unwrap(), began, state],
    )
    .unwrap();
    began
}

fn lead_episode(db: &rusqlite::Connection) -> (String, i64) {
    db.query_row(
        "SELECT state, started_ms FROM startup_episodes WHERE target = 'lead'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// The owner's 0.2.8 morning: an upgrade's start left the lead's episode active and the hub held
/// the lead at start; the hold was lifted without an owner start (as migration 0013 does), and the
/// lead slept on its conversation. Long after that episode's window an owner message wakes it: the
/// wake begins a fresh episode, resumes the same conversation and delivers the message.
#[test]
fn a_wake_after_a_lifted_hold_begins_a_fresh_episode_and_delivers() {
    let mut hub = sleepy_hub(&[], "2s", "", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    let (session, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    asleep(&hub);
    assert!(hub.stop().success());
    let db = store(&hub);
    db.execute(
        "UPDATE lead_anchor SET hold = 'ambiguous lead binding history'",
        [],
    )
    .unwrap();
    let old = left_episode(&db, &session, "active");
    hub.start();
    held(&hub, 20);
    let status = hub.cli(&["chat", "status"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains("Cataly   held (Cataly's conversation is recorded in more than one"),
        "{status}"
    );
    assert!(
        !status.contains("ambiguous lead binding"),
        "no raw reason: {status}"
    );
    assert!(hub.stop().success());
    db.execute("UPDATE lead_anchor SET hold = NULL", [])
        .unwrap();
    hub.start();
    asleep(&hub);
    assert_eq!(lead_episode(&db), ("active".into(), old), "not read yet");

    assert!(
        hub.cli(&["chat", "send", "WAKE-AFTER-HOLD"])
            .status
            .success()
    );
    let woke = live(&hub, &first["session"]["pid"]);
    assert_eq!(woke["session"]["session_id"], session, "{woke}");
    assert_eq!(woke["session"]["session_file"], file, "{woke}");
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-AFTER-HOLD") == 1).then_some(())
    });
    let (state, began) = lead_episode(&db);
    assert_eq!(state, "bound");
    assert!(began > old, "a fresh episode");
    assert!(hub.stop().success());
}

/// An episode that ended long ago is nobody's recovery: whether it ended bound or an older start
/// left it active past its window, the next automatic start begins a fresh one, and a crash exit
/// of the bound lead retries normally. The episode is written while the hub is stopped: the hub's
/// store writer does not wait for another writer.
#[test]
fn a_crash_exit_long_after_the_episode_ended_retries_normally() {
    for ended in ["bound", "active"] {
        let mut w = wrapped("", None);
        w.hub.start();
        let started = live(&w.hub, &Value::Null);
        assert!(w.hub.stop().success());
        let db = store(&w.hub);
        let old = left_episode(&db, &started["session"]["session_id"], ended);
        w.hub.start();
        let first = live(&w.hub, &started["session"]["pid"]);
        kill(&first["session"]["pid"]);
        let again = w.hub.until(Duration::from_secs(20), || {
            let v = lead_view(&w.hub);
            assert_ne!(v["phase"], "held", "{ended}: {v}");
            let pid = &v["session"]["pid"];
            (v["phase"] == "live" && pid.is_u64() && pid != &first["session"]["pid"]).then_some(v)
        });
        assert_eq!(
            again["session"]["session_id"], first["session"]["session_id"],
            "{ended}: {again}"
        );
        let (state, began) = lead_episode(&db);
        assert_eq!(state, "bound", "{ended}");
        assert!(began > old, "{ended}: a fresh episode");
        assert!(w.hub.stop().success());
        w.no_orphans();
    }
}

/// The owner's 0.2.7 afternoon (hub.log, 28 Nov 08:59:21 and 09:02:52 UTC), after a manual store
/// repair left the anchor's binding naming another ID than the anchored session: a wake chose that
/// session, admitted the recovery episode, then refused it in a second lookup by session ID ("no
/// proven binding … to resume"), leaving the episode open. Coming back every 30 s, it held the
/// lead 211 s later for "no startup and cleanup budget remaining" with nothing attempted. The
/// resume takes its runtime from the target it chose: the wake resumes it and delivers.
#[test]
fn a_wake_resumes_the_target_it_chose_without_a_second_lookup() {
    let mut hub = sleepy_hub(&[], "2s", "", "");
    hub.start();
    let first = live(&hub, &Value::Null);
    let (session, file) = (
        first["session"]["session_id"].clone(),
        first["session"]["session_file"].clone(),
    );
    asleep(&hub);
    assert!(hub.stop().success());
    let db = store(&hub);
    db.execute(
        "UPDATE lead_bindings SET session_id = 'repaired' \
         WHERE handle = (SELECT handle FROM lead_anchor)",
        [],
    )
    .unwrap();
    hub.start();
    asleep(&hub);

    assert!(
        hub.cli(&["chat", "send", "WAKE-AFTER-REPAIR"])
            .status
            .success()
    );
    let woke = live(&hub, &first["session"]["pid"]);
    assert_eq!(woke["session"]["session_id"], session, "{woke}");
    hub.until(Duration::from_secs(20), || {
        (user_entries(&file, "WAKE-AFTER-REPAIR") == 1).then_some(())
    });
    assert_eq!(lead_episode(&db).0, "bound");
    assert!(hub.stop().success());
}

/// A fake OMP lead whose messages containing FALLBACK fail with reason and move to fake/backup.
fn fallback_hub(reason: &str, model_settings: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns"] {
        hub.fixture("omp", f, Some(""));
    }
    hub.fixture("omp", "fallback", Some(reason));
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\n{model_settings}cwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    hub
}

fn fallen_back(reason: &str) -> (TestHub, Value) {
    let mut hub = fallback_hub(reason, "model = \"fake/primary\"\n");
    hub.start();
    live(&hub, &Value::Null);
    assert!(
        hub.cli(&["chat", "send", "FALLBACK please"])
            .status
            .success()
    );
    let fallen = settled(&hub, |v| v["session"]["fallback"].is_object());
    assert_eq!(fallen["session"]["model"], "fake/backup", "{fallen}");
    assert_eq!(fallen["session"]["requested_model"], "fake/primary");
    (hub, fallen)
}

/// The lead's view once its inbox is empty, its session idle and `also` holds.
fn settled(hub: &TestHub, also: impl Fn(&Value) -> bool) -> Value {
    hub.until(Duration::from_secs(20), || {
        let v = lead_view(hub);
        (v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle" && also(&v))
            .then_some(v)
    })
}

/// The models (`provider/id`) that answered the user entries containing `marker`, in order.
fn answered_by(file: &Value, marker: &str) -> Vec<String> {
    let text = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    let mut asked = false;
    let mut models = Vec::new();
    for entry in text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
    {
        let message = &entry["message"];
        if message["role"] == "user" {
            asked = entry.to_string().contains(marker);
        } else if asked && message["role"] == "assistant" {
            asked = false;
            models.push(format!(
                "{}/{}",
                message["provider"].as_str().unwrap(),
                message["model"].as_str().unwrap()
            ));
        }
    }
    models
}

/// A refusal of one message moves the lead to the fallback, which stock OMP keeps for good. The
/// owner is told why and that it ends at the next turn; `chat status` names the configured model
/// with the fallback. The next owner message runs on the configured model, and the owner is told.
#[test]
fn a_refusal_fallback_ends_at_the_next_turn() {
    let (mut hub, fallen) = fallen_back("Refusal (cyber): Cyber safeguards flagged this message.");
    let file = fallen["session"]["session_file"].clone();
    // The fake wrote the move as stock OMP 19.4 does.
    let entries = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
    assert!(
        entries
            .lines()
            .any(|l| l.contains("\"type\":\"model_change\"")
                && l.contains("\"role\":\"fallback\"")
                && l.contains("\"trigger\":\"request-error\"")),
        "{entries}"
    );
    assert_eq!(fallen["session"]["fallback"]["limit"], false, "{fallen}");
    let status = String::from_utf8(hub.cli(&["chat", "status"]).stdout).unwrap();
    assert!(
        status.contains("on fake/primary (on fallback: fake/backup, Refusal (cyber)), status idle"),
        "{status}"
    );
    assert!(
        status.contains("fallback Request failed: Refusal (cyber): Cyber safeguards flagged this message.; back at its next turn"),
        "{status}"
    );
    let fell = hub.until(Duration::from_secs(10), || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "session.fallback")
    });
    assert_eq!(
        fell["text"],
        "Cataly session fell back from fake/primary to fake/backup until its next turn: \
         Request failed: Refusal (cyber): Cyber safeguards flagged this message."
    );
    assert!(hub.cli(&["chat", "send", "NEXT-TURN"]).status.success());
    let back = settled(&hub, |v| {
        answered_by(&v["session"]["session_file"], "NEXT-TURN").len() == 1
    });
    assert_eq!(back["session"]["model"], "fake/primary", "{back}");
    assert!(back["session"]["fallback"].is_null(), "{back}");
    assert_eq!(answered_by(&file, "FALLBACK please"), ["fake/backup"]);
    assert_eq!(answered_by(&file, "NEXT-TURN"), ["fake/primary"]);
    let restored: Vec<Value> = hub
        .events()
        .into_iter()
        .filter(|e| e["kind"] == "session.fallback_recovered")
        .collect();
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(
        restored[0]["text"],
        "Cataly session is back on fake/primary"
    );
    assert!(hub.stop().success());
}

#[test]
fn refusal_fallback_after_resume_restores_the_saved_thinking_override() {
    const PRIMARY: &str = "fake/primary:q4:high";
    for (configured, effective) in [("xhigh", "xhigh"), ("auto", "medium")] {
        // This is how the panel saves a literal model ID and an independent effort selection.
        let mut hub = fallback_hub(
            "Refusal (cyber)",
            &format!("model = \"{PRIMARY}\"\nthinking = \"{configured}\"\n"),
        );
        hub.fixture("omp", "literal", Some(PRIMARY));
        hub.fixture("omp", "fallback-thinking", Some("low"));

        hub.start();
        let first = live(&hub, &Value::Null);
        assert!(hub.cli(&["chat", "stop"]).status.success());
        assert!(hub.cli(&["chat", "start"]).status.success());
        let resumed = live(&hub, &first["session"]["pid"]);
        assert_eq!(
            resumed["session"]["session_id"],
            first["session"]["session_id"]
        );
        assert_eq!(resumed["session"]["thinking"], effective, "{resumed}");
        assert_eq!(resumed["session"]["input_blocked"], false, "{resumed}");

        assert!(
            hub.cli(&["chat", "send", "FALLBACK please"])
                .status
                .success()
        );
        let fallen = settled(&hub, |v| v["session"]["fallback"].is_object());
        assert_eq!(fallen["session"]["thinking"], "low", "{fallen}");
        assert!(hub.cli(&["chat", "send", "RESTORED-TURN"]).status.success());
        let back = settled(&hub, |v| {
            !answered_by(&v["session"]["session_file"], "RESTORED-TURN").is_empty()
        });
        let session = &back["session"];
        assert_eq!(session["model"], PRIMARY, "{session}");
        assert_eq!(session["thinking"], effective, "{session}");
        assert!(session["fallback"].is_null(), "{session}");
        assert_eq!(
            answered_by(&session["session_file"], "RESTORED-TURN"),
            [PRIMARY]
        );

        let log = std::fs::read_to_string(session["session_file"].as_str().unwrap()).unwrap();
        let effort = log
            .lines()
            .rev()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|entry| entry["type"] == "thinking_level_change")
            .unwrap();
        assert_eq!(effort["configured"], configured, "{effort}");
        assert!(hub.stop().success());
    }
}

/// A rate limit makes the configured model unavailable: the fallback stays for the next turn, as
/// OMP's cooldown holds it, and no model change is sent.
#[test]
fn a_rate_limit_fallback_keeps_its_cooldown() {
    let (mut hub, fallen) = fallen_back(
        "429 rate_limit_error: This request would exceed your account's rate limit. Please try again later.",
    );
    let file = fallen["session"]["session_file"].clone();
    assert_eq!(fallen["session"]["fallback"]["limit"], true, "{fallen}");
    let status = String::from_utf8(hub.cli(&["chat", "status"]).stdout).unwrap();
    assert!(
        status.contains(
            "on fake/primary (on fallback: fake/backup, usage or rate limit), status idle"
        ),
        "{status}"
    );
    assert!(
        status.contains("; OMP controls the return under your retry settings"),
        "{status}"
    );
    let fell = hub.until(Duration::from_secs(10), || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "session.fallback")
    });
    assert!(
        fell["text"]
            .as_str()
            .unwrap()
            .starts_with("Cataly session fell back from fake/primary to fake/backup until OMP returns under your retry settings: "),
        "{fell}"
    );
    assert!(hub.cli(&["chat", "send", "NEXT-TURN"]).status.success());
    let kept = settled(&hub, |v| {
        answered_by(&v["session"]["session_file"], "NEXT-TURN").len() == 1
    });
    assert_eq!(kept["session"]["model"], "fake/backup", "{kept}");
    assert_eq!(answered_by(&file, "NEXT-TURN"), ["fake/backup"]);
    assert!(
        !hub.event_kinds()
            .iter()
            .any(|k| k == "session.fallback_recovered"),
        "no return before the cooldown"
    );
    assert!(hub.stop().success());
}
