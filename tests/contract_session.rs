//! Contract suite, rpc cases of PATCH-12 (milestone 2): stock OMP in rpc-ui mode against a loopback
//! fake model provider, in an isolated agent directory, home and session directory. Runs only with
//! `CATALY_CONTRACT_OMP=1` (`CATALY_CONTRACT_OMP_PATH` selects the executable). Each case has 30 s.
//!
//! Cases: prompt with `prompt_result` and `session_settled` and the delivery marker in the session
//! file; follow-up; steer; abort; an approval dialog answered Deny; resume identity; lease. Then the
//! hub end to end: the lead starts, a message is written and confirmed from the session file, the
//! lead stops cleanly and resumes its session after a hub restart (acceptance check 12), also in the
//! folder its session recorded after the default folder changed, and the
//! fallback chain moves a usage-limited lead to the backup model (acceptance check 9). The bridge
//! case: inert in an ordinary session (check 11), its start-up cost, and an accepted lead. The lead's
//! tool and read-only commands run without asking, its tool named in `bash` is refused without a
//! dialog, a write still asks, the CLI stays refused and `eval` follows `[lead] eval`. An idle lead sleeps and an owner
//! message wakes it on the same session (debug builds, with the measurements of the lead's sleep).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "contract_session/cost_warning.rs"]
mod cost_warning;
#[path = "contract_session/subagents.rs"]
mod subagents;
mod support;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::contract::{enabled, installed_omp};
use support::model::{CONTEXT_WINDOW, FakeModel, models_yml};
use support::{LeadBridge, TestHub};

const CASE: Duration = Duration::from_secs(30);

/// An isolated OMP profile: agent directory with the fake provider, home, cwd and session directory.
struct Sandbox {
    root: PathBuf,
    model: FakeModel,
}

/// The whole profile (agent directory, sessions, home) goes with the sandbox, also when a test fails
/// (unless `CATALY_TEST_KEEP=1` keeps a failed one). The OMP processes are dropped before it.
impl Drop for Sandbox {
    fn drop(&mut self) {
        support::tree::release(&self.root);
    }
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        Self::with_model(tag, FakeModel::start(), &["primary", "backup", "limited"])
    }

    fn with_model(tag: &str, model: FakeModel, ids: &[&str]) -> Self {
        let root = support::unique_root(&format!("cataly-omp-{tag}"));
        for dir in ["agent", "home", "work", "sessions"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("agent/models.yml"), models_yml(model.port, ids)).unwrap();
        Self { root, model }
    }

    fn omp(&self, extra: &[String]) -> Rpc {
        self.omp_with(false, extra, &[])
    }

    /// OMP in rpc-ui mode; `discover` lets it load the agent directory's extensions (the bridge
    /// link), else only `-e` paths in `extra` load.
    fn omp_with(&self, discover: bool, extra: &[String], env: &[(&str, PathBuf)]) -> Rpc {
        let mut cmd = Command::new(installed_omp());
        cmd.args([
            "--mode",
            "rpc-ui",
            "--approval-mode",
            "always-ask",
            "--no-skills",
            "--no-rules",
            "--no-context-files",
            "--model=fake/primary",
        ])
        .args((!discover).then_some("--no-extensions"))
        .args(extra)
        .current_dir(self.root.join("work"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", self.root.join("home"))
        .env("PI_CODING_AGENT_DIR", self.root.join("agent"))
        .env("PI_NOTIFICATIONS", "off")
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    return;
                }
            }
        });
        let mut rpc = Rpc {
            child,
            stdin: Some(stdin),
            rx,
            next: 0,
            frames: Vec::new(),
        };
        rpc.until(|f| f["type"] == "ready");
        rpc
    }

    fn fresh(&self) -> Rpc {
        self.omp(&[format!(
            "--session-dir={}",
            self.root.join("sessions").display()
        )])
    }
}

struct Rpc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
    next: u32,
    /// Every frame read so far.
    frames: Vec<Value>,
}

/// A test that fails mid-conversation must not leave OMP running in the sandbox.
impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Rpc {
    fn send(&mut self, mut command: Value) -> String {
        self.next += 1;
        let id = format!("t{}", self.next);
        if command.get("type") != Some(&json!("extension_ui_response")) {
            command["id"] = json!(id);
        }
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{command}").unwrap();
        stdin.flush().unwrap();
        id
    }

    fn until(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        if let Some(v) = self.frames.iter().find(|v| f(v)) {
            return v.clone();
        }
        let deadline = Instant::now() + CASE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let frame = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("frame not seen within 30 s; saw {:#?}", self.frames));
            self.frames.push(frame.clone());
            if f(&frame) {
                return frame;
            }
        }
    }

    fn call(&mut self, command: Value) -> Value {
        let id = self.send(command);
        self.until(|f| f["type"] == "response" && f["id"] == id.as_str())
    }

    fn state(&mut self) -> Value {
        let reply = self.call(json!({"type": "get_state"}));
        assert_eq!(reply["success"], true, "{reply}");
        reply["data"].clone()
    }

    fn result_of(&mut self, id: &str) -> Value {
        self.until(|f| f["type"] == "prompt_result" && f["id"] == id)
    }

    /// Ends input and waits for OMP's own exit. This test's budget mirrors the hub's 15 s close
    /// wait; it is stretched by `CATALY_TEST_PATIENCE` on the slower runners, where an OMP that
    /// shares the host with the other contract tests can take longer to exit.
    fn close(mut self) {
        drop(self.stdin.take());
        let wait = support::patience(Duration::from_secs(15));
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                assert!(status.success(), "OMP exit {status}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!("OMP did not exit within {wait:?} of end of input");
    }
}

fn user_entry_with(file: &Path, marker: &str) -> bool {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().any(|line| {
        let v: Value = serde_json::from_str(line).unwrap_or(Value::Null);
        v["type"] == "message" && v["message"]["role"] == "user" && line.contains(marker)
    })
}

