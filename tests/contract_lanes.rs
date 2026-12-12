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

use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
#[cfg(unix)]
use support::BIN;
use support::contract::{enabled, installed_omp};
use support::model::{FakeModel, ModelHold, models_yml};
#[cfg(unix)]
use support::release::{
    V1, bump, command_link, hub_version, installed_hub, release, run, stop_hub, text,
    trust_test_key, variant,
};
use support::{TestHub, toml_path};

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
        Self::with_provider(lanes, extra, FakeModel::start(), &["primary"])
    }

    fn with_provider(lanes: &str, extra: &str, model: FakeModel, ids: &[&str]) -> Self {
        let hub = TestHub::new("");
        let agent = hub.root.join("agent");
        let work = hub.root.join("work");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(agent.join("models.yml"), models_yml(model.port, ids)).unwrap();
        let mut hub = hub;
        hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
        let quoted_work = toml_path(&work);
        let extra = extra.replace("\"{work}\"", &quoted_work);
        hub.write_config(&format!(
            "[omp]\npath = {}\n[sessions]\nextra_flags = [\"--no-skills\", \"--no-rules\", \
             \"--no-context-files\"]\n[lanes]\nmodel = \"fake/primary\"\ncwd = {quoted_work}\nobjection = \"2s\"\n\
             {lanes}[lanes.shell]\ndeny = [\"echo cataly-denied.*\"]\n{extra}",
            toml_path(&installed_omp())
        ));
        // The bridge linked into the sandbox's agent directory, as an install does.
        hub.link_bridge();
        Self { hub, model }
    }

    fn start(&mut self) {
        self.hub.start();
        self.hub.until(WAIT, || {
            let status = self.hub.json(&["status", "--json"]);
            let probe = &status["omp"];
            (probe.is_object() && probe["error"].is_null()).then_some(())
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

fn stage_superkit(cache: &Path, hub: &TestHub) {
    let pointer = std::fs::read(cache.join("active.json")).unwrap();
    let active: Value = serde_json::from_slice(&pointer).unwrap();
    let digest = active["digest"].as_str().unwrap();
    let source = cache.join(digest);
    let target = hub.state().join("superkit");
    #[cfg(unix)]
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(target.join(digest))
        .unwrap();
    #[cfg(windows)]
    {
        support::create_private_dir(&target);
        support::create_private_dir(&target.join(digest));
    }
    for file in ["package.zip", "LICENSE"] {
        std::fs::copy(source.join(file), target.join(digest).join(file)).unwrap();
    }
    #[cfg(unix)]
    assert!(
        std::process::Command::new("unzip")
            .args(["-q", "-d"])
            .arg(target.join(digest))
            .arg(source.join("package.zip"))
            .status()
            .unwrap()
            .success()
    );
    #[cfg(windows)]
    zip::ZipArchive::new(std::fs::File::open(source.join("package.zip")).unwrap())
        .unwrap()
        .extract(target.join(digest))
        .unwrap();
    std::fs::copy(cache.join("active.json"), target.join("active.json")).unwrap();
}

fn opt_into_staged_superkit(hub: &mut TestHub) {
    // Model a saved opt-in without fetching a new release during this stock-runtime test.
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config("");
    hub.start();
    assert!(hub.stop().success());
    rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .execute(
            "INSERT INTO meta (key,value) VALUES ('superkit.enabled','on')",
            [],
        )
        .unwrap();
    hub.write_config(&config.replace("[sessions]\n", "[sessions]\nsuperkit_auto_update = false\n"));
}

fn content(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn latest(body: &Value, role: &str) -> String {
    body["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rev().find(|m| m["role"] == role))
        .map_or_else(String::new, content)
}

fn role_prompt(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
        .map(content)
        .collect::<Vec<_>>()
        .join("\n")
}

fn lead_call(l: &Lanes, input: &Value) -> String {
    let prompt = format!("Delegate the authorized task.\nCALL cataly {input}");
    let start = l.model.bodies().len();
    assert!(l.hub.cli(&["chat", "send", &prompt]).status.success());
    l.hub.until(WAIT, || {
        l.model.bodies().iter().skip(start).find_map(|body| {
            let tail = body["messages"].as_array()?.last()?;
            (latest(body, "user").contains(&prompt) && tail["role"] == "tool")
                .then(|| content(tail))
        })
    })
}

fn work_body(l: &Lanes, marker: &str) -> Value {
    let guidance = include_str!("../assets/skills/superkit-work/SKILL.md").trim();
    let body = l.hub.until(Duration::from_secs(15), || {
        l.model.bodies().into_iter().find(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|m| {
                    if m["role"] != "user" {
                        return false;
                    }
                    let text = content(m);
                    text.contains(marker) && !text.contains("CALL cataly ")
                })
            })
        })
    });
    assert!(
        role_prompt(&body).contains(guidance),
        "the provider's system/developer message omitted the complete lane role skill: {marker}"
    );
    body
}

fn work_status(l: &Lanes, key: &str) -> Value {
    l.lane("status", &json!({"key": key})).unwrap()[0].clone()
}

fn transcript(l: &Lanes, key: &str) -> Vec<Value> {
    let lane = work_status(l, key);
    let file = lane["session_file"].as_str().unwrap();
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn goal_ids(entries: &[Value]) -> BTreeSet<&str> {
    entries
        .iter()
        .filter(|entry| entry["type"] == "mode_change")
        .filter_map(|entry| entry["data"]["goal"]["id"].as_str())
        .collect()
}

/// The real lead chooses methods through its tool, then real stock OMP and the official release
/// activate them in the lane against the fake provider. No network or user installation writes.
#[test]
fn lead_selects_managed_lane_workflows_in_stock_omp() {
    if !enabled() {
        return;
    }
    let Some(cache) = std::env::var_os("CATALY_CONTRACT_SUPERKIT_CACHE").map(PathBuf::from) else {
        eprintln!("Skipping installed Superkit contract: set CATALY_CONTRACT_SUPERKIT_CACHE.");
        return;
    };
    let gate = Arc::new(ModelHold::default());
    let mut l = Lanes::with_provider(
        "",
        "[lead]\nmodel = \"fake/primary\"\ncwd = \"{work}\"\n",
        FakeModel::start_with_hold(Some(Arc::clone(&gate))),
        &["primary", "held"],
    );
    let cfg = std::fs::read_to_string(l.hub.config_path()).unwrap();
    l.hub.write_config(&cfg.replace("\"--no-skills\", ", ""));
    std::fs::write(
        l.hub.root.join("agent/config.yml"),
        "skills:\n  enableSkillCommands: false\n",
    )
    .unwrap();
    stage_superkit(&cache, &l.hub);
    opt_into_staged_superkit(&mut l.hub);
    l.start();
    assert!(
        l.hub
            .cli(&["chat", "send", "LEAD-GUIDANCE-CONTRACT"])
            .status
            .success()
    );
    let lead = l.hub.until(WAIT, || {
        l.model
            .bodies()
            .into_iter()
            .find(|body| latest(body, "user").contains("LEAD-GUIDANCE-CONTRACT"))
    });
    assert!(
        role_prompt(&lead).contains(include_str!("../assets/skills/superkit-lead/SKILL.md").trim())
    );

    let chosen = lead_call(
        &l,
        &json!({
            "op": "work.open", "key": "scoped-plan", "title": "Scoped plan",
            "request": "Plan the witness only: PLAN-START-CONTRACT.", "workflow": "super-plan",
            "checks": [{"kind": "command", "argv": ["true"]}]
        }),
    );
    assert!(chosen.contains("started"), "{chosen}");
    let plan = work_body(&l, "PLAN-START-CONTRACT");
    assert!(
        plan.to_string().contains("<omp-super-plan-pointer>"),
        "{plan}"
    );

    l.open("keyword-lane");
    exercise_native_keywords(&l);
    check_busy_lane(&l, &gate);
    check_off_sessions(&l);
    assert!(l.hub.stop().success());
}

fn check_busy_lane(l: &Lanes, gate: &ModelHold) {
    let key = "keyword-lane";
    l.hub.until(WAIT, || {
        (work_status(l, key)["agent"] == "idle").then_some(())
    });
    l.lane("model", &json!({"key": key, "model": "fake/held"}))
        .unwrap();
    l.lane("send", &json!({"key": key, "text": "BUSY-STEER-CONTRACT"}))
        .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(10), gate.requested.notified()).await
        })
        .expect("the lane did not reach the held fake provider");
    assert_eq!(work_status(l, key)["agent"], "working");
    let steer = lead_call(
        l,
        &json!({ "op": "work.send", "key": key, "steer": true, "text": "SuPeRsTaCk" }),
    );
    assert!(steer.starts_with("Delivered"), "{steer}");
    let queued = json!({"op": "work.send", "key": key, "workflow": "jevify",
        "id": "switch-off-queued", "text": "DO-NOT-DELIVER-AFTER-SWITCH"});
    assert_eq!(lead_call(l, &queued), "waiting");
    let chat = l.hub.json(&["chat", "status", "--json"]);
    let lead_file = chat["session"]["session_file"].as_str().unwrap();
    let judge_notices = || {
        std::fs::read_to_string(lead_file)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["customType"] == "jevify-notice")
            .count()
    };
    let before_notice = judge_notices();
    let db = rusqlite::Connection::open(l.hub.state().join("cataly.db")).unwrap();
    db.execute(
        "INSERT INTO meta VALUES ('superkit.enabled', 'off') \
         ON CONFLICT(key) DO UPDATE SET value='off'",
        [],
    )
    .unwrap();
    gate.release.notify_one();
    l.hub.until(WAIT, || {
        l.model.bodies().into_iter().find(|body| {
            let latest = latest(body, "user");
            latest.contains("[workflow delivery failed]")
                && latest.contains("managed jevify did not run")
                && latest.contains("managed Superkit is not enabled for this session")
        })
    });
    assert_eq!(
        judge_notices(),
        before_notice,
        "a failure notice activated jevify on the lead"
    );
    // The literal steer was delivered and did not enable branch-local Superstack.
    let steer = work_body(l, "SuPeRsTaCk");
    assert!(!steer.to_string().contains("<omp-superstack-policy>"));
    let entries = transcript(l, key);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["customType"] == "omp-superstack:state")
    );
    assert!(
        !entries
            .iter()
            .filter(|entry| entry["message"]["role"] == "user")
            .any(|entry| content(&entry["message"]).contains("DO-NOT-DELIVER-AFTER-SWITCH"))
    );
    let repeat = lead_call(l, &queued);
    assert!(repeat.contains("earlier: Failed"), "{repeat}");
}

