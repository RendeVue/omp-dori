//! The terminal runtime against stock OMP (milestone 6): the Tern stand-in runs the block's command
//! line, stock OMP's TUI, in a pseudo-terminal with the loopback model; the bridge in that OMP says
//! hello with the single-use token and the hub controls the session through it. Runs only with
//! `CATALY_CONTRACT_OMP=1` (`CATALY_CONTRACT_OMP_PATH` selects the executable).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::TestHub;
use support::contract::{enabled, installed_omp};
use support::discord::FakeDiscord;
use support::model::{FakeModel, models_yml};

const WAIT: Duration = Duration::from_secs(120);
const OWNER: &str = "400000000000000001";
const CH: &str = "600000000000000001";
const OPS: &str = "600000000000000002";
const FLAGS: &str = "extra_flags = [\"--no-skills\", \"--no-rules\", \"--no-context-files\"]\n";

/// Isolated stock OMP profile and launcher settings shared by both runtimes.
fn session_profile(catalog: &str, runtime: &str, omp_settings: &str) -> (TestHub, String) {
    let mut hub = TestHub::new("");
    let (agent, work) = (hub.root.join("agent"), hub.root.join("work"));
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(agent.join("models.yml"), catalog).unwrap();
    // An owner's OMP has finished its first-run setup; the sandbox's would show the wizard over the
    // TUI's own dialogs.
    let settings = format!("startup:\n  setupWizard: false\n{omp_settings}");
    std::fs::write(agent.join("config.yml"), settings).unwrap();
    let tern = hub.install_fake("tern");
    hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
    let base = format!(
        "[omp]\npath = \"{}\"\n[sessions]\nruntime = \"{runtime}\"\ntern = \"{}\"\n{FLAGS}",
        installed_omp().display(),
        tern.display()
    );
    (hub, base)
}

/// The shared lead and lane profile, with extra settings for the caller's transport.
fn sandbox(
    model: &FakeModel,
    runtime: &str,
    omp_settings: &str,
    extra: &dyn Fn(&Path) -> String,
) -> TestHub {
    let (hub, base) = session_profile(&models_yml(model.port, &["primary"]), runtime, omp_settings);
    let work = hub.root.join("work");
    let extra = extra(&hub.private_file("token", "fake-token"));
    hub.write_config(&format!(
        "{base}[lead]\nmodel = \"fake/primary\"\ncwd = \"{cwd}\"\n\
         [lanes]\nmodel = \"fake/primary\"\ncwd = \"{cwd}\"\n{extra}",
        cwd = work.display()
    ));
    hub
}

/// The lead live and idle with nothing pending (and, in tern, its bridge connected).
fn settled(hub: &TestHub) -> Value {
    hub.until(WAIT, || {
        let v = hub.json(&["chat", "status", "--json"]);
        let linked = v["session"]["runtime"] == "headless" || v["bridge"]["connected"] == true;
        (v["phase"] == "live"
            && linked
            && v["session"]["status"] == "idle"
            && v["sent"] == 0
            && v["waiting"] == 0)
            .then_some(v)
    })
}

/// `n` wakes through `cataly chat send`: for each, the CLI start to the model request that carries
/// the wake (from the request's arrival time, not the next request of any kind) and to the CLI's
/// exit.
fn wakes(hub: &TestHub, model: &FakeModel, n: usize) -> Vec<(Duration, Duration)> {
    (0..n)
        .map(|i| {
            settled(hub);
            let before = model.arrivals().len();
            let text = format!("wake {i}");
            let sent = Instant::now();
            let out = hub.cli(&["chat", "send", &text]);
            let cli = sent.elapsed();
            assert!(out.status.success(), "{out:?}");
            let arrived = hub.until(WAIT, || {
                let bodies = model.bodies();
                let at = (before..bodies.len()).find(|&k| bodies[k].to_string().contains(&text))?;
                model.arrivals().get(at).copied()
            });
            (arrived.saturating_duration_since(sent), cli)
        })
        .collect()
}