fn wait_entry(file: &Path, marker: &str) {
    let deadline = Instant::now() + CASE;
    while !user_entry_with(file, marker) {
        assert!(
            Instant::now() < deadline,
            "{marker} not in {}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn rpc_contract_against_stock_omp() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("rpc");
    let mut omp = sandbox.fresh();
    let state = omp.state();
    let (id, file) = (
        state["sessionId"].as_str().unwrap().to_string(),
        state["sessionFile"].as_str().unwrap().to_string(),
    );
    assert!(Path::new(&file).is_absolute(), "{state}");

    // prompt: admitted, a turn, its prompt_result, session_settled, the marker in a user entry.
    let p = omp.send(json!({"type": "prompt", "message": "[cataly:c1] from owner\nhello", "streamingBehavior": "followUp"}));
    let ack = omp.until(|f| f["type"] == "response" && f["id"] == p.as_str());
    assert_eq!(
        (ack["success"].clone(), ack["command"].clone()),
        (json!(true), json!("prompt"))
    );
    omp.until(|f| f["type"] == "agent_start");
    let result = omp.result_of(&p);
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["agentInvoked"], true);
    omp.until(|f| f["type"] == "session_settled");
    wait_entry(Path::new(&file), "[cataly:c1]");
    assert_eq!(omp.state()["isSettled"], true);

    // follow_up while streaming: queued, then answered after the running turn.
    let slow =
        omp.send(json!({"type": "prompt", "message": "SLOW one", "streamingBehavior": "followUp"}));
    omp.until(|f| f["type"] == "agent_start");
    let follow = omp.call(json!({"type": "follow_up", "message": "[cataly:c2] second"}));
    assert_eq!(follow["success"], true, "{follow}");
    assert_eq!(omp.result_of(&slow)["status"], "completed");
    wait_entry(Path::new(&file), "[cataly:c2]");

    // steer: admitted into a running turn.
    let slow =
        omp.send(json!({"type": "prompt", "message": "SLOW two", "streamingBehavior": "followUp"}));
    std::thread::sleep(Duration::from_millis(700));
    let steer = omp.call(json!({"type": "steer", "message": "[cataly:c3] steer now"}));
    assert_eq!(steer["success"], true, "{steer}");
    omp.result_of(&slow);
    wait_entry(Path::new(&file), "[cataly:c3]");
    omp.until(|f| f["type"] == "session_settled");

    // abort: the turn ends aborted and the session reads back idle.
    let slow = omp
        .send(json!({"type": "prompt", "message": "SLOW three", "streamingBehavior": "followUp"}));
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(omp.state()["isStreaming"], true);
    assert_eq!(omp.call(json!({"type": "abort"}))["success"], true);
    assert_eq!(omp.result_of(&slow)["status"], "aborted");
    assert_eq!(omp.state()["isStreaming"], false);

    // A tool call under always-ask opens an approval select; Deny answers it once.
    let tool = omp
        .send(json!({"type": "prompt", "message": "TOOL please", "streamingBehavior": "followUp"}));
    let dialog = omp.until(|f| f["type"] == "extension_ui_request" && f["method"] == "select");
    let options: Vec<&str> = dialog["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(options.contains(&"Deny"), "{dialog}");
    omp.send(json!({"type": "extension_ui_response", "id": dialog["id"], "value": "Deny"}));
    assert_eq!(omp.result_of(&tool)["status"], "completed");

    // Lease: a live process holds its session.
    let lease = Command::new(installed_omp())
        .args(["session", "lease", "--json", "--", &id])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", sandbox.root.join("home"))
        .env("PI_CODING_AGENT_DIR", sandbox.root.join("agent"))
        .output()
        .unwrap();
    let lease: Value = serde_json::from_slice(&lease.stdout).unwrap();
    assert!(lease["held"].to_string().contains(&id), "{lease}");
    let rpc_lease = omp.call(json!({"type": "get_session_lease", "sessionIds": [id]}));
    assert_eq!(rpc_lease["success"], true, "{rpc_lease}");
    omp.close();

    // Resume identity: the same ID and file after --resume.
    let mut resumed = sandbox.omp(&[format!("--resume={file}")]);
    let again = resumed.state();
    assert_eq!(again["sessionId"], id.as_str(), "{again}");
    assert_eq!(
        std::fs::canonicalize(again["sessionFile"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&file).unwrap()
    );
    resumed.close();
    assert_ne!(sandbox.model.seen().len(), 0);
}

/// One streamed turn: the types of the frames it brought.
fn streamed_turn(omp: &mut Rpc) -> Vec<String> {
    omp.frames.clear();
    let p = omp.send(
        json!({"type": "prompt", "message": "SLOW streamed", "streamingBehavior": "followUp"}),
    );
    assert_eq!(omp.result_of(&p)["status"], "completed");
    omp.until(|f| f["type"] == "session_settled");
    omp.frames
        .iter()
        .filter_map(|f| f["type"].as_str().map(str::to_string))
        .collect()
}

/// Filtering session events keeps completion, approval and command output on the wire.
#[test]
fn the_event_filter_keeps_named_events_and_unfiltered_frames() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("filter");
    let mut omp = sandbox.fresh();
    let all = streamed_turn(&mut omp);
    assert!(all.iter().any(|t| t == "message_update"), "{all:?}");
    let filter = omp.call(json!({"type": "set_event_filter", "events": [
        "agent_start", "agent_end", "message_end"]}));
    assert_eq!(filter["success"], true, "{filter}");
    let kept = streamed_turn(&mut omp);
    for t in [
        "agent_start",
        "agent_end",
        "message_end",
        "prompt_result",
        "session_settled",
    ] {
        assert!(kept.iter().any(|k| k == t), "{t} missing: {kept:?}");
    }
    for t in ["message_update", "message_start", "turn_start", "turn_end"] {
        assert!(!kept.iter().any(|k| k == t), "{t} sent: {kept:?}");
    }

    omp.frames.clear();
    let tool = omp
        .send(json!({"type": "prompt", "message": "TOOL please", "streamingBehavior": "followUp"}));
    let dialog = omp.until(|f| f["type"] == "extension_ui_request" && f["method"] == "select");
    omp.send(json!({"type": "extension_ui_response", "id": dialog["id"], "value": "Deny"}));
    assert_eq!(omp.result_of(&tool)["status"], "completed");
    omp.until(|f| f["type"] == "session_settled");

    let session = omp.state();
    omp.send(
        json!({"type": "prompt", "message": "/session info", "streamingBehavior": "followUp"}),
    );
    let output = omp.until(|f| f["type"] == "command_output");
    assert!(
        output["text"]
            .as_str()
            .unwrap()
            .contains(session["sessionId"].as_str().unwrap()),
        "{output}"
    );
    omp.close();
}

fn lead_hub(sandbox: &Sandbox, model: &str, extra: &str) -> TestHub {
    let mut hub = TestHub::new("");
    hub.env
        .push(("PI_CODING_AGENT_DIR".into(), sandbox.root.join("agent")));
    hub.write_config(&lead_config(model, Some(&sandbox.root.join("work")), extra));
    hub
}

/// The lead's config with stock OMP; without `cwd` the lead's default folder is the hub's home.
fn lead_config(model: &str, cwd: Option<&Path>, extra: &str) -> String {
    let cwd = cwd.map_or_else(String::new, |c| format!("cwd = \"{}\"\n", c.display()));
    format!(
        "[omp]\npath = \"{}\"\n[sessions]\nextra_flags = [\"--no-skills\", \"--no-rules\", \"--no-context-files\"]\n\
         [lead]\nmodel = \"{model}\"\n{cwd}{extra}",
        installed_omp().display(),
    )
}

fn wait_lead(hub: &TestHub, pred: impl Fn(&Value) -> bool) -> Value {
    hub.until(Duration::from_secs(60), || {
        let v = hub.json(&["chat", "status", "--json"]);
        pred(&v).then_some(v)
    })
}

/// Every saved-reset auto-redeem key of OMP 19.1.1.
const RESET_KEYS: [&str; 5] = [
    "codexResets.autoRedeem5h",
    "codexResets.autoRedeemWeekly",
    "claudeResets.autoRedeem5h",
    "claudeResets.autoRedeemWeekly",
    "claudeResets.autoRedeemFable",
];

/// A test extension that writes each key's effective value and the layer that supplied it, read
/// through OMP's public settings registry, to `CATALY_PROBE_OUT` when it loads.
const SETTINGS_PROBE: &str = r#"import { lookup } from "@oh-my-pi/pi-coding-agent/config/registry";
import { writeFileSync } from "node:fs";
export default function (pi: any) {
  const out: Record<string, unknown> = {};
  for (const key of JSON.parse(process.env.CATALY_PROBE_KEYS ?? "[]")) {
    const handle = lookup(key);
    out[key] = handle ? [handle.get(pi.pi.settings), handle.provenance(pi.pi.settings)] : null;
  }
  writeFileSync(process.env.CATALY_PROBE_OUT ?? "", JSON.stringify(out));
}
"#;

/// The reset keys as a running stock OMP session sees them with `overlay`, in a profile whose
/// global config says `yes` to every one of them (the owner's worst case).
fn effective_settings(sandbox: &Sandbox, overlay: &Path) -> Value {
    let agent = sandbox.root.join("probe-agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::copy(
        sandbox.root.join("agent/models.yml"),
        agent.join("models.yml"),
    )
    .unwrap();
    let mut global = String::new();
    for section in ["codexResets", "claudeResets"] {
        global.push_str(section);
        global.push_str(":\n");
        for key in RESET_KEYS
            .iter()
            .filter_map(|k| k.strip_prefix(section)?.strip_prefix('.'))
        {
            global.push_str("  ");
            global.push_str(key);
            global.push_str(": yes\n");
        }
    }
    global.push_str("retry:\n  modelFallback: false\n  fallbackOn: except-usage-limit\n");
    std::fs::write(agent.join("config.yml"), global).unwrap();
    let probe = sandbox.root.join("settings-probe.ts");
    std::fs::write(&probe, SETTINGS_PROBE).unwrap();
    let out = sandbox.root.join("settings-probe.json");
    let _ = std::fs::remove_file(&out);
    let mut keys = RESET_KEYS.to_vec();
    keys.extend(["retry.modelFallback", "retry.fallbackOn"]);
    let keys = PathBuf::from(serde_json::to_string(&keys).unwrap());
    let omp = sandbox.omp_with(
        false,
        &[
            format!("--config={}", overlay.display()),
            "-e".into(),
            probe.display().to_string(),
            "--no-session".into(),
        ],
        &[
            ("PI_CODING_AGENT_DIR", agent),
            ("CATALY_PROBE_OUT", out.clone()),
            ("CATALY_PROBE_KEYS", keys),
        ],
    );
    omp.close();
    serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap()
}

/// Acceptance check 12 with stock OMP, and the measurements of slice 2a.
#[test]
fn lead_end_to_end_and_resume() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("lead");
    let mut hub = lead_hub(&sandbox, "fake/primary", "");
    hub.start();
    let live = wait_lead(&hub, |v| v["phase"] == "live");
    let session = live["session"]["session_id"].as_str().unwrap().to_string();
    let file = live["session"]["session_file"]
        .as_str()
        .unwrap()
        .to_string();
    let rss = hub.json(&["status", "stats", "--json"])["rss_bytes"]
        .as_u64()
        .unwrap();
    // Wakes of an idle lead: each message waits until the previous turn ended and settled.
    let wakes = 40;
    for n in 0..wakes {
        wait_lead(&hub, |v| {
            v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle"
        });
        let out = hub.cli(&["chat", "send", &format!("hello {n}"), "--json"]);
        assert!(out.status.success(), "{out:?}");
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            ["sent", "delivered"].contains(&receipt["state"].as_str().unwrap()),
            "{receipt}"
        );
    }
    wait_lead(&hub, |v| v["sent"] == 0 && v["waiting"] == 0);
    let stats = hub.json(&["status", "stats", "--json"]);
    eprintln!(
        "MEASURE rss_lead_attached={rss} wake={} confirm={} agent_start={} store_commit={}",
        stats["wake_latency"],
        stats["confirm_latency"],
        stats["agent_start_latency"],
        stats["store_commit_latency"]
    );
    assert_eq!(stats["wake_latency"]["count"], wakes, "{stats}");
    assert_eq!(stats["confirm_latency"]["count"], wakes, "{stats}");
    // Safety pins override global settings; retry policy remains the owner's.
    let overlay: Value = serde_json::from_str(
        &std::fs::read_to_string(hub.state().join("omp-overlay.yml")).unwrap(),
    )
    .unwrap();
    assert!(overlay.get("retry").is_none(), "{overlay}");
    let effective = effective_settings(&sandbox, &hub.state().join("omp-overlay.yml"));
    for key in RESET_KEYS {
        assert_eq!(
            effective[key],
            json!(["no", "overlay"]),
            "{key} over a global yes: {effective}"
        );
    }
    assert_eq!(effective["retry.modelFallback"][0], false, "{effective}");
    assert_eq!(
        effective["retry.fallbackOn"][0], "except-usage-limit",
        "{effective}"
    );
    assert_eq!(
        overlay["goal"]["enabled"], false,
        "the lead holds no standing goal (OPC-36)"
    );

    // A clean stop (hub shutdown) and a restart resume the same session and file.
    assert!(hub.stop().success());
    hub.start();
    let again = wait_lead(&hub, |v| v["phase"] == "live");
    assert_eq!(again["session"]["session_id"], session.as_str(), "{again}");
    assert_eq!(again["session"]["session_file"], file.as_str());

    // An explicit stop, then a second start refuses nothing and resumes again.
    let stopped = hub.json(&["chat", "stop", "--json"]);
    assert_eq!(stopped["phase"], "stopped", "{stopped}");
    let started = hub.json(&["chat", "start", "--json"]);
    assert_eq!(
        started["session"]["session_id"],
        session.as_str(),
        "{started}"
    );
    let refused = hub.cli(&["chat", "start"]);
    assert!(!refused.status.success());
    assert!(hub.stop().success());
}

