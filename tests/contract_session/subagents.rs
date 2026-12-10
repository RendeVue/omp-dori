use std::sync::Arc;

use serde_json::json;

use super::support::model::{FakeModel, ModelHold};
use super::{CASE, Sandbox, enabled, lead_hub, wait_lead};

#[test]
fn owner_reads_live_subagents_from_stock_omp() {
    if !enabled() {
        return;
    }
    let gate = Arc::new(ModelHold::default());
    let model = FakeModel::start_with_hold(Some(Arc::clone(&gate)));
    let sandbox = Sandbox::with_model("subagents", model, &["primary", "held"]);
    let agents = sandbox.root.join("agent/agents");
    std::fs::create_dir(&agents).unwrap();
    std::fs::write(
        agents.join("roster-test.md"),
        "---\nname: roster-test\ndescription: A test agent\nmodel: fake/held\n\
         blocking: true\ntools: []\n---\nReturn a short answer.\n",
    )
    .unwrap();
    std::fs::write(
        sandbox.root.join("agent/config.yml"),
        "task:\n  batch: true\nasync:\n  enabled: false\ntools:\n  approval:\n    task: allow\n",
    )
    .unwrap();
    let work = sandbox.root.join("work");
    let mut hub = lead_hub(
        &sandbox,
        "fake/primary",
        &format!(
            "[work]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
            work.display()
        ),
    );
    hub.start();
    wait_lead(&hub, |v| v["phase"] == "live");
    let opened = hub
        .call(
            "lane",
            json!({"op": "open", "key": "roster", "title": "Roster",
                "request": "Return a short answer.",
                "checks": [{"kind": "owner", "text": "Read the answer."}]}),
        )
        .unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");

    let query = ["work", "subagents", "roster", "--json"];
    assert_eq!(hub.json(&query), json!([]));
    let missing = hub.cli(&["work", "subagents", "not-live"]);
    assert!(!missing.status.success(), "{missing:?}");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no live session"),
        "{missing:?}"
    );
    let denied = hub
        .command(&query)
        .env("CATALY_LAUNCH", "unplaced")
        .output()
        .unwrap();
    assert!(!denied.status.success(), "{denied:?}");
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("owner"),
        "{denied:?}"
    );
    hub.until(CASE, || {
        (hub.json(&["status", "work", "roster", "--json"])[0]["agent"] == "idle").then_some(())
    });
    let args = json!({"context": "Check the roster", "tasks": [{
        "agent": "roster-test", "task": "Return a short answer.", "solutionSpace": "No tools."
    }]});
    hub.call(
        "lane",
        json!({"op": "send", "key": "roster", "text": format!("CALL task {args}")}),
    )
    .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async { tokio::time::timeout(CASE, gate.requested.notified()).await })
        .expect("stock OMP did not dispatch the child to the held loopback model");
    let roster = hub.json(&query);
    let shown = hub.cli(&["work", "subagents", "roster"]);
    gate.release.notify_one();
    let rows = roster.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{roster}");
    assert_eq!(rows[0]["agent"], "roster-test", "{roster}");
    assert_eq!(rows[0]["status"], "running", "{roster}");
    let id = rows[0]["id"].as_str().unwrap();
    let text = String::from_utf8(shown.stdout).unwrap();
    assert!(
        shown.status.success() && !id.is_empty() && text.contains(id),
        "{text}"
    );
    hub.until(CASE, || {
        (hub.json(&["status", "work", "roster", "--json"])[0]["agent"] == "idle").then_some(())
    });
    assert_eq!(hub.json(&query), json!([]), "roster after the turn settled");
}
