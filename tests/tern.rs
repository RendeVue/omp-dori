//! The terminal runtime through the real hub (milestone 6): the Tern stand-in
//! (`tests/support/fake-tern`) runs the block's command line in a pseudo-terminal, the fake OMP in
//! its TUI mode records what it was given, and this test plays the OMP side of the bridge.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::{TestHub, output_of};

/// The OMP side of one bridge connection.
struct Bridge {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Bridge {
    fn connect(socket: &Path) -> Self {
        let writer = UnixStream::connect(socket).unwrap();
        writer
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        Self {
            reader,
            writer,
            next: 0,
        }
    }

    fn send(&mut self, method: &str, params: &Value) -> u64 {
        self.next += 1;
        let line = json!({ "v": 1, "id": self.next, "method": method, "params": params });
        writeln!(self.writer, "{line}").unwrap();
        self.next
    }

    fn line(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.reader.read_line(&mut line).unwrap() > 0,
            "bridge closed"
        );
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send(method, params);
        loop {
            let msg = self.line();
            if msg["id"] == id {
                return msg["ok"].clone();
            }
        }
    }

    /// The next hub command; `state` readbacks are answered from `state` on the way.
    fn command(&mut self, state: &Value) -> Value {
        loop {
            let cmd = self.line()["item"]["cmd"].clone();
            if cmd["op"] == "state" {
                self.reply(&cmd, state.clone());
            } else if !cmd.is_null() {
                return cmd;
            }
        }
    }

    fn reply(&mut self, cmd: &Value, mut fields: Value) {
        fields["n"] = cmd["n"].clone();
        self.send("bridge.reply", &fields);
    }

    /// An accepted hello: the welcome, after the start's read-only `model.resolve` is answered as
    /// stock OMP resolves `fake/primary` (no thinking suffix).
    fn accept(&mut self, hello: &Value) -> Value {
        let welcome = self.request("bridge.hello", hello);
        loop {
            let cmd = self.line()["item"]["cmd"].clone();
            if cmd["op"] == "model.resolve" {
                assert_eq!(cmd["selector"], "fake/primary", "{cmd}");
                let thinking = json!({ "requested": null, "observed": "high" });
                let resolution = json!({ "version": 1, "selector": cmd["selector"],
                    "provider": "fake", "id": "primary", "thinking": thinking });
                self.reply(&cmd, json!({ "model_resolution": resolution }));
                return welcome;
            }
            assert!(cmd.is_null(), "a command before the model check: {cmd}");
        }
    }

    fn event(&mut self, session: &str, kind: &str, fields: &Value) {
        let mut params = json!({ "session": session, "kind": kind });
        params
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.send("bridge.event", &params);
    }
}

fn hello(token: &str, session: &str, file: &Path, pid: u64) -> Value {
    json!({ "ext": 1, "token": token, "session": session, "file": file, "pid": pid, "agent": "main",
        "idle": true, "model": "fake/primary", "model_resolution_version": 1 })
}

/// Appends the custom message OMP writes for a delivery to a session file.
fn write_entry(file: &Path, text: &str, id: &str) {
    let entry = json!({ "type": "custom_message", "customType": "cataly-delivery", "content": text,
        "display": true, "details": { "delivery": id } });
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)
        .unwrap();
    writeln!(f, "{entry}").unwrap();
}

/// Writes the config with `runtime`, the fake OMP and `tern` as the Tern executable.
fn configure(hub: &TestHub, runtime: &str, tern: &Path) -> PathBuf {
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[sessions]\nruntime = \"{runtime}\"\ntern = \"{}\"\n\
         [lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        hub.root.join("bin/omp").display(),
        tern.display(),
        work.display()
    ));
    work
}

fn hub_on(runtime: &str, tern: Option<&Path>) -> (TestHub, PathBuf) {
    let mut hub = TestHub::new("");
    hub.install_fake("omp");
    // The probe's health check needs the fake's rpc-ui peer; the block runs its TUI mode.
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "tui", Some(""));
    let tern = tern.map_or_else(|| hub.install_fake("tern"), Path::to_path_buf);
    let work = configure(&hub, runtime, &tern);
    hub.start();
    (hub, work)
}