/// A lead an earlier default started in the home folder resumes the same session with stock OMP.
#[test]
fn lead_started_in_home_resumes_the_same_session() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("lead-home");
    let mut hub = TestHub::new("");
    hub.env
        .push(("PI_CODING_AGENT_DIR".into(), sandbox.root.join("agent")));
    let home = hub.root.join("home");
    hub.write_config(&lead_config("fake/primary", Some(&home), ""));
    hub.start();

    let live = wait_lead(&hub, |v| v["phase"] == "live");
    let file = Path::new(live["session"]["session_file"].as_str().unwrap());
    let sent = hub.cli(&["chat", "send", "remember HOME-1"]);
    assert!(sent.status.success(), "{sent:?}");
    wait_lead(&hub, |v| {
        v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle"
    });
    wait_entry(file, "HOME-1");
    let header: Value = std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .find_map(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            (entry["type"] == "session").then_some(entry)
        })
        .unwrap();
    let home = std::fs::canonicalize(hub.root.join("home")).unwrap();
    let recorded = Path::new(header["cwd"].as_str().unwrap());
    assert_eq!(std::fs::canonicalize(recorded).unwrap(), home);

    // These are the same two operations lead.restart runs after the owner's reply.
    assert_eq!(hub.json(&["chat", "stop", "--json"])["phase"], "stopped");
    let again = hub.json(&["chat", "start", "--json"]);
    assert_eq!(again["phase"], "live", "{again}");
    for field in ["session_id", "session_file", "cwd"] {
        assert_eq!(again["session"][field], live["session"][field], "{again}");
    }
    assert!(hub.stop().success());
}

/// The newest request body the fake model received whose text contains `marker`, as JSON text.
fn body_with(model: &FakeModel, marker: &str) -> Option<String> {
    model
        .bodies()
        .iter()
        .rev()
        .map(Value::to_string)
        .find(|b| b.contains(marker))
}

/// The owner's 0.1.1 update with stock OMP: a lead started in another folder than today's default,
/// with OMP's per-session folder holding a subagent transcript next to its session file, resumes the
/// same session in its recorded folder after a hub restart, its next request carries the earlier
/// turn, and the hub reports it resumed.
#[test]
fn lead_resumes_in_its_recorded_folder_after_the_default_changed() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("lead-folder");
    let mut hub = lead_hub(&sandbox, "fake/primary", "");
    hub.start();
    let live = wait_lead(&hub, |v| v["phase"] == "live");
    assert!(
        hub.cli(&["chat", "send", "remember OSPREY-1"])
            .status
            .success()
    );
    wait_lead(&hub, |v| {
        v["sent"] == 0
            && v["waiting"] == 0
            && v["session"]["status"] == "idle"
            && body_with(&sandbox.model, "OSPREY-1").is_some()
    });
    let file = PathBuf::from(live["session"]["session_file"].as_str().unwrap());
    assert!(hub.stop().success());

    // OMP's per-session folder with a subagent transcript, and a new default folder (Cataly's own).
    let artifacts = file.with_extension("");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(
        artifacts.join("Scout.jsonl"),
        json!({"type": "session", "version": 3, "id": "sub", "cwd": sandbox.root.join("work")})
            .to_string()
            + "\n",
    )
    .unwrap();
    hub.write_config(&lead_config("fake/primary", None, ""));
    hub.start();
    let again = wait_lead(&hub, |v| v["phase"] == "live");
    for field in ["session_id", "session_file"] {
        assert_eq!(again["session"][field], live["session"][field], "{again}");
    }
    assert_eq!(
        again["session"]["cwd"].as_str().map(PathBuf::from),
        Some(std::fs::canonicalize(sandbox.root.join("work")).unwrap()),
        "{again}"
    );
    let resumed = hub.until(Duration::from_secs(60), || {
        let r = hub.json(&["status", "--json"])["resumed"].clone();
        r.is_object().then_some(r)
    });
    assert_eq!(resumed["lead_start"], "resumed", "{resumed}");
    assert_eq!(resumed["lead"], true, "{resumed}");

    assert!(
        hub.cli(&["chat", "send", "and now OSPREY-2"])
            .status
            .success()
    );
    let next = hub.until(Duration::from_secs(60), || {
        body_with(&sandbox.model, "OSPREY-2")
    });
    assert!(next.contains("OSPREY-1"), "the lead's history: {next}");
    assert!(hub.stop().success());
}