fn check_off_sessions(l: &Lanes) {
    assert!(work_status(l, "keyword-lane").get("workflows").is_none());
    let refused = lead_call(
        l,
        &json!({
            "op": "work.send", "key": "keyword-lane", "workflow": "jevify",
            "text": "OFF-REJECTION-CONTRACT"
        }),
    );
    assert!(refused.contains("Superkit is off"), "{refused}");
    l.open("off-lane");
    assert!(work_status(l, "off-lane").get("workflows").is_none());
    l.lane(
        "send",
        &json!({"key": "off-lane", "text": "OFF-ORDINARY-CONTRACT"}),
    )
    .unwrap();
    let off = l.hub.until(WAIT, || {
        l.model
            .bodies()
            .into_iter()
            .find(|body| latest(body, "user").contains("OFF-ORDINARY-CONTRACT"))
    });
    assert!(
        !role_prompt(&off).contains(include_str!("../assets/skills/superkit-work/SKILL.md").trim())
    );
    assert!(!off.to_string().contains("<omp-super-policy>"));
    assert!(!off.to_string().contains("<omp-superstack-policy>"));

    assert_eq!(l.hub.json(&["chat", "stop", "--json"])["phase"], "stopped");
    assert_eq!(l.hub.json(&["chat", "start", "--json"])["phase"], "live");
    assert!(
        l.hub
            .cli(&["chat", "send", "LEAD-OFF-GUIDANCE-CONTRACT"])
            .status
            .success()
    );
    let lead_off = l.hub.until(WAIT, || {
        l.model
            .bodies()
            .into_iter()
            .find(|body| latest(body, "user").contains("LEAD-OFF-GUIDANCE-CONTRACT"))
    });
    assert!(
        !role_prompt(&lead_off)
            .contains(include_str!("../assets/skills/superkit-lead/SKILL.md").trim())
    );
}