/// p50 and max in milliseconds.
fn spread(mut v: Vec<Duration>) -> String {
    v.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    format!(
        "p50={:.1} max={:.1} n={}",
        ms(v[v.len() / 2]),
        ms(v[v.len() - 1]),
        v.len()
    )
}

fn report(label: &str, hub: &TestHub, runs: &[(Duration, Duration)]) {
    let stats: Value = hub.json(&["status", "stats", "--json"]);
    eprintln!(
        "MEASURE {label} cli_to_model_ms {} | cli_exit_ms {} | hub_send_to_written {} | written_to_agent_start {}",
        spread(runs.iter().map(|r| r.0).collect()),
        spread(runs.iter().map(|r| r.1).collect()),
        stats["wake_latency"],
        stats["agent_start_latency"]
    );
}

/// Resident memory (KiB) and CPU time (ms, user + system) of a process, from `/proc` (10 ms
/// resolution).
#[cfg(target_os = "linux")]
fn usage(pid: u64) -> (u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let rss = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let ticks: u64 = fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
    (rss, ticks * 10)
}

/// Resident memory (KiB) and CPU time (ms, user + system) of a process, from `ps`: macOS has no
/// `/proc`, and its `time` column reads `[h:]m:s.cc` (10 ms resolution).
#[cfg(not(target_os = "linux"))]
fn usage(pid: u64) -> (u64, u64) {
    let out = Command::new("ps")
        .args(["-o", "rss=,time=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let mut words = text.split_whitespace();
    let rss = words.next().unwrap().parse().unwrap();
    let time = words.next().unwrap();
    let (whole, frac) = time.split_once('.').unwrap_or((time, "0"));
    let secs = whole
        .split(':')
        .fold(0u64, |acc, p| acc * 60 + p.parse::<u64>().unwrap());
    let frac_ms: u64 = format!("{frac:0<3}")[..3].parse().unwrap();
    (rss, secs * 1000 + frac_ms)
}

/// The block's screen output so far (the stand-in keeps one file per block), without terminal
/// control sequences and white space, since the TUI positions words with cursor moves.
fn screen(hub: &TestHub) -> String {
    let raw: String = std::fs::read_dir(hub.root.join("bin/tern-data"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".out"))
        .map(|e| String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned())
        .collect();
    let mut text = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            // CSI ends at its final byte, OSC at BEL or ESC \, a charset choice after one more
            // character, any other escape after its one character.
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    for c in chars.by_ref() {
                        if c == '\u{7}' || c == '\u{1b}' {
                            break;
                        }
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            c if c.is_whitespace() || c.is_control() => {}
            c => text.push(c),
        }
    }
    text
}

fn kill(pid: u64) {
    let _ = Command::new("kill").arg(pid.to_string()).status();
}

/// The operator can change OMP's model at the terminal while the Discord target picker is open.
/// Selecting the session afterwards must show the new model without a conversational turn.
#[test]
fn model_picker_reads_a_terminal_side_change_in_stock_omp() {
    use support::panel_models::{ModelPanel, target_binding};
    const ROUTED: &str = "openrouter/cataly-contract/panel-routed@cerebras";

    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    let model = FakeModel::start();
    fake.channel(CH, 0, None);
    fake.channel(OPS, 0, None);
    let settings = "enabledModels: [fake/primary, openrouter/cataly-contract/panel-routed]\n\
                    modelRoles:\n  default: fake/primary\n  smol: openrouter/cataly-contract/panel-routed\n";
    let mut hub = sandbox(&model, "tern", settings, &|token| {
        format!(
            "{}guild = \"{}\"\n[hub]\nlanguage = \"en\"\n[destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{OPS}\"\n",
            fake.config(token, OWNER, &[CH]),
            support::discord::GUILD
        )
    });
    let models = format!(
        "{}  openrouter:\n    baseUrl: http://127.0.0.1:{}/v1\n    api: openai-completions\n    auth: none\n\
         \x20   models:\n      - id: cataly-contract/panel-routed\n        name: Panel route\n        contextWindow: 32768\n        maxTokens: 1024\n\
         \x20       compat:\n          openRouterRouting:\n            only: [cerebras]\n",
        models_yml(model.port, &["primary"]),
        model.port
    );
    std::fs::write(hub.root.join("agent/models.yml"), models).unwrap();
    let input = typing(&hub);
    hub.start();
    let first = settled(&hub);
    assert_eq!(first["session"]["model"], "fake/primary");
    let path = Path::new(first["session"]["session_file"].as_str().unwrap());
    // OMP creates the durable journal on the first real turn.
    assert!(
        hub.cli(&["chat", "send", "initial panel check"])
            .status
            .success()
    );
    hub.until(WAIT, || {
        model.seen().contains(&"primary".into()).then_some(())
    });
    settled(&hub);
    let panel_id = fake.wait(WAIT, |f| {
        f.bot_messages(OPS)
            .into_iter()
            .find(|m| m["flags"] == 1 << 15)
            .and_then(|m| m["id"].as_str().map(str::to_owned))
    });
    let panel = ModelPanel::new(&fake, OPS, OWNER);
    let menu = panel.targets(&panel_id);
    let binding = target_binding(&menu, "Cataly");
    let mut input = input.join().unwrap();
    input.write_all(b"\x10").unwrap(); // OMP's cycle-model key, Ctrl+P.
    input.flush().unwrap();
    hub.until(WAIT, || {
        std::fs::read_to_string(path)
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|entry| entry["type"] == "model_change" && entry["model"] == ROUTED)
            .then_some(())
    });
    let choices = panel.choices(&menu, binding);
    assert!(
        choices["content"].as_str().unwrap().contains(ROUTED),
        "{choices}"
    );
    assert!(hub.stop().success());
}