/// The fake catalogue of the selector cases: a reasoning model, one whose efforts stop at medium,
/// a literal ID ending in a level, and an `ollama` ID with a colon part.
fn selector_models(port: u16) -> String {
    let model = |id: &str, thinking: &str| {
        format!(
            "      - id: \"{id}\"\n        name: Fake {id}\n        reasoning: true\n{thinking}        contextWindow: 32768\n        maxTokens: 1024\n"
        )
    };
    let capped = "        thinking:\n          mode: effort\n          efforts: [low, medium]\n";
    format!(
        "providers:\n  fake:\n    baseUrl: http://127.0.0.1:{port}/v1\n    api: openai-completions\n    auth: none\n    models:\n{}{}{}  ollama:\n    baseUrl: http://127.0.0.1:{port}/v1\n    api: openai-completions\n    auth: none\n    models:\n{}",
        model("primary", ""),
        model("plain", capped),
        model("glm:high", ""),
        model("qwen:14b", ""),
    )
}

/// HOST req. 27 against stock OMP: the lead's selector is judged by what OMP resolves it to.
/// `x:high` verifies; a literal ID with a colon and `ollama/qwen:14b` verify as whole IDs. A level
/// OMP clamps and a bridge whose hello predates the capability (unverified) are reported by the
/// model check while the headless lead keeps taking input (O11).
#[test]
fn model_selectors_are_verified_against_stock_omp() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("selectors");
    std::fs::write(
        sandbox.root.join("agent/models.yml"),
        selector_models(sandbox.model.port),
    )
    .unwrap();
    // An old bridge in place of the installed one: hosted sessions refuse extension flags, so a
    // wrapper around stock OMP loads only that file in a session's rpc-ui process (not the probe).
    let run = |selector: &str, old: Option<&Path>| {
        let mut hub = lead_hub(&sandbox, selector, "");
        if let Some(old) = old {
            let real = installed_omp();
            let wrapper = sandbox.root.join("omp-old-bridge");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\ncase \" $* \" in\n*' --no-session '*) ;;\n*' --mode rpc-ui '*) exec '{real}' \"$@\" --no-extensions -e '{old}' ;;\nesac\nexec '{real}' \"$@\"\n",
                    real = real.display(),
                    old = old.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(
                &wrapper,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
            let config = lead_config(selector, Some(&sandbox.root.join("work")), "").replace(
                &format!("path = \"{}\"", real.display()),
                &format!("path = \"{}\"", wrapper.display()),
            );
            hub.write_config(&config);
        }
        hub.start();
        // A pid comes before the hub reads OMP's state; until then the session is `unknown` and
        // takes no input whatever the model check says, so judge it once its state is read.
        let live = wait_lead(&hub, |v| {
            v["phase"] == "live"
                && v["session"]["pid"].is_u64()
                && v["session"]["status"] != "unknown"
        });
        assert!(hub.stop().success());
        live
    };
    for (selector, model) in [
        ("fake/primary:high", "fake/primary"),
        ("fake/primary:auto", "fake/primary"),
        ("fake/glm:high", "fake/glm:high"),
        ("ollama/qwen:14b", "ollama/qwen:14b"),
    ] {
        let live = run(selector, None);
        assert_eq!(
            live["session"]["input_blocked"], false,
            "{selector}: {live}"
        );
        assert_eq!(live["session"]["model"], model, "{selector}: {live}");
    }
    let clamped = run("fake/plain:high", None);
    assert_eq!(clamped["session"]["input_blocked"], false, "{clamped}");
    let check = clamped["model_check"].as_str().unwrap_or_default();
    assert!(
        check.contains("thinking high requested, OMP reports medium"),
        "{clamped}"
    );
    // The extension as it was before the capability: the same bridge without it in its hello.
    let current = TestHub::new("").command(&["extension"]).output().unwrap();
    let current = String::from_utf8(current.stdout).unwrap();
    let older = current.replacen("...ids, ...caps, ", "...ids, ", 1);
    assert_ne!(older, current, "the hello changed shape");
    let old = sandbox.root.join("old-cataly.ts");
    std::fs::write(&old, older).unwrap();
    let unverified = run("fake/primary:high", Some(&old));
    assert_eq!(
        unverified["session"]["input_blocked"], false,
        "{unverified}"
    );
    let check = unverified["model_check"].as_str().unwrap_or_default();
    assert!(
        check.starts_with("model unverified") && check.contains("older than the hub"),
        "{unverified}"
    );
}

#[test]
fn headless_model_switch_selects_the_stock_catalog_upstream() {
    const ROUTED: &str = "openrouter/cataly-route:q4";
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("catalog-upstream");
    let models = format!(
        r#"{}  openrouter:
    baseUrl: http://127.0.0.1:{}/v1
    api: openai-completions
    auth: none
    models:
      - id: "cataly-route:q4"
        name: Routed
        reasoning: true
        contextWindow: 32768
        maxTokens: 1024
        compat:
          openRouterRouting:
            only: [openai]
"#,
        models_yml(sandbox.model.port, &["primary"]),
        sandbox.model.port,
    );
    std::fs::write(sandbox.root.join("agent/models.yml"), models).unwrap();
    let mut hub = lead_hub(&sandbox, "fake/primary", "");
    hub.start();
    let before = wait_lead(&hub, |v| {
        v["phase"] == "live" && v["session"]["status"] == "idle"
    });

    let wrong_route = format!("{ROUTED}@anthropic:low");
    let refused = hub.cli(&["chat", "model", &wrong_route]);
    assert!(!refused.status.success(), "{refused:?}");
    let unchanged = hub.json(&["chat", "status", "--json"]);
    for field in ["model", "upstream", "thinking"] {
        assert_eq!(unchanged["session"][field], before["session"][field]);
    }

    let matching_route = format!("{ROUTED}@openai:low");
    let changed = hub.cli(&["chat", "model", &matching_route]);
    assert!(changed.status.success(), "{changed:?}");
    let live = hub.json(&["chat", "status", "--json"]);
    assert_eq!(live["session"]["model"], ROUTED, "{live}");
    assert_eq!(live["session"]["upstream"], "openai", "{live}");
    assert_eq!(live["session"]["thinking"], "low", "{live}");
    assert!(hub.stop().success());
}

/// Acceptance check 9 with stock OMP: a usage-limited model falls back along the owner's chain.
#[test]
fn lead_falls_back_along_the_owner_chain() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("fallback");
    std::fs::write(
        sandbox.root.join("agent/config.yml"),
        "retry:\n  modelFallback: true\n  fallbackOn: usage-limit\n\
         \x20 fallbackRevertPolicy: cooldown-expiry\n  fallbackChains:\n    default: [fake/backup]\n",
    )
    .unwrap();
    let mut hub = lead_hub(&sandbox, "fake/limited", "");
    hub.start();
    wait_lead(&hub, |v| v["phase"] == "live");
    let overlay: Value = serde_json::from_str(
        &std::fs::read_to_string(hub.state().join("omp-overlay.yml")).unwrap(),
    )
    .unwrap();
    assert!(overlay.get("retry").is_none(), "{overlay}");
    assert!(hub.cli(&["chat", "send", "hello"]).status.success());
    let kinds = hub.until(Duration::from_secs(60), || {
        let kinds = hub.event_kinds();
        kinds
            .iter()
            .any(|k| k == "session.fallback" || k == "session.quota_blocked")
            .then_some(kinds)
    });
    eprintln!(
        "fallback events: {kinds:?}; models asked: {:?}",
        sandbox.model.seen()
    );
    assert!(kinds.iter().any(|k| k == "session.fallback"), "{kinds:?}");
    // A second turn runs on the fallback model; the one move stays one quiet event.
    let settled =
        |v: &Value| v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle";
    wait_lead(&hub, settled);
    assert!(hub.cli(&["chat", "send", "hello again"]).status.success());
    let idle = wait_lead(&hub, settled);
    assert_eq!(idle["session"]["model"], "fake/backup", "{idle}");
    let fallbacks: Vec<Value> = hub
        .events()
        .into_iter()
        .filter(|e| e["kind"] == "session.fallback")
        .collect();
    assert_eq!(fallbacks.len(), 1, "{fallbacks:?}");
    assert_eq!(fallbacks[0]["urgent"], false);
    assert!(sandbox.model.seen().iter().any(|m| m == "backup"));
    // A reported fallback is never an unexpected model (DESIGN 6.1).
    let kinds = hub.event_kinds();
    assert!(
        !kinds.iter().any(|k| k == "session.model_unexpected"),
        "{kinds:?}"
    );
    assert!(hub.stop().success());
}

