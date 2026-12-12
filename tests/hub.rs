//! Hub process tests: single instance, stale socket, protocol versions, config reload, CLI verbs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

#[cfg(unix)]
#[path = "hub/bridge.rs"]
mod bridge;

use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use support::exists;
use support::{TestHub, probe};

#[test]
fn second_hub_names_the_first_and_stale_socket_is_replaced() {
    let mut hub = TestHub::new("");
    hub.start();
    let first = hub.pid();
    let second = hub.cli(&["hub"]);
    assert_eq!(second.status.code(), Some(4));
    let err = String::from_utf8_lossy(&second.stderr);
    #[cfg(unix)]
    assert!(
        err.contains(&format!("already running (pid {first}")),
        "{err}"
    );
    #[cfg(windows)]
    assert!(err.contains("already running (another process"), "{err}");
    assert_eq!(
        hub.json(&["status", "--json"])["pid"],
        first,
        "the first hub keeps serving"
    );

    // A killed hub releases its endpoint; on Unix the next start also replaces the stale file.
    hub.crash();
    #[cfg(unix)]
    assert!(exists(&hub.socket()));
    #[cfg(windows)]
    assert!(
        hub.try_request(r#"{"v":1,"id":1,"method":"status"}"#)
            .is_none()
    );
    hub.start();
    assert_ne!(hub.pid(), first);
    assert_eq!(hub.json(&["status", "--json"])["pid"], hub.pid());
    assert!(hub.stop().success());
    #[cfg(unix)]
    assert!(!exists(&hub.socket()), "a clean stop removes the socket");
    #[cfg(windows)]
    assert!(
        hub.try_request(r#"{"v":1,"id":1,"method":"status"}"#)
            .is_none()
    );
}

#[test]
fn protocol_version_mismatch_and_unknown_method() {
    let mut hub = TestHub::new("");
    hub.start();
    let reply = hub.request(r#"{"v":2,"id":5,"method":"status"}"#);
    assert_eq!(reply["id"], 5);
    assert_eq!(reply["err"]["code"], "version_mismatch");
    assert!(
        reply["err"]["message"]
            .as_str()
            .unwrap()
            .contains("restart the hub")
    );
    let reply = hub.request(r#"{"v":1,"id":6,"method":"launch.rockets","extra":1}"#);
    assert_eq!(reply["err"]["code"], "unknown_method");
    let reply = hub.request("this is not json");
    assert_eq!(reply["err"]["code"], "bad_request");
    let reply = hub.request(r#"{"v":1,"id":7,"method":"status","future_field":true}"#);
    assert_eq!(reply["id"], 7, "unknown fields are ignored");
    assert!(reply["ok"]["pid"].is_number());
    #[cfg(unix)]
    oversized_request_is_refused(&hub);
    hub.stop();
}

#[cfg(unix)]
fn oversized_request_is_refused(hub: &TestHub) {
    // An oversized line gets an error reply and the connection is closed.
    let big = format!(
        "{{\"v\":1,\"id\":8,\"method\":\"status\",\"pad\":\"{}\"}}\n",
        "x".repeat(1_100_000)
    );
    let stream = std::os::unix::net::UnixStream::connect(hub.socket()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let sender = std::thread::spawn(move || {
        // The hub may close before the whole line is written.
        let _ = std::io::Write::write_all(&mut writer, big.as_bytes());
    });
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["err"]["code"], "bad_request");
    sender.join().unwrap();
}

#[test]
fn status_stats_and_usage_errors() {
    let mut hub = TestHub::new("");
    let not_running = hub.cli(&["status"]);
    assert_eq!(not_running.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&not_running.stderr).contains("hub is not running"));
    hub.start();
    let status = hub.json(&["status", "--json"]);
    assert_eq!(status["protocol"], 1);
    assert!(status["config_error"].is_null());
    let text = String::from_utf8(hub.cli(&["status"]).stdout).unwrap();
    // The one configured job is `TestHub`'s disabled admission-floor job.
    assert!(
        text.starts_with("hub ") && text.contains("jobs     1 configured"),
        "{text}"
    );
    assert!(
        text.contains("\nCataly   no chat model configured"),
        "{text}"
    );
    assert!(status["lead"].is_null());
    for _ in 0..5 {
        hub.cli(&["status"]);
    }
    let figures = hub.json(&["status", "stats", "--json"]);
    let resident = figures["rss_bytes"].as_u64().unwrap();
    assert!(resident > 0);
    if cfg!(target_os = "linux") {
        let anon = figures["anon_bytes"].as_u64().unwrap();
        assert!(anon > 0 && anon < resident, "{anon} of {resident}");
    }
    #[cfg(windows)]
    {
        assert!(figures["anon_bytes"].is_null());
        assert!(figures["host_load"].is_null());
        assert!(figures["private_commit_bytes"].as_u64().unwrap() > 0);
        let cpu = figures["host_cpu_busy_percent"].as_f64().unwrap();
        assert!((0.0..=100.0).contains(&cpu), "{figures}");
        let report = String::from_utf8(hub.cli(&["status", "stats"]).stdout).unwrap();
        for field in ["working set", "private commit", "host CPU", "% busy"] {
            assert!(report.contains(field), "{field}: {report}");
        }
        assert!(!report.contains("host load"), "{report}");
    }
    assert!(figures["control_latency"]["count"].as_u64().unwrap() >= 5);
    assert!(figures["store_commit_latency"]["count"].as_u64().unwrap() >= 1);
    let usage = hub.cli(&["job", "run"]);
    assert_eq!(usage.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&usage.stderr).lines().count(), 1);
    let help = hub.cli(&["--help"]);
    assert!(
        help.status.success() && String::from_utf8_lossy(&help.stdout).contains("config check")
    );
    hub.stop();
}

/// Spellings 0.2.11 kept for two versions are refused as any unknown command, argument or flag
/// is: a usage error that runs nothing.
#[test]
fn removed_spellings_are_refused_as_unknown() {
    let mut hub = TestHub::new("");
    hub.start();
    let unknown = hub.cli(&["nosuch"]).status.code();
    assert_eq!(unknown, Some(2));
    assert_eq!(hub.cli(&["status", "nosuch"]).status.code(), unknown);
    for removed in [
        &["slot", "heavy", "--", "sh", "-c", "echo ran"][..],
        &["pr", "follow", "o/r#1"],
        &["pr", "unfollow", "o/r#1"],
        &["job", "enable", "nightly"],
        &["job", "disable", "nightly"],
        &["voice", "restart"],
        &["limits"],
        &["lead", "status"],
        &["lead", "send", "hi"],
        &["lane", "interrupt", "w-1"],
        &["lane", "answer", "w-1", "d-1", "{}"],
        &["lane", "list"],
        &["lane", "board"],
        &["lane", "status", "w-1"],
        &["job", "list"],
        &["stats"],
        &["discord", "status"],
        &["telegram", "status"],
        &["slack", "status"],
        &["voice", "status"],
        &["worker", "list"],
        &["status", "lead"],
        &["status", "lanes"],
        &["setup", "--lead-model", "fake/x"],
        &["setup", "--lead-cwd", "/srv/x"],
        &["worker", "add", "a@b", "--lanes", "2"],
    ] {
        let out = hub.cli(removed);
        assert_eq!(out.status.code(), unknown, "{removed:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{removed:?}: {out:?}");
    }
    hub.stop();
}

#[test]
fn cli_help_only_advertises_the_canonical_spellings() {
    let hub = TestHub::new("");
    for (args, visible, hidden) in [
        (
            &["--help"][..],
            &["chat start", "work answer"][..],
            &["lead start", "lane answer"][..],
        ),
        (
            &["status", "--help"],
            &["chat, work [key]"],
            &["lead, lanes"],
        ),
        (
            &["setup", "--help"],
            &["--model", "--cwd"],
            &["--lead-model", "--lead-cwd"],
        ),
        (&["worker", "add", "--help"], &["--work"], &["--lanes"]),
    ] {
        let output = hub.cli(args);
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        for &spelling in visible {
            assert!(help.contains(spelling), "{spelling} missing:\n{help}");
        }
        for &spelling in hidden {
            assert!(!help.contains(spelling), "{spelling} advertised:\n{help}");
        }
    }
}

#[test]
fn invalid_config_is_refused_with_its_path_and_the_previous_stays() {
    #[cfg(unix)]
    let argv = r#"["echo", "up"]"#;
    #[cfg(windows)]
    let argv = r#"["bun", "-e", "console.log('up')"]"#;
    let good = probe("watch", argv, "");
    let mut hub = TestHub::new(&good);
    hub.start();
    let cases = [
        (
            format!("{good}colour = \"red\"\n"),
            "jobs.watch.colour: unknown setting",
        ),
        (
            good.replace("every = \"1h\"", "every = \"5s\""),
            "jobs.watch.every: must be between 30s and 86400s",
        ),
        (
            format!("{good}destinations = [\"pager\"]\n"),
            "jobs.watch.destinations[0]: unknown destination 'pager'",
        ),
        (
            format!("{good}templates = {{ \"probe.fired\" = \"{{job}} {{colour}}\" }}\n"),
            "jobs.watch.templates.probe.fired: unknown field '{colour}'",
        ),
        (
            format!("{good}templates = {{ \"probe.fired\" = \"{{job\" }}\n"),
            "jobs.watch.templates.probe.fired: unmatched '{'",
        ),
    ];
    for (text, path_error) in &cases {
        hub.write_config(text);
        let check = hub.cli(&["config", "check"]);
        assert_eq!(check.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&check.stderr).contains(path_error),
            "check: {path_error}"
        );
        let reload = hub.cli(&["config", "reload"]);
        assert_eq!(reload.status.code(), Some(1));
        let err = String::from_utf8_lossy(&reload.stderr);
        assert!(
            err.contains(path_error) && err.contains("previous one stays in force"),
            "{err}"
        );
        let status = hub.json(&["status", "--json"]);
        assert!(
            status["config_error"]
                .as_str()
                .unwrap()
                .contains(path_error)
        );
        // `watch` and `TestHub`'s admission-floor job.
        assert_eq!(status["jobs"], 2, "the previous config stays in force");
        assert_eq!(hub.job("watch")["trigger"], "probe every 3600s");
    }
    // Five distinct errors, each reported once; the fix is reported once.
    hub.write_config(&good);
    assert!(hub.cli(&["config", "reload"]).status.success());
    assert!(hub.json(&["status", "--json"])["config_error"].is_null());
    let kinds = hub.event_kinds();
    assert_eq!(kinds.iter().filter(|k| *k == "config.invalid").count(), 5);
    assert_eq!(kinds.iter().filter(|k| *k == "config.valid").count(), 1);
    // A hub refuses to start on an invalid file.
    hub.stop();
    hub.write_config("[hub]\nlog_level = \"loud\"\n");
    let refused = hub.cli(&["hub"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("hub.log_level"));
}

#[test]
fn config_check_reads_a_given_file() {
    let hub = TestHub::new("");
    let default_file = hub.config_path();
    std::fs::remove_file(&default_file).unwrap();
    let defaults = hub.json(&["config", "check", "--json"]);
    assert_eq!(defaults["valid"], true);
    assert_eq!(defaults["file"].as_str(), default_file.to_str());
    assert_eq!(defaults["jobs"], 0);

    let file = hub.root.join("candidate.toml");
    let file_arg = file.to_str().unwrap();
    let missing = hub.cli(&["config", "check", "--file", file_arg, "--json"]);
    assert_eq!(missing.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(v["valid"], false);
    assert_eq!(v["file"], file_arg);
    assert_eq!(
        v["errors"],
        serde_json::json!([{"path": file_arg, "message": "file does not exist"}])
    );
    let missing = hub.cli(&["config", "check", "--file", file_arg]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains(&format!("{file_arg}: file does not exist"))
    );

    #[cfg(unix)]
    let cwd = serde_json::json!("/");
    #[cfg(windows)]
    let cwd = support::toml_path(&hub.root);
    hub.private_file(
        "candidate.toml",
        &format!(
            "[jobs.x]\nkind = \"cron\"\ncron = \"0 9 * * mon\"\nzone = \"Europe/Berlin\"\nargv = [\"true\"]\ncwd = {cwd}\n"
        ),
    );
    let v = hub.json(&["config", "check", "--file", file_arg, "--json"]);
    assert_eq!(
        (v["valid"].as_bool(), v["jobs"].as_u64()),
        (Some(true), Some(1))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loose = hub.cli(&["config", "check", "--file", file_arg]);
        assert_eq!(loose.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&loose.stderr).contains("group or other users have access")
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(&file, "[hub]\nlog_level = \"loud\"\n").unwrap();
    let invalid = hub.cli(&["config", "check", "--file", file_arg, "--json"]);
    assert_eq!(invalid.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(v["valid"], false);
    assert_eq!(v["file"], file_arg);
    assert_eq!(v["errors"][0]["path"], "hub.log_level");
}

/// The owner's 0.2.6 config, copied with identities, paths and names replaced (it holds no secret:
/// tokens and keys live in their own files), still passes `config check` with exit 0. It warns about
/// the pressure job's load and session settings, which are ignored now, and, without voice built
/// in, that voice stays off (plan §5 release rules).
#[test]
fn a_real_0_2_6_config_still_passes_config_check() {
    let config = include_str!("support/config-0.2.6.toml");
    #[cfg(windows)]
    let config = &config.replace("/home/owner", "C:/Users/owner");
    let hub = TestHub::new(config);
    let check = hub.json(&["config", "check", "--json"]);
    assert_eq!(
        (check["valid"].as_bool(), check["jobs"].as_u64()),
        (Some(true), Some(6))
    );
    let warnings: Vec<&str> = check["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    let mut want = vec![
        "jobs.pressure.alert_load belongs to a removed feature: it is ignored and can be deleted",
        "jobs.pressure.ready_load belongs to a removed feature: it is ignored and can be deleted",
        "jobs.pressure.max_sessions belongs to a removed feature: it is ignored and can be deleted",
        "lead is deprecated; use cataly",
    ];
    if !cfg!(feature = "voice") {
        want.push(
            "voice stays off: voice.enabled: this build has no voice support (build with the `voice` feature)",
        );
    }
    assert_eq!(warnings, want);
}

#[test]
fn events_since_and_follow() {
    #[cfg(unix)]
    let argv = r#"["echo", "hello"]"#;
    #[cfg(windows)]
    let argv = r#"["bun", "-e", "process.stdout.write('hello\\n')"]"#;
    let mut hub = TestHub::new(&probe("p", argv, ""));
    hub.start();
    // The primed probe fires once, and recovery emits its own startup event. Wait for both
    // before following, so the dry run below is the first new event. The primed run appends its
    // event before it ends, and `job run` refuses to overlap a run, so wait for it to end too.
    hub.until(Duration::from_secs(10), || {
        let kinds = hub.event_kinds();
        (["probe.fired", "hub.resumed"]
            .iter()
            .all(|expected| kinds.iter().any(|kind| kind.as_str() == *expected))
            && hub.job("p")["state"] != "running")
            .then_some(())
    });
    let since = String::from_utf8(hub.cli(&["events", "--since", "1h"]).stdout).unwrap();
    assert!(
        since.contains(&format!("hub {} started", env!("CARGO_PKG_VERSION")))
            && since.contains("p: condition met"),
        "{since}"
    );
    let fired = hub
        .events()
        .into_iter()
        .find(|e| e["kind"] == "probe.fired")
        .unwrap();
    assert_eq!(fired["body"], "hello\n");
    assert_eq!(fired["urgent"], true);
    let log = hub.state().join("logs/events.jsonl");
    assert!(!log.exists(), "events are stored only in SQLite");
    let newest = hub.events().last().unwrap()["id"].as_i64().unwrap();
    let after = (newest - 1).to_string();

    let mut follower = hub
        .command(&[
            "events",
            "--follow",
            "--after",
            &after,
            "--since",
            "2099-01-01T00:00:00Z",
            "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = follower.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    // A replayed event proves this socket subscribed before the new commit.
    let ready = receive
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["id"], newest);
    assert!(hub.cli(&["job", "run", "p"]).status.success());
    let line = receive.recv_timeout(Duration::from_secs(5));
    follower.kill().unwrap();
    follower.wait().unwrap();
    reader.join().unwrap();
    let event: serde_json::Value = serde_json::from_str(&line.unwrap().unwrap()).unwrap();
    assert_eq!(
        (event["kind"].as_str(), event["dry"].as_bool()),
        (Some("probe.fired"), Some(true))
    );

    let ids: Vec<i64> = hub
        .events()
        .iter()
        .map(|event| event["id"].as_i64().unwrap())
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    let id = fired["id"].as_i64().unwrap().to_string();
    assert_eq!(hub.cli(&["events", "--body", &id]).stdout, b"hello\n");
    // An old log remains untouched across restart; reading still uses the store.
    std::fs::write(&log, "legacy log\n").unwrap();
    assert!(hub.stop().success());
    hub.start();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "legacy log\n");
    assert_eq!(hub.cli(&["events", "--body", &id]).stdout, b"hello\n");
    hub.stop();
}

#[test]
#[cfg(unix)]
fn events_follow_since_empty_history_preserves_racing_live_events() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    let hub = TestHub::new("");
    let dir = hub.root.join("run/cataly");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(hub.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let known = |id| {
        serde_json::json!({
            "id": id, "at_ms": 1, "job": "p", "subject": "p", "kind": "probe.fired",
            "severity": "info", "text": "event", "urgent": false, "dry": false
        })
    };
    // This is also the old hub's wire behaviour: it only honours an ID cursor for follow.
    // A live event commits during the empty historical query, after the initial cursor read.
    let server = std::thread::spawn(move || {
        let timeout = support::patience(Duration::from_secs(5));
        let deadline = Instant::now() + timeout;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "follower did not connect");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept follower: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut newest = 2;
        for _ in 0..3 {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &request["id"];
            if request["method"] == "events.since" {
                let records = if request["params"]["since_ms"].is_number() {
                    newest = 3;
                    Vec::new()
                } else {
                    assert_eq!(request["params"]["limit"], 1);
                    vec![known(newest)]
                };
                let response = serde_json::json!({"v": 1, "id": id, "ok": {"events": records}});
                writeln!(stream, "{response}").unwrap();
            } else {
                assert_eq!(request["method"], "events.follow");
                let after = request["params"]["after"].as_i64().unwrap_or(newest);
                for n in (after + 1)..=newest {
                    let response = serde_json::json!({"v": 1, "id": id, "item": known(n)});
                    writeln!(stream, "{response}").unwrap();
                }
                return;
            }
        }
        panic!("follower did not request the stream");
    });
    let output = hub.cli(&[
        "events",
        "--follow",
        "--since",
        "2099-01-01T00:00:00Z",
        "--json",
    ]);
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    let shown: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(shown, [known(3)]);
}

#[test]
#[cfg(unix)]
fn events_prints_byte_limit_continuation_without_changing_json_lines() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let hub = TestHub::new("");
    let dir = hub.root.join("run/cataly");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(hub.socket()).unwrap();
    let server = std::thread::spawn(move || {
        for cut in [true, true, false, false] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "events.since");
            let mut ok = serde_json::json!({"events": [{
                "id": 8, "at_ms": 1, "job": "p", "subject": "p", "kind": "run.done",
                "severity": "info", "text": "latest event", "urgent": false, "dry": false
            }]});
            if cut {
                ok["more"] = serde_json::json!(7);
            }
            let response = serde_json::json!({"v": 1, "id": request["id"], "ok": ok});
            writeln!(stream, "{response}").unwrap();
        }
    });
    for cut in [true, false] {
        for json in [false, true] {
            let args: &[&str] = if json {
                &["events", "--json"]
            } else {
                &["events"]
            };
            let output = hub.cli(args);
            assert!(output.status.success(), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            if cut {
                assert!(stderr.contains("event list cut"), "{stderr}");
                assert!(stderr.contains("cataly events --after 7"), "{stderr}");
            } else {
                assert!(stderr.is_empty(), "{stderr}");
            }
            let stdout = String::from_utf8(output.stdout).unwrap();
            if json {
                let event: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(event["id"], 8);
                assert!(
                    event.get("more").is_none(),
                    "stdout stays event-only JSON lines"
                );
            } else {
                assert!(
                    stdout.contains("#8") && stdout.contains("latest event"),
                    "{stdout}"
                );
            }
        }
    }
    server.join().unwrap();
}

#[test]
#[cfg(unix)]
fn owner_only_files_and_directories() {
    use std::os::unix::fs::PermissionsExt;
    let mut hub = TestHub::new("");
    hub.start();
    let mode = |p: std::path::PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(hub.state()), 0o700);
    assert_eq!(mode(hub.state().join("cataly.db")), 0o600);
    assert_eq!(mode(hub.state().join("hub.lock")), 0o600);
    assert_eq!(mode(hub.state().join("logs/hub.log")), 0o600);
    assert_eq!(mode(hub.socket()), 0o600);
    assert_eq!(mode(hub.root.join("run/cataly")), 0o700);
    hub.stop();
}

/// Retired setup flags cannot write configuration. A 0.2.10 `[fallback]` still reaches OMP for
/// one version, and `config check` names the four OMP keys to move it to instead of calling it
/// deletable; `[limits]` stays accepted and ignored.
#[test]
fn fallback_settings_belong_to_omp() {
    let hub = TestHub::new(
        "[hub]\nlog_level = \"info\"\n[fallback]\non = \"usage-limit\"\n\
         [fallback.chains]\ndefault = [\"fake/backup\"]\n[limits]\nenabled = \"old-value\"\n",
    );
    let before = std::fs::read_to_string(hub.config_path()).unwrap();
    for flag in ["--fallback-on", "--fallback-chain"] {
        let out = hub.cli(&["setup", flag, "fake/backup"]);
        assert!(!out.status.success(), "{flag} refused");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(flag),
            "{flag}: the error names the flag"
        );
        assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), before);
    }
    let check = hub.json(&["config", "check", "--json"]);
    let warnings: Vec<&str> = check["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let fallback: Vec<&&str> = warnings
        .iter()
        .filter(|w| w.contains("[fallback]"))
        .collect();
    assert_eq!(fallback.len(), 1, "{warnings:?}");
    for key in [
        "retry.modelFallback",
        "retry.fallbackOn",
        "retry.fallbackChains",
        "retry.fallbackRevertPolicy",
    ] {
        assert!(fallback[0].contains(key), "{warnings:?}");
    }
    assert!(!fallback[0].contains("can be deleted"), "{warnings:?}");
    assert_eq!(
        warnings.iter().filter(|w| w.starts_with("limits ")).count(),
        1,
        "{warnings:?}"
    );
    assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), before);
}