fn tern_hub(tern: Option<&Path>) -> (TestHub, PathBuf) {
    hub_on("tern", tern)
}

/// The first block the fake OMP recorded: what the bridge in it would present.
fn block_of(hub: &TestHub) -> Value {
    nth_block(hub, 0)
}

/// Block `n` (from 0) the fake OMP recorded.
fn nth_block(hub: &TestHub, n: usize) -> Value {
    let tui = hub.root.join("bin/omp-data/tui.jsonl");
    let started = Instant::now();
    loop {
        let text = std::fs::read_to_string(&tui).unwrap_or_default();
        if let Some(Ok(v)) = text.lines().nth(n).map(serde_json::from_str) {
            return v;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no block {n}: {}",
            hub.json(&["chat", "status", "--json"])
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Check 3: a delivery found in another session's file is never resent; the owner is told once.
fn misdelivery(hub: &TestHub, bridge: &mut Bridge, (file1, file2): (&Path, &Path), idle: &Value) {
    let mut sending = hub
        .command(&["chat", "send", "hello three"])
        .spawn()
        .unwrap();
    let cmd = bridge.command(idle);
    let lost_id = cmd["id"].as_str().unwrap().to_string();
    write_entry(file2, cmd["text"].as_str().unwrap(), &lost_id);
    bridge.reply(&cmd, json!({ "sent": true }));
    bridge.event("s2", "session_switch", &json!({ "file": file2 }));
    bridge.event("s2", "agent_end", &json!({ "will_continue": false }));
    let count = || {
        hub.events()
            .iter()
            .filter(|e| e.to_string().contains("misdelivered"))
            .count()
    };
    hub.until(Duration::from_secs(30), || (count() > 0).then_some(()));
    bridge.event("s2", "agent_end", &json!({ "will_continue": false }));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(count(), 1);
    assert!(sending.wait().unwrap().success());
    let text = std::fs::read_to_string(file1).unwrap();
    assert!(!text.contains(&lost_id), "resent into the target");
}

/// Acceptance checks 1, 2 and 3 and the tern wake latency.
#[test]
fn tern_lead_is_opened_in_a_block_and_controlled_through_the_bridge() {
    let (hub, work) = tern_hub(None);
    let block = block_of(&hub);
    // Check 1: Tern ran OMP's TUI in a terminal with the token, without rpc flags.
    assert_eq!(block["tty"], "yes", "{block}");
    let args = block["args"].as_str().unwrap();
    assert!(
        args.contains("--model=fake/primary") && !args.contains("rpc-ui"),
        "{args}"
    );
    let calls = std::fs::read_to_string(hub.root.join("bin/tern-data/calls.log")).unwrap();
    assert!(calls.starts_with("new tab --json --cwd"), "{calls}");
    let token = block["token"].as_str().unwrap().to_string();
    let pid = block["pid"].as_u64().unwrap();
    let (file1, file2) = (work.join("s1.jsonl"), work.join("s2.jsonl"));
    std::fs::write(&file1, "").unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let welcome = bridge.accept(&hello(&token, "s1", &file1, pid));
    assert_eq!(
        (welcome["role"].as_str(), welcome["tern"].as_bool()),
        (Some("lead"), Some(true))
    );
    let key = welcome["key"].as_str().unwrap().to_string();
    // A nested OMP inherits the used token and is told none.
    let mut nested = Bridge::connect(&hub.socket());
    let refused = nested.request("bridge.hello", &hello(&token, "s9", &file1, pid + 1));
    assert_eq!(refused["role"], "none", "{refused}");
    let live = hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live").then_some(v)
    });
    assert_eq!(live["session"]["session_id"], "s1", "{live}");

    // Check 2: a wake goes through the bridge and is confirmed from the session file.
    let idle = json!({ "idle": true, "session": "s1", "file": file1 });
    let asked = Instant::now();
    let send = |text: &str| hub.command(&["chat", "send", text]).spawn().unwrap();
    let mut sending = send("hello one");
    let cmd = bridge.command(&idle);
    let at_bridge = asked.elapsed();
    assert_eq!(
        (cmd["op"].as_str(), cmd["mode"].as_str()),
        (Some("deliver"), Some("wake"))
    );
    let id = cmd["id"].as_str().unwrap().to_string();
    write_entry(&file1, cmd["text"].as_str().unwrap(), &id);
    bridge.reply(&cmd, json!({ "sent": true }));
    bridge.event("s1", "agent_start", &json!({}));
    let wake = asked.elapsed();
    bridge.event("s1", "agent_end", &json!({ "will_continue": false }));
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["sent"] == 0 && v["waiting"] == 0).then_some(())
    });
    eprintln!(
        "MEASURE tern_wake_cli_to_bridge_ms={} tern_wake_cli_to_agent_start_ms={}",
        at_bridge.as_millis(),
        wake.as_millis()
    );

    // During a user's session switch the delivery is refused "not current" and kept pending.
    assert!(sending.wait().unwrap().success());
    let mut sending = send("hello two");
    let cmd = bridge.command(&idle);
    bridge.reply(&cmd, json!({ "refused": "not current" }));
    hub.until(Duration::from_secs(20), || {
        let inbox = hub.json(&["chat", "inbox", "--json"]).to_string();
        inbox.contains("hello two").then_some(())
    });
    bridge.event("s1", "agent_end", &json!({ "will_continue": false }));
    let again = bridge.command(&idle);
    assert!(
        again["text"].as_str().unwrap().contains("hello two"),
        "{again}"
    );
    write_entry(
        &file1,
        again["text"].as_str().unwrap(),
        again["id"].as_str().unwrap(),
    );
    bridge.reply(&again, json!({ "sent": true }));
    bridge.event("s1", "agent_end", &json!({ "will_continue": false }));
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["sent"] == 0 && v["waiting"] == 0).then_some(())
    });

    assert!(sending.wait().unwrap().success());
    misdelivery(&hub, &mut bridge, (&file1, &file2), &idle);

    // The same process reconnects with its key; another process with that key is refused.
    drop(bridge);
    let mut other = Bridge::connect(&hub.socket());
    let refused = other.request(
        "bridge.hello",
        &json!({ "ext": 1, "key": key, "session": "s2", "file": file2, "pid": pid + 7, "agent": "main" }),
    );
    assert_eq!(refused["role"], "none", "{refused}");
    let mut back = Bridge::connect(&hub.socket());
    let restored = back.request(
        "bridge.hello",
        &json!({ "ext": 1, "key": key, "session": "s2", "file": file2, "pid": pid, "agent": "main",
            "idle": true, "model": "fake/primary" }),
    );
    assert_eq!(restored["role"], "lead", "{restored}");
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

