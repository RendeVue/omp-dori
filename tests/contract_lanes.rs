//! Contract suite, lane cases of slice 3a: stock OMP lanes started by the hub against a loopback fake
//! model provider, in an isolated agent directory and home. Runs only with `CATALY_CONTRACT_OMP=1`
//! (`CATALY_CONTRACT_OMP_PATH` selects the executable).
//!
//! Cases: one open-report-claim-close cycle, the report sent by the lane's own model through the
//! bridge's lane tool; and acceptance check 10, a hub restart with three lanes (two with active
//! goals resumed, one paused stays paused) and the restart notice. Both print the slice-3a measurements.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::contract::{enabled, installed_omp};
use support::model::{FakeModel, models_yml};
use support::release::{
    V1, bump, command_link, hub_version, installed_hub, release, run, stop_hub, text,
    trust_test_key, variant,
};
use support::{BIN, TestHub};

const WAIT: Duration = Duration::from_secs(90);

/// The isolated OMP profile (agent directory with the fake provider, work directory); removed with
/// the hub's own sandbox when the test ends.
struct Lanes {
    hub: TestHub,
    model: FakeModel,
}

impl Lanes {
    fn new() -> Self {
        Self::with("", "")
    }

    /// The sandbox with `extra` appended to the config (`{work}` names the work directory).
    fn with_config(extra: &str) -> Self {
        Self::with("", extra)
    }

    /// The sandbox with `lanes` added to its `[lanes]` table and `extra` appended to the config.
    fn with(lanes: &str, extra: &str) -> Self {
        let hub = TestHub::new("");
        let agent = hub.root.join("agent");
        let work = hub.root.join("work");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let model = FakeModel::start();
        std::fs::write(
            agent.join("models.yml"),
            models_yml(model.port, &["primary"]),
        )
        .unwrap();
        let mut hub = hub;
        hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
        let extra = extra.replace("{work}", &work.display().to_string());
        hub.write_config(&format!(
            "[omp]\npath = \"{}\"\n[sessions]\nextra_flags = [\"--no-skills\", \"--no-rules\", \
             \"--no-context-files\"]\n[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\nobjection = \"2s\"\n\
             {lanes}[lanes.shell]\ndeny = [\"echo cataly-denied.*\"]\n{extra}",
            installed_omp().display(),
            work.display()
        ));
        // The bridge linked into the sandbox's agent directory, as an install does.
        hub.link_bridge();
        Self { hub, model }
    }

    fn start(&mut self) {
        self.hub.start();
        self.hub.until(WAIT, || {
            self.hub.json(&["status", "--json"])["omp"]
                .is_object()
                .then_some(())
        });
    }

    fn lane(&self, op: &str, params: &Value) -> Result<Value, String> {
        let mut params = params.clone();
        params["op"] = op.into();
        self.hub.call("lane", params)
    }

    fn open(&self, key: &str) -> Value {
        let p = json!({
            "key": key,
            "title": format!("Work {key}"),
            "brief": "Do the work.",
            "checks": [{ "kind": "command", "argv": ["true"] }],
        });
        self.lane("open", &p).unwrap()
    }