/// Stock OMP keeps a refusal's fallback for good (it pins it and sets no cooldown): the hub returns
/// the lead to its configured model before the next turn through OMP's public `set_model`.
#[test]
fn a_refusal_fallback_ends_at_the_next_turn() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("refusal");
    // Claude on the Anthropic messages API beside the chain's backup.
    let models = format!(
        "{}  claudish:\n    baseUrl: http://127.0.0.1:{}/v1\n    api: anthropic-messages\n    auth: none\n    \
         models:\n      - id: claude\n        name: Fake Claude\n        contextWindow: {CONTEXT_WINDOW}\n        maxTokens: 1024\n",
        models_yml(sandbox.model.port, &["backup"]),
        sandbox.model.port
    );
    std::fs::write(sandbox.root.join("agent/models.yml"), models).unwrap();
    std::fs::write(
        sandbox.root.join("agent/config.yml"),
        "retry:\n  modelFallback: true\n  fallbackOn: any\n\
         \x20 fallbackRevertPolicy: cooldown-expiry\n  fallbackChains:\n    default: [fake/backup]\n",
    )
    .unwrap();
    let mut hub = lead_hub(&sandbox, "claudish/claude", "");
    hub.start();
    let settled =
        |v: &Value| v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle";
    wait_lead(&hub, |v| v["phase"] == "live" && settled(v));
    assert!(hub.cli(&["chat", "send", "REFUSE this"]).status.success());
    let fallen = wait_lead(&hub, |v| settled(v) && v["session"]["fallback"].is_object());
    assert_eq!(fallen["session"]["model"], "fake/backup", "{fallen}");
    assert_eq!(fallen["session"]["fallback"]["limit"], false, "{fallen}");
    assert!(
        fallen["session"]["fallback"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Request failed: Refusal (cyber)"),
        "{fallen}"
    );
    assert!(hub.cli(&["chat", "send", "hello again"]).status.success());
    let back = wait_lead(&hub, |v| {
        settled(v)
            && v["session"]["fallback"].is_null()
            && v["session"]["model"] == "claudish/claude"
    });
    eprintln!("models asked: {:?}; {back}", sandbox.model.seen());
    // Refused on Claude, answered on the backup, then Claude again for the next turn.
    let seen = sandbox.model.seen();
    assert_eq!(seen.last().map(String::as_str), Some("claude"), "{seen:?}");
    assert!(seen.iter().any(|m| m == "backup"), "{seen:?}");
    let kinds = hub.event_kinds();
    for kind in ["session.fallback", "session.fallback_recovered"] {
        assert_eq!(
            kinds.iter().filter(|k| *k == kind).count(),
            1,
            "{kind}: {kinds:?}"
        );
    }
    assert!(
        !kinds.iter().any(|k| k == "session.model_unexpected"),
        "{kinds:?}"
    );
    assert!(hub.stop().success());
}

/// Loads the installed bridge through a counting proxy of OMP's extension API and records what it
/// registered, the entries it wrote and its own load cost (import plus factory) inside OMP.
const PROBE: &str = r#"import { writeFileSync } from "node:fs";
export default async function probe(pi: any) {
	const seen = { on: [] as string[], tools: [] as string[], entries: [] as string[], loadMs: 0 };
	const dump = () => writeFileSync(process.env.CATALY_PROBE_OUT!, JSON.stringify(seen));
	const proxy = new Proxy(pi, {
		get(t: any, k: string | symbol) {
			if (k === "on") return (n: string, h: any) => (seen.on.push(n), t.on(n, h));
			if (k === "registerTool") return (d: any) => (seen.tools.push(d.name), t.registerTool(d));
			if (k === "appendEntry") return (c: string, d: any) => (seen.entries.push(c), t.appendEntry(c, d));
			const v = t[k];
			return typeof v === "function" ? v.bind(t) : v;
		},
	});
	const t0 = performance.now();
	const bridge = await import(process.env.CATALY_PROBE_BRIDGE!);
	bridge.default(proxy);
	seen.loadMs = performance.now() - t0;
	dump();
	for (const e of ["session_start", "agent_end", "session_shutdown"]) pi.on(e, dump);
}
"#;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// One prompt through an ordinary (non-Cataly) session; returns once OMP has exited.
fn ordinary_turn(mut omp: Rpc) {
    let p =
        omp.send(json!({"type": "prompt", "message": "hello", "streamingBehavior": "followUp"}));
    assert_eq!(omp.result_of(&p)["status"], "completed");
    omp.close();
}

/// OMP runs in which the bridge's load cost is measured; the bound applies to the fastest.
const LOAD_RUNS: usize = 7;

/// Acceptance check 11 and the bridge contract case (PATCH-12 "bridge load and inert behaviour"):
/// in an ordinary OMP session the installed bridge registers only the session start and switch
/// handlers, writes nothing and never connects; its own load cost inside OMP is measured, and OMP's
/// start-up with and without the link.
#[test]
fn bridge_in_stock_omp() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("bridge");
    let mut linker = TestHub::new("");
    linker
        .env
        .push(("PI_CODING_AGENT_DIR".into(), sandbox.root.join("agent")));
    let link = linker.link_bridge();
    let target = std::fs::read_link(&link).unwrap();
    // A listener where the bridge would connect: any accept means it was not inert.
    let socket = sandbox.root.join("hub.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let probe = sandbox.root.join("probe.ts");
    std::fs::write(&probe, PROBE).unwrap();
    let out = sandbox.root.join("probe.json");
    let env = [
        ("CATALY_SOCKET", socket.clone()),
        ("CATALY_PROBE_OUT", out.clone()),
        ("CATALY_PROBE_BRIDGE", target.clone()),
    ];

    // Inert, observed through the probe (the link is set aside so the bridge loads once per run).
    // The load is measured in several OMP runs and the 5 ms bound applies to the fastest: one run
    // under host load can stall for longer while the bridge is fine (build notes, "Timing bounds
    // under load").
    let parked = sandbox.root.join("cataly.ts.parked");
    std::fs::rename(&link, &parked).unwrap();
    let sessions = format!("--session-dir={}", sandbox.root.join("sessions").display());
    let mut loads = Vec::with_capacity(LOAD_RUNS);
    for _ in 0..LOAD_RUNS {
        ordinary_turn(sandbox.omp_with(
            false,
            &["-e".into(), probe.display().to_string(), sessions.clone()],
            &env,
        ));
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(
            seen["on"],
            json!(["session_start", "session_switch"]),
            "{seen}"
        );
        assert_eq!(seen["tools"], json!([]), "{seen}");
        assert_eq!(seen["entries"], json!([]), "{seen}");
        loads.push(seen["loadMs"].as_f64().unwrap());
    }
    let load_ms = loads.iter().copied().fold(f64::INFINITY, f64::min);

    // Inert through the real link, discovered by OMP itself.
    std::fs::rename(&parked, &link).unwrap();
    ordinary_turn(sandbox.omp_with(true, std::slice::from_ref(&sessions), &env));
    assert!(
        listener.accept().is_err(),
        "an ordinary session connected to the hub socket"
    );
    for body in sandbox.model.bodies() {
        assert!(!has_chat_guidance(&body), "guidance in an ordinary session");
        for tool in ["cataly", "cataly_work", "cataly_lead", "cataly_lane"] {
            assert!(
                !body["tools"].as_array().is_some_and(|tools| tools
                    .iter()
                    .any(|entry| entry["function"]["name"] == tool || entry["name"] == tool)),
                "hub tool {tool} in an ordinary session"
            );
        }
    }
    for entry in std::fs::read_dir(sandbox.root.join("sessions")).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        assert!(
            !text.contains("\"customType\":\"cataly\""),
            "marker written"
        );
    }

    let [with, empty, none] = startup_medians(&sandbox, &link, &parked, &sessions, &env);
    eprintln!(
        "MEASURE bridge_load_in_omp_ms={load_ms:.2} (fastest of {loads:.2?}) omp_ready_ms \
         link={with:.1} empty_extension={empty:.1} no_extension={none:.1}; link minus empty={:.1}",
        with - empty
    );
    assert!(
        load_ms < 5.0,
        "bridge import and factory took {load_ms:.2} ms at best ({loads:.2?})"
    );
    assert!(
        listener.accept().is_err(),
        "a start-up run connected to the hub socket"
    );
    drop(linker);
}