/// Returning from a lane restores the original terminal port, including remote delivery.
#[test]
fn a_return_to_the_tern_lead_reattaches_its_port() {
    let (hub, work) = tern_hub(None);
    let block = block_of(&hub);
    let token = block["token"].as_str().unwrap();
    let pid = block["pid"].as_u64().unwrap();
    let file = work.join("s1.jsonl");
    std::fs::write(&file, "").unwrap();
    let file = std::fs::canonicalize(file).unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    assert_eq!(bridge.accept(&hello(token, "s1", &file, pid))["tern"], true);
    hub.until(Duration::from_secs(20), || {
        let status = hub.json(&["chat", "status", "--json"]);
        (status["phase"] == "live" && status["sent"] == 0 && status["waiting"] == 0).then_some(())
    });

    // Keep the live lead in Tern; the destination lane has no terminal port of its own. Its
    // headless session confirms the kickoff, so no unconfirmed-start alert trails the owner's message.
    hub.fixture("omp", "turns", Some(""));
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[sessions]\nruntime = \"headless\"\ntern = \"{}\"\n\
         [lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n\
         [lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        hub.root.join("bin/omp").display(),
        hub.root.join("bin/tern").display(),
        work.display(),
        work.display(),
    ));
    assert!(hub.cli(&["config", "reload"]).status.success());
    hub.call(
        "lane",
        json!({"op":"open","key":"switch-lane","title":"Switch lane","brief":"Inspect only.",
            "look_only":true,"checks":[{"kind":"command","argv":["true"]}]}),
    )
    .unwrap();
    let lane = hub.until(Duration::from_secs(20), || {
        let lanes = hub.json(&["status", "work", "--json"]);
        lanes
            .as_array()
            .unwrap()
            .iter()
            .find(|lane| lane["session_id"].is_string())
            .cloned()
    });
    let away = bridge.request(
        "bridge.switch",
        &json!({
            "session": lane["session_id"], "file": lane["session_file"], "reason": "resume",
        }),
    );
    assert_eq!(away["role"], "lane", "{away}");
    assert_eq!(away["tern"], false, "{away}");
    let back = bridge.request(
        "bridge.switch",
        &json!({
            "session": "s1", "file": file, "reason": "resume",
        }),
    );
    assert_eq!(back["role"], "lead", "{back}");
    assert_eq!(back["tern"], true, "{back}");

    let idle = json!({"idle":true,"session":"s1","file":file});
    let mut sending = hub
        .command(&["chat", "send", "after return"])
        .spawn()
        .unwrap();
    // Lane notifications may arrive before the owner's message; confirm every delivery.
    let started = Instant::now();
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the owner's message was not delivered after returning to the lead"
        );
        let cmd = bridge.command(&idle);
        assert_eq!(cmd["op"], "deliver", "{cmd}");
        assert_eq!(cmd["session"], "s1", "{cmd}");
        let text = cmd["text"].as_str().unwrap();
        let owner_message = text.contains("after return");
        write_entry(&file, text, cmd["id"].as_str().unwrap());
        bridge.reply(&cmd, json!({"sent":true}));
        bridge.event("s1", "agent_start", &json!({}));
        bridge.event("s1", "agent_end", &json!({"will_continue":false}));
        if owner_message {
            break;
        }
    }
    assert!(sending.wait().unwrap().success());
    hub.until(Duration::from_secs(20), || {
        let status = hub.json(&["chat", "status", "--json"]);
        (status["sent"] == 0 && status["waiting"] == 0).then_some(())
    });
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