    fn record(&self, key: &str) -> Value {
        let all = self.lane("status", &json!({ "all": true })).unwrap();
        all.as_array()
            .unwrap()
            .iter()
            .find(|l| l["key"] == key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// The goal status the lane's live session reads back.
    fn goal(&self, key: &str) -> Option<String> {
        let read = self.lane("read", &json!({ "key": key, "count": 1 })).ok()?;
        read["goal"]["status"].as_str().map(str::to_lowercase)
    }

    fn rss(&self) -> u64 {
        self.hub.json(&["status", "stats", "--json"])["rss_bytes"]
            .as_u64()
            .unwrap()
    }
}

/// One lane through its whole life in stock OMP: open, a report from the lane's model through the
/// lane tool, submission by that same lane and automatic close.
#[test]
fn open_report_submit_close_in_stock_omp() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::new();
    let tool = if std::env::var("CATALY_CONTRACT_LEGACY_BRIDGE").as_deref() == Ok("1") {
        "cataly_lane"
    } else {
        "cataly_work"
    };
    l.start();
    let opened = l.open("cycle-1");
    assert!(opened.to_string().contains("started"), "{opened}");
    let rec = l.hub.until(WAIT, || {
        let r = l.record("cycle-1");
        (r["live"] == true && r["state"] == "running").then_some(r)
    });
    let report = json!({ "op": "report", "text": "built the first part" });
    let sent = l.lane(
        "send",
        &json!({ "key": "cycle-1", "text": format!("Report now.\nCALL {tool} {report}") }),
    );
    assert!(sent.is_ok(), "{sent:?}");
    // Cataly's own tools carry an allow approval policy, so OMP runs the lane tool without asking.
    let reports = l.hub.until(WAIT, || {
        let r = l.lane("reports", &json!({ "key": "cycle-1" })).ok()?;
        r.as_array().is_some_and(|a| !a.is_empty()).then_some(r)
    });
    assert!(
        reports.to_string().contains("built the first part"),
        "{reports}"
    );
    let read = l.lane("read", &json!({ "key": "cycle-1" })).unwrap();
    assert!(
        read["dialogs"].as_array().is_none_or(Vec::is_empty),
        "{read}"
    );
    l.lane(
        "send",
        &json!({ "key": "cycle-1", "text": format!("Submit now.\nCALL {tool} {{\"op\":\"submit\",\"evidence\":\"report 1\"}}") }),
    )
    .unwrap();
    let closed = l.hub.until(WAIT, || {
        let r = l.record("cycle-1");
        (r["state"] == "closed").then_some(r)
    });
    assert_eq!(closed["outcome"], "completed", "{closed}");
    assert!(
        closed["receipt"].to_string().contains("pass command true"),
        "{closed}"
    );
    assert_eq!(closed["session_id"], rec["session_id"]);
    assert!(l.hub.stop().success());
}

#[test]
fn lane_opened_in_home_reopens_on_its_exact_file() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::new();
    l.start();
    let home = std::fs::canonicalize(l.hub.root.join("home")).unwrap();
    l.lane(
        "open",
        &json!({
            "key": "home-lane",
            "title": "Work in home",
            "brief": "Do the work.",
            "cwd": home,
            "checks": [{ "kind": "command", "argv": ["true"] }],
        }),
    )
    .unwrap();
    let before = l.hub.until(WAIT, || {
        let r = l.record("home-lane");
        (r["live"] == true && r["state"] == "running").then_some(r)
    });
    assert_eq!(before["cwd"], json!(home));

    // Stop retains the conversation; reopen verifies its header and exact working directory.
    l.lane("stop", &json!({"key": "home-lane", "reason": "later"}))
        .unwrap();
    l.lane("reopen", &json!({"key": "home-lane", "note": "continue"}))
        .unwrap();
    let after = l.hub.until(WAIT, || {
        let r = l.record("home-lane");
        (r["live"] == true && r["state"] == "running").then_some(r)
    });
    for field in ["session_id", "session_file", "cwd"] {
        assert_eq!(after[field], before[field], "{after}");
    }
    assert!(l.hub.stop().success());
}