/// OMP start-up (spawn to `ready`) medians, interleaved: with the bridge link; with only an empty
/// extension (OMP's own cost of loading any extension); with no extension at all.
fn startup_medians(
    sandbox: &Sandbox,
    link: &Path,
    parked: &Path,
    sessions: &str,
    env: &[(&str, PathBuf)],
) -> [f64; 3] {
    let noop = sandbox.root.join("agent/extensions/noop.ts");
    let noop_parked = sandbox.root.join("noop.ts.parked");
    std::fs::write(
        &noop_parked,
        "export default function noop(_pi: unknown) {}\n",
    )
    .unwrap();
    let mut runs: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    std::fs::rename(link, parked).unwrap();
    for n in 0..30 {
        let variant = n % 3;
        match variant {
            0 => std::fs::rename(parked, link).unwrap(),
            1 => {
                std::fs::rename(link, parked).unwrap();
                std::fs::rename(&noop_parked, &noop).unwrap();
            }
            _ => std::fs::rename(&noop, &noop_parked).unwrap(),
        }
        let started = Instant::now();
        let omp = sandbox.omp_with(true, &[sessions.to_string()], env);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        omp.close();
        runs[variant].push(ms);
    }
    std::fs::rename(parked, link).unwrap();
    runs.map(median)
}

/// Compare the actual model request with the shipped guidance, independent of its wording.
fn has_chat_guidance(body: &Value) -> bool {
    let tool = if std::env::var("CATALY_CONTRACT_LEGACY_BRIDGE").as_deref() == Ok("1") {
        "cataly_lead"
    } else {
        "cataly"
    };
    let guidance = include_str!("../assets/lead.md")
        .trim()
        .replace("`cataly` tool", &format!("`{tool}` tool"));
    let encoded = serde_json::to_string(&guidance).unwrap();
    body["messages"]
        .to_string()
        .contains(&encoded[1..encoded.len() - 1])
}

/// An accepted session gets one executable tool, no advertised alias, and the session marker.
#[test]
fn bridge_accepted_lead_in_stock_omp() {
    if !enabled() {
        return;
    }
    let lead_box = Sandbox::new("bridgelead");
    // The same contract can run against a wrapper loading the previous shipped extension.
    let tool = if std::env::var("CATALY_CONTRACT_LEGACY_BRIDGE").as_deref() == Ok("1") {
        "cataly_lead"
    } else {
        "cataly"
    };
    let mut hub = lead_hub(&lead_box, "fake/primary", "");
    hub.start();
    let live = wait_lead(&hub, |v| {
        v["phase"] == "live" && v["bridge"]["connected"] == true
    });
    assert!(
        live["bridge"]["session"] == live["session"]["session_id"],
        "{live}"
    );
    assert!(hub.cli(&["chat", "send", "bridge check"]).status.success());
    let last = hub.until(Duration::from_secs(60), || {
        let bodies = lead_box.model.bodies();
        let last = bodies.last()?;
        last.to_string()
            .contains("bridge check")
            .then(|| last.clone())
    });
    wait_lead(&hub, |v| v["sent"] == 0 && v["waiting"] == 0);
    assert!(has_chat_guidance(&last), "no guidance in the model request");
    // The bridge registers the tool `essential`, so OMP offers it as a top-level tool even with its
    // default `tools.commands`, never as a command mounted in `bash` (DESIGN 12.2 A13).
    let tools = last["tools"].as_array().unwrap();
    let offered = |name: &str| {
        tools
            .iter()
            .filter(|entry| entry["function"]["name"] == name || entry["name"] == name)
            .count()
    };
    assert_eq!(offered(tool), 1, "{last}");
    for alias in ["cataly", "cataly_lead", "cataly_work", "cataly_lane"]
        .into_iter()
        .filter(|name| *name != tool)
    {
        assert_eq!(offered(alias), 0, "{last}");
    }
    let file = live["session"]["session_file"].as_str().unwrap();
    let text = std::fs::read_to_string(file).unwrap();
    assert!(
        text.contains("\"customType\":\"cataly\""),
        "no session marker"
    );
    let result = lead_calls(&hub, &lead_box.model, tool, &json!({"op": "work.status"}));
    assert_eq!(result, json!("[]").to_string(), "{result}");
    assert!(hub.stop().success());
}

/// Saved OMP denials must still protect a tool after its public name changes.
#[test]
fn a_saved_legacy_tool_denial_blocks_the_renamed_tool() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("legacy-denial");
    std::fs::write(
        sandbox.root.join("agent/config.yml"),
        "tools:\n  approval:\n    cataly_lead: deny\n",
    )
    .unwrap();
    let mut hub = lead_hub(&sandbox, "fake/primary", "");
    hub.start();
    wait_lead(&hub, |v| {
        v["phase"] == "live" && v["bridge"]["connected"] == true
    });
    let refused = lead_calls(
        &hub,
        &sandbox.model,
        "cataly",
        &json!({
            "op": "work.open", "key": "denied", "title": "Must not start",
            "request": "This call is denied by the owner's saved policy.",
            "checks": [{"kind": "owner", "text": "Review"}],
        }),
    );
    assert!(refused.contains("blocked by user policy"), "{refused}");
    assert_eq!(hub.json(&["status", "work", "--json"]), json!([]));
    assert!(hub.stop().success());
}

/// Public renames must neither duplicate work nor broaden an authenticated session's role.
#[test]
fn bridge_aliases_share_work_open_and_report_paths() {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.fixture("omp", "turns", Some(""));
    let cwd = hub.root.join("work");
    std::fs::create_dir(&cwd).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[cataly]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n\
         [work]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        cwd.display(),
        cwd.display(),
    ));
    let request_file = cwd.join("request.txt");
    std::fs::write(&request_file, "Review the request from this file.").unwrap();
    hub.start();
    let (mut bridge, hello) = LeadBridge::connect(&hub);
    assert_eq!(hello["role"], "lead");
    assert_eq!(hello["tools"][0]["name"], "cataly");
    let call = |bridge: &mut LeadBridge, tool, input| {
        bridge.call("bridge.tool", &json!({ "tool": tool, "input": input }))
    };
    for (key, canonical, legacy, value) in [
        (
            "inline-request",
            "request",
            "brief",
            json!("Review this request."),
        ),
        (
            "file-request",
            "request_file",
            "brief_file",
            json!(request_file),
        ),
    ] {
        let mut open = json!({
            "op": "work.open", "key": key, "request_id": key, "title": "Review",
            "checks": [{ "kind": "owner", "text": "Review the result" }],
        });
        open[canonical] = value.clone();
        let first = call(&mut bridge, "cataly", open.clone());
        assert_eq!(first["error"], false, "{first}");
        let first: Value = serde_json::from_str(first["text"].as_str().unwrap()).unwrap();
        assert_eq!(first["outcome"], "started", "{first}");

        open[legacy] = value;
        let ambiguous = call(&mut bridge, "cataly", open.clone());
        assert_eq!(ambiguous["error"], true, "{ambiguous}");
        open.as_object_mut().unwrap().remove(canonical);
        open["op"] = json!("lane.open");
        let repeat = call(&mut bridge, "cataly_lead", open);
        assert_eq!(repeat["error"], false, "{repeat}");
        let repeat: Value = serde_json::from_str(repeat["text"].as_str().unwrap()).unwrap();
        assert_eq!(repeat["repeat"], true, "{repeat}");
    }
    let canonical = call(&mut bridge, "cataly", json!({ "op": "chat.restart" }));
    let legacy = call(&mut bridge, "cataly_lead", json!({ "op": "lead.restart" }));
    assert_eq!(canonical["error"], true, "{canonical}");
    assert_eq!(
        canonical, legacy,
        "both names require the same owner authorization"
    );

    reports_keep_alias_authority(&hub, &mut bridge);
    alias_warnings(&hub);
}