/// A Tern sandbox whose one fake model takes the efforts medium and high.
fn effort_sandbox(model: &FakeModel) -> TestHub {
    let models = format!(
        "{}        reasoning: true\n        thinking:\n          mode: effort\n          efforts: [medium, high]\n",
        models_yml(model.port, &["primary"])
    );
    let (hub, base) = session_profile(&models, "tern", "");
    std::fs::write(hub.root.join("agent/.env"), "PI_DEBUG_STARTUP=1\n").unwrap();
    let cwd = hub.root.join("work");
    hub.write_config(&format!(
        "{base}[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        cwd.display()
    ));
    hub
}

/// The lane's status row, even when it is closed.
fn lane_row(hub: &TestHub, key: &str) -> Value {
    hub.call("lane", json!({ "op": "status", "key": key }))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == key)
        .cloned()
        .unwrap()
}

/// The entries of an OMP session journal written so far.
fn journal(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The newest thinking change in an OMP session journal.
fn last_thinking(file: &Path) -> Option<Value> {
    journal(file)
        .into_iter()
        .rfind(|e| e["type"] == "thinking_level_change")
}

/// The structured reason the lead receives when this lane's model barrier holds a turn.
fn model_hold(db: &rusqlite::Connection, key: &str, after: i64) -> Option<String> {
    use rusqlite::OptionalExtension as _;

    db.query_row(
        "SELECT json_extract(fields, '$.detail') FROM events WHERE subject = ?1 AND id > ?2 \
         AND kind = 'work.alert' AND json_extract(fields, '$.what') = 'model hold' ORDER BY id LIMIT 1",
        rusqlite::params![key, after],
        |row| row.get(0),
    ).optional().unwrap()
}

/// Stock Shift+Tab cycles the selectors of [`effort_sandbox`]'s model high → off → auto → medium.
fn select_medium(input: &mut std::fs::File) {
    input.write_all(b"\x1b[Z\x1b[Z\x1b[Z").unwrap();
    input.flush().unwrap();
}

/// One prompt typed at the block's terminal.
fn type_prompt(input: &mut std::fs::File, text: &str) {
    input.write_all(format!("{text}\r").as_bytes()).unwrap();
    input.flush().unwrap();
}

/// OMP redirects its startup trace to the process log once the TUI owns the terminal.
fn omp_initialized(hub: &TestHub, pid: u64) -> bool {
    let suffix = format!(".{pid}.log");
    std::fs::read_dir(hub.root.join("home/.omp/logs"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| {
            entry.file_name().to_string_lossy().ends_with(&suffix)
                && std::fs::read_to_string(entry.path())
                    .is_ok_and(|log| log.contains("[startup] InteractiveMode.init:done"))
        })
}

/// A Tern lane reopened on its exact file keeps an older terminal thinking choice in the journal,
/// while the relaunch starts at the lane's pinned `--thinking`. The startup proof and the model
/// barrier follow what OMP runs, until the terminal changes it again.
#[test]
fn tern_lane_resume_checks_live_thinking_in_stock_omp() {
    const KEY: &str = "resume-effort";
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = effort_sandbox(&model);
    hub.start();
    hub.until(WAIT, || {
        (hub.json(&["status", "--json"])["omp"]["meets_minimum"] == true).then_some(())
    });
    let seen = |text: &str| model.bodies().iter().any(|b| b.to_string().contains(text));
    let input = typing(&hub);
    hub.call(
        "lane",
        json!({ "op": "open", "key": KEY, "title": "Check resumed thinking", "brief": "Wait for instructions.",
            "model": "fake/primary:high", "checks": [{ "kind": "command", "argv": ["true"] }] }),
    )
    .unwrap();
    let (before, file) = hub.until(WAIT, || {
        let row = lane_row(&hub, KEY);
        let file = PathBuf::from(row["session_file"].as_str()?);
        // OMP writes the journal once the kickoff has its answer.
        journal(&file)
            .iter()
            .any(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
            .then_some((row, file))
    });
    let mut input = input.join().unwrap();
    select_medium(&mut input);
    let historical = hub.until(WAIT, || {
        last_thinking(&file).filter(|e| e["configured"] == "medium")
    });
    // Restart the hub while the lane is open, exactly as during an orderly upgrade.
    let resumed = |hub: &TestHub| {
        hub.event_kinds()
            .iter()
            .filter(|kind| *kind == "hub.resumed")
            .count()
    };
    let earlier = resumed(&hub);
    assert!(hub.stop().success());
    drop(input);

    let input = typing(&hub);
    hub.start();
    let back = hub.until(WAIT, || {
        let r = lane_row(&hub, KEY);
        (r["live"] == true && r["pid"].is_u64() && r["pid"] != before["pid"]).then_some(r)
    });
    assert_eq!(back["state"], "running", "{back}");
    assert_eq!(
        (&back["session_id"], &back["session_file"]),
        (&before["session_id"], &before["session_file"])
    );
    // OMP journals no launch override on resume: the newest entry is still the terminal's choice.
    assert_eq!(last_thinking(&file).as_ref(), Some(&historical));
    let calls = std::fs::read_to_string(hub.root.join("bin/tern-data/calls.log")).unwrap();
    let resume = format!("--resume={}", file.display());
    assert!(
        calls
            .lines()
            .any(|l| l.contains("--thinking=high") && l.contains(&resume)),
        "{calls}"
    );

    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let after = hub.events().last().and_then(|e| e["id"].as_i64()).unwrap();
    let mut input = input.join().unwrap();
    let pid = back["pid"].as_u64().unwrap();
    // OMP ignores Enter while editor.disableSubmit is set, even after recovering its goal.
    hub.until(WAIT, || {
        (resumed(&hub) > earlier && omp_initialized(&hub, pid)).then_some(())
    });
    type_prompt(&mut input, "run at the resumed pin");
    hub.until(WAIT, || {
        (seen("run at the resumed pin") || model_hold(&db, KEY, after).is_some()).then_some(())
    });
    hub.until(WAIT, || {
        let read = hub
            .call("lane", json!({ "op": "read", "key": KEY }))
            .unwrap();
        (read["status"] == "idle").then_some(())
    });
    assert_eq!(model_hold(&db, KEY, after), None);
    assert!(seen("run at the resumed pin"));

    select_medium(&mut input);
    hub.until(WAIT, || {
        last_thinking(&file).filter(|e| e["configured"] == "medium" && e["id"] != historical["id"])
    });
    type_prompt(&mut input, "run after the terminal change");
    let held = hub.until(WAIT, || model_hold(&db, KEY, after));
    assert!(
        held.contains("pinned fake/primary:high") && held.contains("at thinking medium"),
        "{held}"
    );
    assert!(!seen("run after the terminal change"));
    drop(input);
    assert!(hub.stop().success());
}

/// Checks 1 and 2 with stock OMP's TUI, the tern wake by stage, and the bridge's own cost: the same
/// session and workload (ten turns, then 30 s idle) with the bridge active through the hub and with
/// OMP's extensions off in the same pseudo-terminal stand-in.
#[test]
fn tern_lead_in_stock_omp() {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = sandbox(&model, "tern", "", &|_| String::new());
    hub.start();
    // Check 1: the block runs OMP; its bridge presents the token and the hub binds the lead.
    let live = settled(&hub);
    let calls = std::fs::read_to_string(hub.root.join("bin/tern-data/calls.log")).unwrap();
    assert!(
        calls.contains("CATALY_LAUNCH=") && !calls.contains("rpc-ui"),
        "{calls}"
    );
    // Check 2 and the wake by stage.
    let runs = wakes(&hub, &model, 10);
    assert!(
        model
            .bodies()
            .iter()
            .any(|b| b.to_string().contains("wake 9"))
    );
    report("tern", &hub, &runs);

    // The bridge's cost: the same session resumed in the stand-in, the same typed workload, with
    // the bridge active (hub-hosted tern lead) and with OMP's extensions off.
    let file = PathBuf::from(live["session"]["session_file"].as_str().unwrap());
    // The last wake's turn may still run, and `lead stop` refuses a working lead.
    let pid = settled(&hub)["session"]["pid"]
        .as_u64()
        .unwrap()
        .to_string();
    let out = hub.cli(&["chat", "stop"]);
    assert!(out.status.success(), "{out:?}");
    // The stop answers once OMP is gone, so the start finds its session free.
    let running = Command::new("kill").args(["-0", &pid]).status().unwrap();
    assert!(!running.success(), "OMP {pid} still runs after the stop");
    let input = typing(&hub);
    let out = hub.cli(&["chat", "start"]);
    assert!(out.status.success(), "{out:?}");
    let mut input = input.join().unwrap();
    let live = settled(&hub);
    assert_eq!(live["session"]["session_file"], file.display().to_string());
    let with = workload(live["session"]["pid"].as_u64().unwrap(), || {
        typed_turns(&hub, &model, &mut input);
    });
    assert!(hub.cli(&["chat", "stop"]).status.success());
    drop(input);
    let argv = omp_argv(&calls, &file);
    let without = without_bridge(&hub, &model, &argv);
    eprintln!(
        "MEASURE bridge_cost with: start_rss_kib={} after_turns_rss_kib={} idle_rss_kib={} turns_cpu_ms={} idle_30s_cpu_ms={} | without: start_rss_kib={} after_turns_rss_kib={} idle_rss_kib={} turns_cpu_ms={} idle_30s_cpu_ms={}",
        with.0,
        with.1,
        with.2,
        with.3,
        with.4,
        without.0,
        without.1,
        without.2,
        without.3,
        without.4
    );
    assert!(hub.stop().success());
}

/// RSS 5 s after start, after the turns and after 30 s idle (KiB); CPU of the turns and of the idle
/// (ms).
fn workload(pid: u64, turns: impl FnOnce()) -> (u64, u64, u64, u64, u64) {
    std::thread::sleep(Duration::from_secs(5));
    let (rss0, cpu0) = usage(pid);
    turns();
    let (rss1, cpu1) = usage(pid);
    std::thread::sleep(Duration::from_secs(30));
    let (rss2, cpu2) = usage(pid);
    (rss0, rss1, rss2, cpu1 - cpu0, cpu2 - cpu1)
}

/// A fresh named pipe the next block reads as its terminal input; the writer end opens once the
/// block starts.
fn typing(hub: &TestHub) -> std::thread::JoinHandle<std::fs::File> {
    let fifo = hub.root.join("bin/tern-data/input");
    let _ = std::fs::remove_file(&fifo);
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    std::thread::spawn(move || std::fs::OpenOptions::new().write(true).open(fifo).unwrap())
}

/// Ten prompts typed at the terminal, each answered by the model before the next.
fn typed_turns(hub: &TestHub, model: &FakeModel, input: &mut std::fs::File) {
    for i in 0..10 {
        let before = model.arrivals().len();
        input.write_all(format!("typed {i}\r").as_bytes()).unwrap();
        input.flush().unwrap();
        hub.until(WAIT, || (model.arrivals().len() > before).then_some(()));
        // The answer is one chunk; give the TUI time to end the turn.
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The command line Tern ran for the first block (`/usr/bin/env` with the probe's variables, then
/// OMP), without the launch token and socket, resuming `file` with extensions off.
fn omp_argv(calls: &str, file: &Path) -> Vec<String> {
    let line = calls.lines().next().unwrap();
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|w| *w == "/usr/bin/env").unwrap();
    let mut argv: Vec<String> = words[at..]
        .iter()
        .filter(|w| !w.starts_with("CATALY_"))
        .map(|w| {
            if w.starts_with("--session-dir=") {
                format!("--resume={}", file.display())
            } else {
                (*w).to_string()
            }
        })
        .collect();
    argv.push("--no-extensions".into());
    argv
}

/// `argv` in a block of the stand-in, as the hub opens one, with the typed workload.
fn without_bridge(hub: &TestHub, model: &FakeModel, argv: &[String]) -> (u64, u64, u64, u64, u64) {
    let input = typing(hub);
    let work = hub.root.join("work");
    let out = Command::new(hub.root.join("bin/tern"))
        .args([
            "new",
            "tab",
            "--json",
            "--cwd",
            &work.display().to_string(),
            "--",
        ])
        .args(argv)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", hub.root.join("home"))
        .env("XDG_CONFIG_HOME", hub.root.join("config"))
        .env("XDG_STATE_HOME", hub.root.join("state"))
        .env("XDG_RUNTIME_DIR", hub.root.join("run"))
        .env("PI_CODING_AGENT_DIR", hub.root.join("agent"))
        .output()
        .unwrap();
    let block: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut input = input.join().unwrap();
    let pidfile = hub
        .root
        .join(format!("bin/tern-data/block-{}.pid", block["block"]));
    let pty: u64 = std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid: u64 = hub.until(WAIT, || {
        // `pgrep -P`, not `ps --ppid`: macOS `ps` has no `--ppid`.
        let out = Command::new("pgrep")
            .args(["-P", &pty.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    });
    let result = workload(pid, || typed_turns(hub, model, &mut input));
    kill(pid);
    result
}

/// The same wakes on the headless runtime, for comparison with the tern figures.
#[test]
fn headless_wake_for_comparison() {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = sandbox(&model, "headless", "", &|_| String::new());
    hub.start();
    let runs = wakes(&hub, &model, 10);
    report("headless", &hub, &runs);
    assert!(hub.stop().success());
}

/// Check 4 with stock OMP: an approval in the tern lead blocks it and the hub never answers it; an
/// `ask` form is mirrored to Discord, the owner's press answers it, and the terminal's own dialog
/// is withdrawn (the tool call ends with the Discord answer and the turn goes on).
#[test]
fn tern_dialogs_in_stock_omp() {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let fake = FakeDiscord::start();
    fake.channel(CH, 0, None);
    let mut hub = sandbox(
        &model,
        "tern",
        "tools:\n  approvalMode: always-ask\n",
        &|token| {
            format!(
                "{}form_default_after = \"10m\"\n",
                fake.config(token, OWNER, &[CH])
            )
        },
    );
    hub.start();
    settled(&hub);

    // An approval: blocked, refused to the hub, never answered.
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_301,
        OWNER,
        "TOOL please",
    ));
    let blocked = hub.until(WAIT, || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["session"]["status"] == "blocked").then_some(v)
    });
    let dialog = blocked["session"]["dialogs"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let asked = model.arrivals().len();
    let out = hub.cli(&["chat", "answer", &dialog, r#"{"value":"Allow"}"#]);
    assert!(!out.status.success());
    assert!(
        format!("{out:?}").contains("person at the terminal"),
        "{out:?}"
    );
    std::thread::sleep(Duration::from_secs(3));
    let still = hub.json(&["chat", "status", "--json"]);
    assert_eq!(still["session"]["status"], "blocked", "{still}");
    assert_eq!(
        model.arrivals().len(),
        asked,
        "the tool ran without an answer"
    );
    assert!(hub.cli(&["chat", "interrupt"]).status.success());
    settled(&hub);

    // A mirrored form answered from Discord.
    let source = 800_000_000_000_000_302u64;
    fake.say(FakeDiscord::message(CH, source, OWNER, "ASK me something"));
    let q = fake.wait(WAIT, |f| {
        f.bot_messages(CH)
            .into_iter()
            .find(|m| m["components"].as_array().is_some_and(|c| !c.is_empty()))
    });
    assert!(
        q["content"].as_str().unwrap().contains("Pick a color"),
        "{q}"
    );
    // The terminal shows its own dialog for the same form.
    let shown = Instant::now();
    while !screen(&hub).contains("Pickacolor") {
        let text = screen(&hub);
        let tail: String = text
            .chars()
            .skip(text.chars().count().saturating_sub(600))
            .collect();
        assert!(shown.elapsed() < WAIT, "no local dialog: ...{tail}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let blue = q["components"][0]["components"][1]["custom_id"]
        .as_str()
        .unwrap();
    fake.press(OWNER, CH, q["id"].as_str().unwrap(), blue);
    let answer = fake.wait(WAIT, |f| {
        f.creates().into_iter().find(|c| {
            c.body["message_reference"]["message_id"].as_str() == Some(&source.to_string())
        })
    });
    assert_eq!(answer.body["content"], "ok");
    assert!(
        model
            .bodies()
            .iter()
            .any(|b| b.to_string().contains("The user answered (at Discord)")),
        "the tool call did not end with the Discord answer"
    );
    let lead = settled(&hub);
    assert!(
        lead["session"]["dialogs"].as_array().unwrap().is_empty(),
        "{lead}"
    );
    let pid = lead["session"]["pid"].as_u64().unwrap();
    assert!(hub.stop().success());
    kill(pid);
}

/// Check 5 with stock OMP: a tern lane whose OMP is stopped past 45 s is marked lost; when the
/// same process continues, its bridge reconnects with the same session and the lane is restored.
#[test]
fn tern_lane_lost_and_restored_in_stock_omp() {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = sandbox(&model, "tern", "", &|_| "[hub]\nlanguage = \"en\"\n".into());
    hub.start();
    settled(&hub);
    hub.call(
        "lane",
        json!({ "op": "open", "key": "far-1", "title": "Work far-1", "brief": "Do the work.",
            "checks": [{ "kind": "command", "argv": ["true"] }] }),
    )
    .unwrap();
    let record = || lane_row(&hub, "far-1");
    // The lane's goal is set in stock OMP's goal mode, so the start ends running, not held.
    let rec = hub.until(WAIT, || {
        let r = record();
        (r["live"] == true
            && r["pid"].is_u64()
            && matches!(r["state"].as_str(), Some("running" | "held")))
        .then_some(r)
    });
    assert_eq!(rec["state"], "running", "{rec}");
    let (pid, session) = (rec["pid"].as_u64().unwrap(), rec["session_id"].clone());
    let stop = Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(stop.success());
    let stopped = Instant::now();
    let lost = hub.until(Duration::from_secs(90), || {
        let r = record();
        r["lost"].is_string().then_some(r)
    });
    let after = stopped.elapsed();
    assert!(
        after >= Duration::from_secs(30),
        "lost after {after:?}: {lost}"
    );
    // A silent bridge is not proof that its process ended.
    hub.until(WAIT, || {
        hub.events()
            .iter()
            .any(|e| {
                e["kind"] == "work.alert"
                    && e["subject"] == "far-1"
                    && e["text"]
                        == "far-1: Its connection is not responding. Its process may still be running."
            })
            .then_some(())
    });
    assert!(
        !hub.events()
            .iter()
            .any(|e| e["kind"] == "work.ended" && e.to_string().contains("far-1"))
    );
    let cont = Command::new("kill")
        .args(["-CONT", &pid.to_string()])
        .status()
        .unwrap();
    assert!(cont.success());
    let back = hub.until(WAIT, || {
        let r = record();
        (r["lost"].is_null() && r["live"] == true).then_some(r)
    });
    assert_eq!(
        (back["pid"].as_u64(), &back["session_id"]),
        (Some(pid), &session)
    );
    eprintln!(
        "MEASURE tern_lane_lost_after_stop_s={:.1}",
        after.as_secs_f64()
    );
    assert!(hub.stop().success());
    kill(pid);
}

/// An explicit stop interrupts a working terminal session and retains its conversation.
/// Only reopening that saved session starts another run.
#[test]
fn tern_lane_stops_while_working_and_reopens_its_conversation() {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = sandbox(&model, "tern", "", &|_| String::new());
    hub.start();
    settled(&hub);
    let kickoff = "Run this first.";
    let request = format!("{kickoff}\nCALL bash {{\"command\":\"sleep 60\"}}");
    hub.call(
        "lane",
        json!({ "op": "open", "key": "busy-1", "title": "Work busy-1", "request": request,
            "checks": [{ "kind": "command", "argv": ["true"] }] }),
    )
    .unwrap();
    let read = || {
        hub.call("lane", json!({ "op": "read", "key": "busy-1", "count": 1 }))
            .unwrap_or(Value::Null)
    };
    let state = || lane_row(&hub, "busy-1");
    // The kickoff turn runs the long `bash` call under an active goal.
    let deadline = Instant::now() + WAIT;
    loop {
        let asked = model
            .bodies()
            .iter()
            .any(|b| b.to_string().contains(kickoff));
        let r = read();
        if asked && r["status"] == "working" && r["goal"]["status"] == "active" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "kickoff not seen working under an active goal: asked {asked}, read {r}, lane {}",
            state()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(state()["state"], "running");
    let before = state();
    let asked = Instant::now();
    let out = hub.call(
        "lane",
        json!({ "op": "stop", "key": "busy-1", "reason": "owner said wait" }),
    );
    let took = asked.elapsed();
    let out = out.unwrap();
    assert!(out.as_str().unwrap().contains("closed parked"), "{out:?}");
    assert!(took < Duration::from_secs(20), "stopped after {took:?}");
    let stopped = state();
    assert_eq!(stopped["state"], "closed", "{stopped}");
    assert_eq!(stopped["live"], false, "{stopped}");
    assert_eq!(stopped["session_id"], before["session_id"]);
    assert_eq!(stopped["session_file"], before["session_file"]);
    let said = hub
        .call("lane", json!({ "op": "reopen", "key": "busy-1" }))
        .unwrap();
    let reopened = state();
    assert_eq!(
        reopened["state"], "running",
        "reopen said {said}; lane {reopened}"
    );
    assert_eq!(reopened["session_id"], before["session_id"]);
    assert_eq!(reopened["session_file"], before["session_file"]);
    assert_ne!(reopened["run_id"], before["run_id"]);
    assert_eq!(read()["goal"]["status"], "active");
    eprintln!(
        "MEASURE tern_lane_stop_while_working_s={:.1}",
        took.as_secs_f64()
    );
    let pid = state()["pid"].as_u64().unwrap();
    assert!(hub.stop().success());
    kill(pid);
}