/// Acceptance check 10 with stock OMP, and the lane start time and RSS per lane.
#[test]
fn hub_restart_brings_three_stock_lanes_back() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::new();
    l.start();
    let keys = ["r-1", "r-2", "r-3"];
    let base = l.rss();
    for key in keys {
        l.open(key);
    }
    let before: Vec<Value> = l.hub.until(WAIT, || {
        let r: Vec<Value> = keys.iter().map(|k| l.record(k)).collect();
        r.iter()
            .all(|x| x["live"] == true && x["state"] == "running")
            .then_some(r)
    });
    let with = l.rss();
    let stats = l.hub.json(&["status", "stats", "--json"]);
    eprintln!(
        "MEASURE lane_start={} hub_rss_base={base} hub_rss_three_lanes={with}",
        stats["lane_start_latency"]
    );
    for key in &keys[..2] {
        l.hub.until(WAIT, || {
            (l.goal(key).as_deref() == Some("active")).then_some(())
        });
    }
    l.lane(
        "stop",
        &json!({ "key": "r-3", "reason": "owner said wait" }),
    )
    .unwrap();
    assert_eq!(l.record("r-3")["live"], false);
    let resumed_events = |hub: &TestHub| -> Vec<Value> {
        hub.events()
            .into_iter()
            .filter(|e| e["kind"] == "hub.resumed")
            .collect()
    };
    let earlier = resumed_events(&l.hub).len();
    assert!(l.hub.stop().success());
    l.start();
    // Running lanes come back on their exact files; stopped work needs an explicit reopen.
    let after: Vec<Value> = l.hub.until(WAIT, || {
        let r: Vec<Value> = keys.iter().map(|k| l.record(k)).collect();
        r[..2].iter().all(|x| x["live"] == true).then_some(r)
    });
    for (b, a) in before.iter().zip(&after) {
        assert_eq!(a["session_id"], b["session_id"], "{a}");
        assert_eq!(a["session_file"], b["session_file"], "{a}");
    }
    for key in &keys[..2] {
        l.hub.until(WAIT, || {
            (l.goal(key).as_deref() == Some("active")).then_some(())
        });
    }
    assert_eq!(after[2]["live"], false, "{}", after[2]);
    assert_eq!(after[2]["state"], "closed", "{}", after[2]);
    let resumed = l
        .hub
        .until(WAIT, || resumed_events(&l.hub).get(earlier).cloned());
    // The sandbox hub speaks its default language: two running work sessions came back.
    assert_eq!(
        resumed["text"], "재시작: 작업 세션 2개 재개, 답할 메시지 0개",
        "{resumed}"
    );
    assert!(l.model.seen().iter().all(|m| m == "primary"));
    assert!(l.hub.stop().success());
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