#[test]
fn stock_lead_does_not_load_a_staged_package_without_owner_opt_in() {
    if !enabled() {
        return;
    }
    let Some(cache) = std::env::var_os("CATALY_CONTRACT_SUPERKIT_CACHE").map(PathBuf::from) else {
        return;
    };
    let mut l = Lanes::with_config("[lead]\nmodel = \"fake/primary\"\ncwd = \"{work}\"\n");
    stage_superkit(&cache, &l.hub);
    l.start();
    let marker = "OWNER-NEVER-ENABLED-SUPERKIT";
    assert!(l.hub.cli(&["chat", "send", marker]).status.success());
    let body = l.hub.until(WAIT, || {
        l.model
            .bodies()
            .into_iter()
            .find(|body| latest(body, "user").contains(marker))
    });
    assert!(
        !role_prompt(&body)
            .contains(include_str!("../assets/skills/superkit-lead/SKILL.md").trim())
    );
    assert!(l.hub.stop().success());
}

#[test]
fn stock_lane_omits_disabled_keywords_and_unloaded_skills() {
    if !enabled() {
        return;
    }
    let Some(cache) = std::env::var_os("CATALY_CONTRACT_SUPERKIT_CACHE").map(PathBuf::from) else {
        return;
    };
    let mut l = Lanes::new(); // Retain --no-skills.
    std::fs::write(
        l.hub.root.join("agent/config.yml"),
        "magicKeywords:\n  workflow: false\n",
    )
    .unwrap();
    stage_superkit(&cache, &l.hub);
    opt_into_staged_superkit(&mut l.hub);
    l.start();
    l.open("no-skills");
    let state = work_status(&l, "no-skills");
    assert_eq!(
        state["workflows"],
        json!(["orchestrate", "jevify"]),
        "{state}"
    );
    assert!(l.hub.stop().success());
}