fn reports_keep_alias_authority(hub: &TestHub, bridge: &mut LeadBridge) {
    let status = bridge.call(
        "bridge.tool",
        &json!({
            "tool": "cataly", "input": { "op": "work.status", "key": "file-request" }
        }),
    );
    assert_eq!(status["error"], false, "{status}");
    let status: Value = serde_json::from_str(status["text"].as_str().unwrap()).unwrap();
    let session = &status[0];
    assert_eq!(session["key"], "file-request");
    let transcript = std::fs::read_to_string(session["session_file"].as_str().unwrap()).unwrap();
    assert!(transcript.contains("Review the request from this file."));
    let switched = bridge.call(
        "bridge.switch",
        &json!({
            "session": session["session_id"], "file": session["session_file"], "reason": "resume",
        }),
    );
    assert_eq!(switched["role"], "lane");
    assert_eq!(switched["tools"][0]["name"], "cataly_work");
    for (tool, needs, text, allowed) in [
        ("cataly_work", "cataly", "Canonical report", true),
        ("cataly_lane", "lead", "Legacy report", true),
        ("cataly_lead", "lead", "Wrong role's report", false),
    ] {
        let report = bridge.call(
            "bridge.tool",
            &json!({
                "tool": tool, "input": { "op": "report", "needs": needs, "text": text }
            }),
        );
        assert_eq!(report["error"], !allowed, "{report}");
    }
    let reports = hub
        .call("lane", json!({ "op": "reports", "key": "file-request" }))
        .unwrap();
    let mut texts: Vec<&str> = reports
        .as_array()
        .unwrap()
        .iter()
        .map(|report| report["text"].as_str().unwrap())
        .collect();
    texts.sort_unstable();
    assert_eq!(texts, ["Canonical report", "Legacy report"]);
}

fn alias_warnings(hub: &TestHub) {
    let log = std::fs::read_to_string(hub.state().join("logs/hub.log")).unwrap();
    let warnings: Vec<Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    for (old, canonical) in [
        ("lane.open", "work.open"),
        ("brief", "request"),
        ("brief_file", "request_file"),
        ("lead.restart", "chat.restart"),
        ("cataly_lead", "cataly"),
        ("cataly_lane", "cataly_work"),
        ("needs: lead", "needs: cataly"),
    ] {
        assert!(
            warnings.iter().any(|line| line["level"] == "warn"
                && line["old"] == old
                && line["use"] == canonical),
            "{old} → {canonical}"
        );
    }
}

/// Resident memory of one process in bytes (Linux `/proc`); `None` elsewhere or once it is gone.
#[cfg(debug_assertions)]
fn rss_of(pid: u64) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kb = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb * 1024)
}

/// The lead's sleep with stock OMP and its bridge: an idle lead sleeps (its OMP ends) and an owner
/// message resumes the same session. Measures the lead OMP's RSS awake, the hub's RSS awake and
/// asleep, and per wake the time from `lead send` to the lead live again, to the bridge of the same
/// session accepted by the hub, and to the model request carrying the message.
///
/// Debug builds only: the 4 s idle time comes from `CATALY_IDLE_SLEEP`, which only a debug hub
/// reads (a release hub keeps the 5-minute minimum). CI runs it in its own debug step.
#[cfg(debug_assertions)]
#[test]
fn lead_sleeps_and_wakes_against_stock_omp() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("sleep");
    let mut hub = lead_hub(&sandbox, "fake/primary", "");
    hub.env
        .push(("CATALY_IDLE_SLEEP".into(), PathBuf::from("4s")));
    hub.start();
    let first = wait_lead(&hub, |v| {
        v["phase"] == "live" && v["bridge"]["connected"] == true
    });
    let session = first["session"]["session_id"].clone();
    for n in 0..5 {
        let marker = format!("SLEEP-{n}");
        let awake = wait_lead(&hub, |v| {
            v["phase"] == "live" && v["sent"] == 0 && v["waiting"] == 0
        });
        assert!(
            hub.cli(&["chat", "send", &format!("hello {marker}")])
                .status
                .success()
        );
        hub.until(Duration::from_secs(60), || {
            body_with(&sandbox.model, &marker)
        });
        wait_lead(&hub, |v| {
            v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle"
        });
        let pid = awake["session"]["pid"].as_u64().unwrap();
        let omp_awake = rss_of(pid).unwrap_or(0);
        let hub_awake = hub.json(&["status", "stats", "--json"])["rss_bytes"].clone();
        let slept = wait_lead(&hub, |v| v["phase"] == "asleep");
        assert_eq!(slept["asleep"]["session_id"], session, "{slept}");
        hub.until(Duration::from_secs(30), || {
            rss_of(pid).is_none().then_some(())
        });
        std::thread::sleep(Duration::from_secs(1));
        let hub_asleep = hub.json(&["status", "stats", "--json"])["rss_bytes"].clone();
        eprintln!(
            "MEASURE cycle={n} omp_awake_rss={omp_awake} hub_awake_rss={hub_awake} hub_asleep_rss={hub_asleep}"
        );

        let wake_marker = format!("WAKE-{n}");
        let sent = Instant::now();
        assert!(
            hub.cli(&["chat", "send", &format!("wake {wake_marker}")])
                .status
                .success()
        );
        let (mut live, mut bridge, mut model) = (None, None, None);
        loop {
            let v = hub.json(&["chat", "status", "--json"]);
            if live.is_none() && v["phase"] == "live" {
                assert_eq!(v["session"]["session_id"], session, "{v}");
                live = Some(sent.elapsed());
            }
            if bridge.is_none()
                && v["bridge"]["connected"] == true
                && v["bridge"]["session"] == session
            {
                bridge = Some(sent.elapsed());
            }
            if model.is_none() && body_with(&sandbox.model, &wake_marker).is_some() {
                model = Some(sent.elapsed());
            }
            if live.is_some() && bridge.is_some() && model.is_some() {
                break;
            }
            assert!(sent.elapsed() < Duration::from_secs(60), "no wake: {v}");
        }
        let ms = |d: Option<Duration>| d.map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        eprintln!(
            "MEASURE wake={n} send_to_live_ms={:.0} send_to_bridge_ms={:.0} send_to_model_ms={:.0}",
            ms(live),
            ms(bridge),
            ms(model)
        );
    }
    assert!(hub.stop().success());
}

/// The lead's tool name as the hub registers it.
const LEAD_TOOL: &str = "cataly";

/// Every tool result the fake model was sent: call ID, tool name and content, in order.
fn tool_results(model: &FakeModel) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for body in model.bodies() {
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        for (call, result) in messages.iter().zip(messages.iter().skip(1)) {
            let call = &call["tool_calls"][0];
            let id = result["tool_call_id"].as_str().unwrap_or_default();
            if result["role"] == "tool" && !out.iter().any(|(seen, ..)| seen == id) {
                let name = call["function"]["name"].as_str().unwrap_or_default();
                out.push((id.into(), name.into(), result["content"].to_string()));
            }
        }
    }
    out
}