/// A plain `cataly update` with live sessions in stock OMP: the new hub resumes the lead and the
/// running lane on their exact session files with its goal still active, keeps the owner-held lane
/// down with its identity (no reopen intent), carries each earlier turn into the next prompt, and
/// the CLI says which sessions came back.
#[test]
fn update_resumes_the_lead_and_lanes_with_their_history() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::with_config("[lead]\nmodel = \"fake/primary\"\ncwd = \"{work}\"\n");
    trust_test_key(&mut l.hub);
    let hub = &l.hub;
    let v2 = bump(V1, 1);
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    // The installed bridge replaces the sandbox's own link.
    std::fs::remove_file(hub.root.join("agent/extensions/cataly.ts")).unwrap();
    let out = run(
        hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));

    let mut old = installed_hub(hub);
    hub.until(WAIT, || {
        (hub_version(hub).as_deref() == Some(V1)).then_some(())
    });
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
    let lead = |h: &TestHub| h.json(&["chat", "status", "--json"]);
    let settled =
        |v: &Value| v["sent"] == 0 && v["waiting"] == 0 && v["session"]["status"] == "idle";
    hub.until(WAIT, || (lead(hub)["phase"] == "live").then_some(()));
    assert!(
        hub.cli(&["chat", "send", "remember PELICAN-1"])
            .status
            .success()
    );
    let lead_before = hub.until(WAIT, || {
        let v = lead(hub);
        (settled(&v) && body_with(&l.model, "PELICAN-1").is_some()).then_some(v)
    });
    for key in ["u-1", "u-2"] {
        l.open(key);
        hub.until(WAIT, || {
            (l.goal(key).as_deref() == Some("active")).then_some(())
        });
    }
    l.lane(
        "stop",
        &json!({ "key": "u-2", "reason": "owner said wait" }),
    )
    .unwrap();
    let lanes_before: Vec<Value> = ["u-1", "u-2"].iter().map(|k| l.record(k)).collect();

    let out = run(
        hub,
        &command_link(hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("cataly update: {said}");
    assert!(
        said.contains("Cataly를 이어서 열었습니다. 작업 세션 1개를 이어서 열었습니다: u-1."),
        "{said}"
    );
    let _ = old.wait();
    assert_eq!(hub_version(hub).as_deref(), Some(v2.as_str()));

    let lead_after = hub.until(WAIT, || {
        let v = lead(hub);
        (v["phase"] == "live").then_some(v)
    });
    for field in ["session_id", "session_file"] {
        assert_eq!(
            lead_after["session"][field], lead_before["session"][field],
            "{lead_after}"
        );
    }
    for before in &lanes_before {
        let key = before["key"].as_str().unwrap();
        let after = l.record(key);
        assert_eq!(after["session_id"], before["session_id"], "{after}");
        assert_eq!(after["session_file"], before["session_file"], "{after}");
        // Stopped work stays down, with its conversation retained.
        assert_eq!(after["live"], key == "u-1", "{after}");
    }
    assert_eq!(l.record("u-2")["state"], "closed");
    hub.until(WAIT, || {
        (l.goal("u-1").as_deref() == Some("active")).then_some(())
    });

    // The conversations came back: each next prompt carries the earlier turn.
    assert!(
        hub.cli(&["chat", "send", "and now PELICAN-2"])
            .status
            .success()
    );
    let next = hub.until(WAIT, || body_with(&l.model, "PELICAN-2"));
    assert!(next.contains("PELICAN-1"), "the lead's history: {next}");
    l.lane(
        "send",
        &json!({ "key": "u-1", "text": "next step HERON-2" }),
    )
    .unwrap();
    let next = hub.until(WAIT, || body_with(&l.model, "HERON-2"));
    assert!(next.contains("Work u-1"), "the lane's history: {next}");
    stop_hub(hub);
}

/// The text OMP returned to the model for each tool call it made, by tool name, over every request.
fn tool_results(model: &FakeModel) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for body in model.bodies() {
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        for (call, result) in messages.iter().zip(messages.iter().skip(1)) {
            let name = call["tool_calls"][0]["function"]["name"].as_str();
            if let (Some(name), "tool") = (name, result["role"].as_str().unwrap_or_default()) {
                out.push((name.to_string(), result["content"].to_string()));
            }
        }
    }
    out
}