#[test]
fn a_pending_continuation_reconnects_before_replaying_its_switch() {
    let (hub, work) = tern_hub(None);
    let block = block_of(&hub);
    let token = block["token"].as_str().unwrap();
    let pid = block["pid"].as_u64().unwrap();
    let file = work.join("s1.jsonl");
    std::fs::write(&file, "").unwrap();
    let file = std::fs::canonicalize(file).unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let mut key = bridge.accept(&hello(token, "s1", &file, pid))["key"].clone();
    hub.until(Duration::from_secs(20), || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    for (reason, reached_hub) in [("new", false), ("fork", true), ("session_branch", false)] {
        let file = work.join(format!("{reason}.jsonl"));
        std::fs::write(&file, "").unwrap();
        let file = std::fs::canonicalize(file).unwrap();
        let change = json!({"session":reason,"file":file,"reason":reason});
        if reached_hub {
            assert_eq!(bridge.request("bridge.switch", &change)["role"], "lead");
        }
        drop(bridge);
        // A continuation hint never exempts the reconnect from its process check.
        let mut other = Bridge::connect(&hub.socket());
        let refused = other.request(
            "bridge.hello",
            &json!({
                "ext":1,"key":key,"session":reason,"file":file,"pid":pid + 7,
                "agent":"main","continuation":reason,
            }),
        );
        assert_eq!(refused["role"], "none", "{refused}");
        bridge = Bridge::connect(&hub.socket());
        let welcome = bridge.request(
            "bridge.hello",
            &json!({
                "ext":1,"key":key,"session":reason,"file":file,"pid":pid,
                "agent":"main","continuation":reason,"idle":true,"model":"fake/primary",
                "model_resolution_version":1,
            }),
        );
        assert_eq!(welcome["role"], "lead", "{welcome}");
        assert_eq!(welcome["tern"], true, "{welcome}");
        key = welcome["key"].clone();
        assert_eq!(bridge.request("bridge.switch", &change)["role"], "lead");
    }
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

/// A compaction's recap waits for a delivery still in flight to the lead, whose reply only the
/// bridge connection reads: 0.2.2 waited for the recap on that connection, read nothing more, and
/// the delivery was in doubt after 10 s (CI, slow Intel macOS, on the first wake after a start).
/// Here the recap is asked for while a wake awaits its reply; the reply is read and the wake
/// confirmed.
#[test]
fn a_recap_never_holds_the_bridge_from_reading_replies() {
    let (hub, work) = tern_hub(None);
    let block = block_of(&hub);
    let (token, pid) = (
        block["token"].as_str().unwrap(),
        block["pid"].as_u64().unwrap(),
    );
    let file = work.join("s1.jsonl");
    std::fs::write(&file, "").unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let welcome = bridge.accept(&hello(token, "s1", &file, pid));
    assert_eq!(welcome["role"], "lead", "{welcome}");
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live" && v["sent"] == 0 && v["waiting"] == 0).then_some(())
    });
    let idle = json!({ "idle": true, "session": "s1", "file": file });
    let mut sending = hub.command(&["chat", "send", "hello"]).spawn().unwrap();
    let cmd = bridge.command(&idle);
    assert_eq!(cmd["op"], "deliver", "{cmd}");
    bridge.event("s1", "session_compact", &json!({ "seq": 1 }));
    std::thread::sleep(Duration::from_millis(500));
    let id = cmd["id"].as_str().unwrap().to_string();
    write_entry(&file, cmd["text"].as_str().unwrap(), &id);
    bridge.reply(&cmd, json!({ "sent": true }));
    bridge.event("s1", "agent_start", &json!({}));
    bridge.event("s1", "agent_end", &json!({ "will_continue": false }));
    assert!(sending.wait().unwrap().success());
    hub.until(Duration::from_secs(30), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["sent"] == 0).then_some(())
    });
    let log = std::fs::read_to_string(hub.state().join("logs/hub.log")).unwrap();
    assert!(!log.contains("delivery in doubt"), "{log}");
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