/// `cataly setup --model --cwd` writes `[cataly]`; errors name the bad flag and the file validates.
#[test]
fn setup_sets_the_chat_model_and_cwd() {
    let hub = TestHub::new("[hub]\nlog_level = \"info\"\n[telegram]\nowner = 7\n");
    for bad in [["--model", "opus"], ["--cwd", "work"]] {
        let out = hub.cli(&["setup", bad[0], bad[1]]);
        assert!(!out.status.success(), "{bad:?} refused");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(bad[0]),
            "{bad:?}: the error names the flag"
        );
    }
    let preview = hub.json(&["setup", "--json", "--backup", "off"]);
    let model = |report: &serde_json::Value| {
        report["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["setting"] == "cataly.model")
            .unwrap()
            .clone()
    };
    assert_eq!(model(&preview)["value"], "-");
    #[cfg(unix)]
    let cwd = "/srv/work";
    #[cfg(windows)]
    let cwd = hub.root.to_str().unwrap();
    let args = [
        "setup",
        "--model",
        "anthropic/claude-opus-5-5",
        "--cwd",
        cwd,
        "--backup",
        "off",
        "--json",
    ];
    let preview = hub.json(&args);
    assert_eq!(preview["valid"], true);
    let expect = preview["before"].as_str().unwrap().to_string();
    let mut apply = args.to_vec();
    apply.extend(["--yes", "--expect", &expect]);
    let applied = hub.json(&apply);
    assert_eq!(applied["applied"], true);
    assert_eq!(model(&applied)["value"], "anthropic/claude-opus-5-5");
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    let config: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(
        config["cataly"]["model"].as_str(),
        Some("anthropic/claude-opus-5-5")
    );
    assert_eq!(config["cataly"]["cwd"].as_str(), Some(cwd));
    let check = hub.cli(&["config", "check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}