fn send_work(l: &Lanes, input: &Value) {
    let result = lead_call(l, input);
    assert!(
        matches!(result.as_str(), "waiting" | "sent" | "delivered"),
        "{result}"
    );
}

fn exercise_native_keywords(l: &Lanes) {
    let key = "keyword-lane";
    let status = work_status(l, key);
    let entries = transcript(l, key);
    let initial_goal = goal_ids(&entries);
    assert_eq!(initial_goal.len(), 1);
    for (workflow, marker, notice) in [
        (
            "orchestrate",
            "ORCHESTRATE-CONTRACT",
            Some(("orchestrate-notice", "orchestration request")),
        ),
        (
            "workflowz",
            "WORKFLOWZ-CONTRACT",
            Some(("workflow-notice", "deterministic multi-subagent workflow")),
        ),
        (
            "jevify",
            "JEVIFY-CONTRACT",
            Some(("jevify-notice", "bulk classification through")),
        ),
        ("superstack", "SUPERSTACK-CONTRACT", None),
    ] {
        assert!(
            status["workflows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == workflow),
            "{status}"
        );
        let args = json!({
            "op": "work.send", "key": key, "workflow": workflow, "id": marker,
            "text": format!("Only inspect the witness, no actions: {marker}")
        });
        send_work(l, &args);
        let body = work_body(l, marker);
        if let Some((notice, provider_text)) = notice {
            assert!(body.to_string().contains(provider_text), "{body}");
            l.hub.until(WAIT, || {
                transcript(l, key)
                    .iter()
                    .any(|e| e["customType"] == notice)
                    .then_some(())
            });
        } else {
            assert!(
                body.to_string().contains("<omp-superstack-policy>"),
                "{body}"
            );
            assert!(
                !transcript(l, key)
                    .iter()
                    .any(|e| e["customType"] == "omp-superstack:state")
            );
        }
        let replay = lead_call(l, &args);
        assert!(replay.contains("earlier"), "{replay}");
        assert_eq!(
            transcript(l, key)
                .iter()
                .filter(|e| {
                    e["message"]["role"] == "user" && content(&e["message"]).contains(marker)
                })
                .count(),
            1
        );
    }
    send_work(
        l,
        &json!({
            "op": "work.send", "key": key, "text":
                "Explain superstack and mention orchestrate, workflowz, jevify, and /super-plan. ORDINARY-CONTRACT"
        }),
    );
    let body = work_body(l, "ORDINARY-CONTRACT");
    assert!(
        !body.to_string().contains("<omp-superstack-policy>"),
        "{body}"
    );
    let entries = transcript(l, key);
    assert_eq!(goal_ids(&entries), initial_goal);
    for notice in ["orchestrate-notice", "workflow-notice", "jevify-notice"] {
        assert_eq!(
            entries.iter().filter(|e| e["customType"] == notice).count(),
            1,
            "{notice}"
        );
    }
}

/// The first user entry, not the model's first answer, proves receipt of a fresh kickoff.
#[test]
fn stock_lane_records_kickoff_before_the_first_model_reply() {
    if !enabled() {
        return;
    }
    let gate = Arc::new(ModelHold::default());
    let mut l = Lanes::with_provider(
        "",
        "",
        FakeModel::start_with_hold(Some(Arc::clone(&gate))),
        &["primary", "held"],
    );
    l.start();
    let key = "first-reply";
    let request = json!({
        "key": key, "title": "First reply", "model": "fake/held",
        "request": "Record the first request.",
        "checks": [{"kind": "command", "argv": ["true"]}],
    });
    let (opened, entries) = std::thread::scope(|scope| {
        let open = scope.spawn(|| l.lane("open", &request));
        let reached = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async { tokio::time::timeout(WAIT, gate.requested.notified()).await });
        let lane = l.record(key);
        let entries = lane["session_file"].as_str().map(std::fs::read_to_string);
        gate.release.notify_one();
        reached.expect("the first request did not reach the held model");
        (open.join().unwrap().unwrap(), entries.unwrap())
    });
    let saved = entries.expect("no session file while the model was waiting to answer");
    assert!(saved.lines().any(|line| {
        let entry: Value = serde_json::from_str(line).unwrap();
        let message = &entry["message"];
        let text = content(message);
        message["role"] == "user"
            && text.contains("[cataly:")
            && text.contains("Record the first request.")
    }));
    assert!(opened.to_string().contains("started"), "{opened}");
    assert!(l.hub.stop().success());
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
#[cfg(unix)]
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
#[cfg(unix)] // uses the Unix versioned-install/runtime-link test fixture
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