/// Check 6: with `tern` configured and its executable missing, starts are refused with a hint.
#[test]
fn a_missing_tern_executable_refuses_starts_with_an_install_hint() {
    let (hub, _work) = tern_hub(Some(Path::new("/nonexistent/tern")));
    let text = hub.until(Duration::from_secs(20), || {
        let out = hub.cli(&["chat", "start"]);
        assert!(!out.status.success());
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (!text.contains("not been probed")).then_some(text)
    });
    assert!(text.contains("install Tern"), "{text}");
}

/// Safety finding 7: OMP gives a tern session's bridge no usage-limit view, so a tern lane is
/// refused while the account limits report paid extra usage for its model's provider, and while
/// they cannot be read; nothing is started and no lane is recorded.
#[test]
fn a_tern_lane_is_refused_while_its_provider_reports_extra_usage() {
    let mut hub = TestHub::new("");
    hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "tui", Some(""));
    let tern = hub.install_fake("tern");
    let work = configure(&hub, "tern", &tern);
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{text}[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        work.display()
    ));
    let limit = |id: &str, window: &str, unit: &str| {
        json!({ "id": id, "label": id, "scope": { "provider": "fake", "windowId": window },
                "amount": { "used": 1, "limit": 10, "unit": unit } })
    };
    let usage = |limits: Value| {
        json!({ "generatedAt": 1, "reports": [{ "provider": "fake", "limits": limits }],
                "accountsWithoutUsage": [], "disabledCredentials": [], "capacity": {} })
        .to_string()
    };
    hub.start();
    let params = json!({ "op": "open", "key": "t-1", "title": "T", "brief": "Do it.",
                         "checks": [{ "kind": "command", "argv": ["true"] }] });
    let open = || hub.call("lane", params.clone()).unwrap_err();
    // No account limits to read: refused (fail closed); a failed read caches nothing.
    let unread = hub.until(Duration::from_secs(20), || {
        let text = open();
        (!text.contains("not been probed")).then_some(text)
    });
    assert!(unread.contains("could not be read"), "{unread}");
    hub.fixture(
        "omp",
        "usage.json",
        Some(&usage(json!([
            limit("fake:5h", "5h", "percent"),
            limit("fake:extra", "extra", "usd")
        ]))),
    );
    let refused = open();
    assert!(refused.contains("paid extra usage"), "{refused}");
    let lanes = hub.json(&["status", "work", "--all", "--json"]);
    assert_eq!(lanes, json!([]), "no lane recorded");
    assert!(
        !hub.state().join("sessions/lanes/t-1").exists(),
        "no lane session started"
    );
    assert!(hub.stop().success());
}