/// The lead's open approval dialogs.
fn dialogs(hub: &TestHub) -> Vec<Value> {
    let v = hub.json(&["chat", "status", "--json"]);
    v["session"]["dialogs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Sends the owner message that makes the fake model call `tool` with `args` once and returns that
/// call's result once the turn has settled. Nobody answers dialogs here, so a call that asked could
/// never return; one that opens a dialog fails at once.
fn lead_calls(hub: &TestHub, model: &FakeModel, tool: &str, args: &Value) -> String {
    let before = tool_results(model).len();
    let text = format!("Run this.\nCALL {tool} {args}");
    assert!(hub.cli(&["chat", "send", &text]).status.success());
    let result = hub.until(Duration::from_secs(60), || {
        let asked = dialogs(hub);
        assert!(asked.is_empty(), "{tool} {args} asked: {asked:?}");
        let all = tool_results(model);
        all.get(before..)?
            .iter()
            .find(|(_, name, _)| name == tool)
            .map(|(.., content)| content.clone())
    });
    wait_lead(hub, |v| v["sent"] == 0 && v["waiting"] == 0);
    eprintln!("lead {tool} {args}: {result}");
    result
}

/// Like [`lead_calls`] for a call that must ask: returns the approval dialog OMP opened and the
/// call's result after the dialog is answered with the first option starting with `answer`.
fn lead_asks(
    hub: &TestHub,
    model: &FakeModel,
    tool: &str,
    args: &Value,
    answer: &str,
) -> (Value, String) {
    let before = tool_results(model).len();
    let text = format!("Run this.\nCALL {tool} {args}");
    assert!(hub.cli(&["chat", "send", &text]).status.success());
    let dialog = hub.until(Duration::from_secs(60), || dialogs(hub).first().cloned());
    let id = dialog["id"].as_str().unwrap();
    let option = dialog["options"]
        .as_array()
        .and_then(|o| {
            o.iter()
                .filter_map(Value::as_str)
                .find(|o| o.starts_with(answer))
        })
        .unwrap_or_else(|| panic!("no {answer} option: {dialog}"));
    let answered = hub.cli(&[
        "chat",
        "answer",
        id,
        &json!({ "value": option }).to_string(),
    ]);
    assert!(answered.status.success(), "{answered:?}");
    let result = hub.until(Duration::from_secs(60), || {
        let all = tool_results(model);
        all.get(before..)?
            .iter()
            .find(|(_, name, _)| name == tool)
            .map(|(.., content)| content.clone())
    });
    wait_lead(hub, |v| v["sent"] == 0 && v["waiting"] == 0);
    eprintln!("lead {tool} {args}: asked {dialog}, answered {option}, then {result}");
    (dialog, result)
}

/// Starts the stopped hub again with the lead's config plus `extra` and waits for a live lead.
fn restart_lead(hub: &mut TestHub, work: &Path, extra: &str) {
    hub.write_config(&lead_config("fake/primary", Some(work), extra));
    hub.start();
    wait_lead(hub, |v| {
        v["phase"] == "live" && v["bridge"]["connected"] == true
    });
}

/// The owner's lines from the first runs of 0.1.1, where every one asked for approval: the bridge
/// registers the lead's tool `essential`, so stock OMP 19.1.1 offers it only as a direct call that
/// runs without asking (its `policy: allow`), and the hub's shell veto refuses a `bash` line that
/// names it, before OMP's approval, with a pointer to the direct call. Approvals follow the owner's
/// own OMP settings (decision 19, DESIGN 12.2 A13): under OMP's default a command runs without a
/// dialog; with the owner's `tools.approvalMode: always-ask` a write asks and the dialog reaches
/// the hub. Rule 0 still refuses the CLI's `lead send` in the lead's shell. `eval` is offered by
/// default and, like any offered tool, runs without a dialog under OMP's default; with
/// `[lead] eval = "ask"` every cell asks even under OMP's default, so it never runs before the
/// owner's answer; with `[lead] eval = "deny"` it is unavailable and never asks.
#[test]
fn lead_follows_the_owners_omp_approval_settings_in_stock_omp() {
    if !enabled() {
        return;
    }
    let lead_box = Sandbox::new("leadtool");
    let work = lead_box.root.join("work");
    std::fs::write(work.join("notes.txt"), "READ-ME-OK\n").unwrap();
    let mut hub = lead_hub(&lead_box, "fake/primary", "");
    hub.start();
    wait_lead(&hub, |v| {
        v["phase"] == "live" && v["bridge"]["connected"] == true
    });
    let model = &lead_box.model;
    // The bash form, as the owner's lead wrote it: refused by the hub without a dialog.
    for line in [
        format!("{LEAD_TOOL} work.status 2>&1; echo ---; {LEAD_TOOL} jobs 2>&1"),
        format!("{LEAD_TOOL} work.open --help 2>&1 | head -30"),
        "cataly_lead --help 2>&1 | head -60".to_string(),
    ] {
        let shell = lead_calls(&hub, model, "bash", &json!({ "command": line }));
        assert!(
            shell.contains("cataly is a tool, not a shell command"),
            "{shell}"
        );
    }
    // The direct call is offered and runs without asking.
    assert!(
        model
            .bodies()
            .last()
            .is_some_and(|b| b.to_string().contains("\"name\":\"cataly\""))
    );
    let direct = lead_calls(&hub, model, LEAD_TOOL, &json!({ "op": "jobs" }));
    assert!(direct.contains("no stream jobs"), "{direct}");
    // OMP's default (no approval setting of the owner's): commands run without a dialog.
    for (command, shows) in [("cat notes.txt", "READ-ME-OK"), ("ls -la", "notes.txt")] {
        let read = lead_calls(&hub, model, "bash", &json!({ "command": command }));
        assert!(read.contains(shows), "{command}: {read}");
    }
    let wrote = lead_calls(
        &hub,
        model,
        "bash",
        &json!({ "command": "echo made > made.txt" }),
    );
    assert!(work.join("made.txt").exists(), "{wrote}");
    // A reset-spending line stays refused in the lead's shell, with what to tell the owner (it was a
    // `cataly` verb before 0.2.9; rule 0 now judges only spends). Setting `no` is harmless if run.
    let spend = json!({ "command": "omp config set claudeResets.autoRedeem5h no" });
    let refused = lead_calls(&hub, model, "bash", &spend);
    assert!(
        refused.contains("rule 0") && refused.contains("tell the owner"),
        "{refused}"
    );
    // `eval = "on"` (the default): the owner's OMP default asks nothing, so the cell runs.
    let cell = json!({ "language": "js", "code": "console.log('EVAL' + '-RAN')" });
    let ran = lead_calls(&hub, model, "eval", &cell);
    assert!(ran.contains("EVAL-RAN"), "{ran}");
    // `eval = "ask"`: every cell asks, Deny holds, Approve runs, the next cell asks again.
    assert!(hub.stop().success());
    restart_lead(&mut hub, &work, "eval = \"ask\"\n");
    let (dialog, denied) = lead_asks(&hub, model, "eval", &cell, "Deny");
    assert!(
        dialog.to_string().contains("eval") && dialog.to_string().contains("EVAL"),
        "the dialog names the tool and shows the code: {dialog}"
    );
    assert!(!denied.contains("EVAL-RAN"), "{denied}");
    let (_, ran) = lead_asks(&hub, model, "eval", &cell, "Approve");
    assert!(ran.contains("EVAL-RAN"), "{ran}");
    // A second cell asks again: an approval never covers the next run.
    let (_, again) = lead_asks(&hub, model, "eval", &cell, "Deny");
    assert!(!again.contains("EVAL-RAN"), "{again}");
    // The owner's own OMP setting applies: a write asks, the dialog reaches the hub, Deny holds.
    // With `[lead] eval = "deny"` eval is gone: a call is refused without a dialog.
    assert!(hub.stop().success());
    std::fs::write(
        lead_box.root.join("agent/config.yml"),
        "tools:\n  approvalMode: always-ask\n",
    )
    .unwrap();
    restart_lead(&mut hub, &work, "eval = \"deny\"\n");
    let echo = json!({ "command": "echo again > again.txt" });
    let (dialog, denied) = lead_asks(&hub, model, "bash", &echo, "Deny");
    assert!(
        dialog["title"]
            .as_str()
            .is_some_and(|t| t.contains("echo again > again.txt")),
        "{dialog}"
    );
    assert!(!work.join("again.txt").exists(), "{denied}");
    let eval = lead_calls(&hub, model, "eval", &cell);
    assert!(
        (eval.contains("blocked by user policy") || eval.contains("not found"))
            && !eval.contains("EVAL-RAN"),
        "{eval}"
    );
    assert!(hub.stop().success());
}