/// Sends `text` to lane `key` and waits for a `name` tool result that `done` accepts. Every dialog
/// the lane shows is approved meanwhile, so a call can only be refused by the rule under test.
/// Returns the result and the titles of the dialogs approved.
fn approved_result(
    l: &Lanes,
    key: &str,
    text: &str,
    name: &str,
    done: impl Fn(&str) -> bool,
) -> (String, Vec<String>) {
    let sent = l.lane("send", &json!({ "key": key, "text": text }));
    assert!(sent.is_ok(), "{sent:?}");
    let mut asked = Vec::new();
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let all = tool_results(&l.model);
        if let Some((_, content)) = all.iter().find(|(tool, c)| tool == name && done(c)) {
            return (content.clone(), asked);
        }
        let read = l.lane("read", &json!({ "key": key, "count": 1 }));
        for dialog in read
            .iter()
            .flat_map(|r| r["dialogs"].as_array().cloned().unwrap_or_default())
        {
            let id = dialog["id"].as_str().unwrap_or_default();
            let answer = json!({ "key": key, "dialog": id, "answer": { "value": "Approve" } });
            if l.lane("answer", &answer).is_ok() {
                asked.push(dialog["title"].as_str().unwrap_or_default().to_owned());
            }
        }
        if std::time::Instant::now() > deadline {
            let last: Vec<Value> = l
                .model
                .bodies()
                .iter()
                .map(|b| {
                    b["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .cloned()
                        .unwrap_or_default()
                })
                .collect();
            panic!(
                "no {name} result within {WAIT:?}; tool results {all:?}; lane {read:?}; approved {asked:?}; models {:?}; last messages {last:#?}",
                l.model.seen()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The owner message that makes a lane's model spawn one subagent that calls `name` with `args`.
fn spawn_calling(name: &str, args: &Value) -> String {
    let task = json!({ "context": "Contract case.", "tasks": [{
        "name": format!("Try{name}"), "solutionSpace": "given",
        "task": format!("Run this.\nCALL {name} {args}"),
    }]});
    format!("Spawn a worker.\nCALL task {task}")
}

/// Under the default `[lanes] eval = "on"` eval's approval is the owner's OMP setting: with OMP's
/// default a lane's own eval cell and its subagent's both run, and neither opens an eval dialog.
/// The subagent's model requests carry the shipped subagent guidance, the lane's do not.
#[test]
fn a_lane_and_its_subagent_run_eval_under_the_owners_omp_settings_in_stock_omp() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::new();
    l.start();
    l.open("on-1");
    l.hub.until(WAIT, || {
        let r = l.record("on-1");
        (r["live"] == true && r["state"] == "running").then_some(())
    });
    let own = json!({ "language": "js", "code": "console.log('LANE' + '-EVAL-RAN')" });
    let text = format!("Run this.\nCALL eval {own}");
    let (ran, asked) = approved_result(&l, "on-1", &text, "eval", |t| t.contains("LANE-EVAL-RAN"));
    eprintln!("lane eval result: {ran}; approved {asked:?}");
    assert!(
        !asked.iter().any(|t| t.contains("Allow tool: eval")),
        "{asked:?}"
    );
    let sub = json!({ "language": "js", "code": "console.log('SUB' + '-EVAL-RAN')" });
    let (ran, asked) = approved_result(&l, "on-1", &spawn_calling("eval", &sub), "eval", |t| {
        t.contains("SUB-EVAL-RAN")
    });
    eprintln!("subagent eval result: {ran}; approved {asked:?}");
    assert!(
        !asked.iter().any(|t| t.contains("Allow tool: eval")),
        "{asked:?}"
    );
    // The subagent's own requests: they hold its task, not the lane's spawn message.
    let bodies = l.model.bodies();
    let (sub_bodies, lane_bodies): (Vec<&Value>, Vec<&Value>) = bodies
        .iter()
        .filter(|b| b["messages"].to_string().contains("SUB' + '-EVAL"))
        .partition(|b| !b["messages"].to_string().contains("Spawn a worker."));
    assert!(!sub_bodies.is_empty() && !lane_bodies.is_empty());
    let guide = include_str!("../assets/sub.md").trim();
    assert!(
        sub_bodies.iter().all(|b| carries(b, guide)),
        "{sub_bodies:#?}"
    );
    assert!(!lane_bodies.iter().any(|b| carries(b, guide)));
    assert!(l.hub.stop().success());
}

/// Whether a model request carries `text` whole in its messages (the system prompt included).
fn carries(body: &Value, text: &str) -> bool {
    let encoded = serde_json::to_string(text).unwrap();
    body["messages"]
        .to_string()
        .contains(&encoded[1..encoded.len() - 1])
}

/// Stock OMP subagents no longer inherit retired lane deny patterns. Under `[lanes] eval = "ask"`
/// a subagent's eval cell needs an approval a headless subagent cannot get, so OMP refuses it, even
/// while the owner approves every dialog the lane shows.
#[test]
fn a_lane_subagent_ignores_retired_shell_rules_and_cannot_run_eval_in_stock_omp() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::with("eval = \"ask\"\n", "");
    l.start();
    l.open("sub-1");
    l.hub.until(WAIT, || {
        let r = l.record("sub-1");
        (r["live"] == true && r["state"] == "running").then_some(())
    });
    let calls = [
        (
            "bash",
            json!({ "command": "echo cataly-denied-in-subagent" }),
        ),
        (
            "eval",
            json!({ "language": "js", "code": "console.log('EVAL' + '-RAN')" }),
        ),
    ];
    for (name, args) in &calls {
        let (result, _) = approved_result(&l, "sub-1", &spawn_calling(name, args), name, |_| true);
        eprintln!("subagent {name} result: {result}");
        assert!(!result.contains("EVAL-RAN"), "{result}");
        if *name == "bash" {
            assert!(result.contains("cataly-denied-in-subagent"), "{result}");
        } else {
            assert!(
                result.contains("approval"),
                "refused for want of one: {result}"
            );
        }
    }
    assert!(l.hub.stop().success());
}

/// The answers to a lane's pending dialogs, as the owner gives them with `cataly work answer`:
/// waits for one dialog, answers it with its first option starting with `answer`, returns it.
fn owner_answers(l: &Lanes, key: &str, answer: &str) -> Value {
    let dialog = l.hub.until(WAIT, || {
        let read = l.lane("read", &json!({ "key": key, "count": 1 })).ok()?;
        read["dialogs"].as_array()?.first().cloned()
    });
    let option = dialog["options"]
        .as_array()
        .and_then(|o| {
            o.iter()
                .filter_map(Value::as_str)
                .find(|o| o.starts_with(answer))
        })
        .unwrap_or_else(|| panic!("no {answer} option: {dialog}"));
    let id = dialog["id"].as_str().unwrap();
    let params = json!({ "key": key, "dialog": id, "answer": { "value": option } });
    l.lane("answer", &params).unwrap();
    dialog
}

/// A lane's own eval cell under `[lanes] eval = "ask"`: it waits for the owner's answer, a denial
/// holds, an approval runs that one cell, and the next cell asks again.
#[test]
fn a_lanes_eval_cell_waits_for_the_owner_in_stock_omp() {
    if !enabled() {
        return;
    }
    let mut l = Lanes::with("eval = \"ask\"\n", "");
    l.start();
    l.open("ev-1");
    l.hub.until(WAIT, || {
        let r = l.record("ev-1");
        (r["live"] == true && r["state"] == "running").then_some(())
    });
    let cell = json!({ "language": "js", "code": "console.log('EVAL' + '-RAN')" });
    let answers = [("Deny", false), ("Approve", true), ("Deny", false)];
    for (seen, (answer, runs)) in answers.into_iter().enumerate() {
        let text = format!("Run this.\nCALL eval {cell}");
        l.lane("send", &json!({ "key": "ev-1", "text": text }))
            .unwrap();
        let dialog = owner_answers(&l, "ev-1", answer);
        assert!(
            dialog["title"]
                .as_str()
                .is_some_and(|t| t.contains("Allow tool: eval") && t.contains("EVAL")),
            "{dialog}"
        );
        // Each request repeats the conversation: the first one holding this cell's result.
        let result = l.hub.until(WAIT, || {
            l.model.bodies().iter().find_map(|body| {
                let messages = body["messages"].as_array()?;
                let results: Vec<String> = messages
                    .iter()
                    .zip(messages.iter().skip(1))
                    .filter(|(call, result)| {
                        call["tool_calls"][0]["function"]["name"] == "eval"
                            && result["role"] == "tool"
                    })
                    .map(|(_, result)| result["content"].to_string())
                    .collect();
                results.get(seen).cloned()
            })
        });
        eprintln!("lane eval answered {answer}: {result}");
        assert_eq!(result.contains("EVAL-RAN"), runs, "{answer}: {result}");
    }
    assert!(l.hub.stop().success());
}