/// A transcript OMP could resume: the session header in the lead's session directory, spelled as
/// OMP reports it, below the real state directory the hub hands it (`/tmp` is `/private/tmp` on
/// macOS).
fn lead_transcript(hub: &TestHub, work: &Path, id: &str) -> PathBuf {
    let file = std::fs::canonicalize(hub.state())
        .unwrap()
        .join("sessions/lead")
        .join(format!("2026-11-25T10-00-00-000Z_{id}.jsonl"));
    let header = json!({ "type": "session", "version": 3, "id": id,
        "cwd": std::fs::canonicalize(work).unwrap() });
    std::fs::write(&file, format!("{header}\n")).unwrap();
    file
}

/// HOST req. 91: a tern lead resumes in a Tern block although the config now names headless.
#[test]
fn a_tern_lead_resumes_in_tern_whatever_the_config_says() {
    let (hub, work) = tern_hub(None);
    let block = block_of(&hub);
    let id = "0b6f2c1e-5a4d-4c3b-9a2e-1f0e9d8c7b6a";
    let file = lead_transcript(&hub, &work, id);
    let pid = block["pid"].as_u64().unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let token = block["token"].as_str().unwrap();
    let welcome = bridge.accept(&hello(token, id, &file, pid));
    assert_eq!(welcome["role"], "lead", "{welcome}");
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live").then_some(())
    });
    // A clean stop through the bridge.
    let quiet = |args: &[&str]| {
        hub.command(args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut stopping = quiet(&["chat", "stop", "--json"]);
    let state = json!({ "idle": true, "session": id, "file": file });
    let cmd = bridge.command(&state);
    assert_eq!(cmd["op"], "shutdown", "{cmd}");
    bridge.reply(&cmd, json!({}));
    bridge.event(id, "session_shutdown", &json!({}));
    assert!(stopping.wait().unwrap().success());
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();

    configure(&hub, "headless", &hub.root.join("bin/tern"));
    assert!(hub.cli(&["config", "reload"]).status.success());
    let mut starting = quiet(&["chat", "start", "--json"]);
    let again = nth_block(&hub, 1);
    let args = again["args"].as_str().unwrap();
    assert!(
        args.contains(&format!("--resume={}", file.display())),
        "{args}"
    );
    let pid = again["pid"].as_u64().unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let token = again["token"].as_str().unwrap();
    let welcome = bridge.accept(&hello(token, id, &file, pid));
    assert_eq!(welcome["role"], "lead", "{welcome}");
    assert!(starting.wait().unwrap().success());
    let live = hub.json(&["chat", "status", "--json"]);
    assert_eq!(
        (
            live["phase"].as_str(),
            live["session"]["runtime"].as_str(),
            live["session"]["session_id"].as_str()
        ),
        (Some("live"), Some("tern"), Some(id)),
        "{live}"
    );
    let calls = std::fs::read_to_string(hub.root.join("bin/tern-data/calls.log")).unwrap();
    assert_eq!(
        calls.lines().filter(|l| l.starts_with("new tab")).count(),
        2,
        "{calls}"
    );
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

/// HOST req. 91: a headless lead resumes headless although the config now names tern.
#[test]
fn a_headless_lead_resumes_headless_whatever_the_config_says() {
    let (hub, work) = hub_on("headless", None);
    let first = hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live").then_some(v)
    });
    assert_eq!(first["session"]["runtime"], "headless", "{first}");
    let stopped = hub.json(&["chat", "stop", "--json"]);
    assert_eq!(stopped["phase"], "stopped", "{stopped}");

    configure(&hub, "tern", &hub.root.join("bin/tern"));
    assert!(hub.cli(&["config", "reload"]).status.success());
    let again = hub.json(&["chat", "start", "--json"]);
    assert_eq!(
        (
            again["session"]["runtime"].as_str(),
            again["session"]["session_id"].as_str(),
            again["session"]["session_file"].as_str()
        ),
        (
            Some("headless"),
            first["session"]["session_id"].as_str(),
            first["session"]["session_file"].as_str()
        ),
        "{again}"
    );
    assert!(!hub.root.join("bin/tern-data/calls.log").exists());
    // A fresh lead takes the configured runtime.
    let stopped = hub.json(&["chat", "stop", "--json"]);
    assert_eq!(stopped["phase"], "stopped", "{stopped}");
    let mut fresh = hub
        .command(&["chat", "start", "--fresh"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let block = block_of(&hub);
    assert!(
        !block["args"].as_str().unwrap().contains("--resume"),
        "{block}"
    );
    let pid = block["pid"].as_u64().unwrap();
    let mut bridge = Bridge::connect(&hub.socket());
    let token = block["token"].as_str().unwrap();
    let file = work.join("s3.jsonl");
    let welcome = bridge.accept(&hello(token, "s3", &file, pid));
    assert_eq!(welcome["role"], "lead", "{welcome}");
    assert!(fresh.wait().unwrap().success());
    let live = hub.json(&["chat", "status", "--json"]);
    assert_eq!(live["session"]["runtime"], "tern", "{live}");
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

fn running(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A stand-in block never outlives the test that owns it (a killed test runs no `Drop`): its wrapper
/// polls the owner named in `tern-data/owner` and, once that process is gone, ends the block's
/// program and exits. Here the owner is a process the test ends.
#[test]
fn a_block_ends_when_its_owner_is_gone() {
    let hub = TestHub::new("");
    let tern = hub.install_fake("tern");
    let mut owner = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    hub.fixture("tern", "owner", Some(&owner.id().to_string()));
    let out = output_of(
        std::process::Command::new(&tern).args(["new", "tab", "--json", "--", "sleep", "60"]),
    );
    let id = serde_json::from_slice::<Value>(&out.stdout).unwrap()["block"].to_string();
    let data = hub.root.join("bin/tern-data");
    let wrapper = std::fs::read_to_string(data.join(format!("block-{id}.pid"))).unwrap();
    let program = hub.until(Duration::from_secs(10), || {
        let text = std::fs::read_to_string(data.join(format!("block-{id}.omp"))).ok()?;
        text.parse::<u32>().is_ok().then_some(text)
    });
    assert!(running(wrapper.trim()) && running(&program));
    owner.kill().unwrap();
    owner.wait().unwrap();
    hub.until(Duration::from_secs(10), || {
        (!running(wrapper.trim()) && !running(&program)).then_some(())
    });
}

/// An installed fake can be refused for a moment ("Text file busy") while a child another test
/// thread is starting still holds a copy of the descriptor that wrote it; that broke the test above
/// on CI. Here the test holds the fake open for writing for 200 ms, and `output_of` waits it out.
#[cfg(target_os = "linux")]
#[test]
fn a_fake_held_open_for_writing_runs_once_released() {
    let hub = TestHub::new("");
    let tern = hub.install_fake("tern");
    let writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&tern)
        .unwrap();
    let refused = std::process::Command::new(&tern)
        .arg("--version")
        .output()
        .unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ExecutableFileBusy);
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(writer);
    });
    let out = output_of(std::process::Command::new(&tern).arg("--version"));
    release.join().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "tern 0.0.0 (test stand-in)\n"
    );
}

/// A process still running with the sandbox on its command line when the hub is dropped fails the
/// test, and is killed.
#[test]
#[should_panic(expected = "left running after the hub was dropped")]
fn a_process_left_in_the_sandbox_fails_the_test() {
    let hub = TestHub::new("");
    let marker = hub.root.join("left").display().to_string();
    let mut left = std::process::Command::new("sh")
        .args(["-c", "while :; do sleep 0.2; done", &marker])
        .spawn()
        .unwrap();
    drop(hub);
    let _ = left.wait();
}
