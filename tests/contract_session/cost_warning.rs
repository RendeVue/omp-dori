use serde_json::json;

use super::support::TestHub;
use super::support::discord::FakeDiscord;
use super::{CASE, Sandbox, enabled, installed_omp};

const OWNER: &str = "400000000000000001";
const HOME: &str = "600000000000000001";
const THREAD: &str = "600000000000000009";

#[test]
fn stock_omp_cost_warning_reaches_the_work_thread_without_stopping_work() {
    if !enabled() {
        return;
    }
    let sandbox = Sandbox::new("cost-warning");
    let agent = sandbox.root.join("agent");
    let models = agent.join("models.yml");
    let priced = std::fs::read_to_string(&models)
        .unwrap()
        .replace(
            "        maxTokens: 1024",
            "        maxTokens: 1024\n        cost: {input: 0, output: 1000, cacheRead: 0, cacheWrite: 0}",
        );
    std::fs::write(models, priced).unwrap();
    std::fs::write(agent.join("config.yml"), "session:\n  warnCost: 0.001\n").unwrap();

    let discord = FakeDiscord::start();
    discord.channel(HOME, 0, None);
    discord.thread(THREAD, HOME);
    let mut hub = TestHub::new("");
    hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
    let token = hub.private_file("token", "fake-token");
    hub.write_config(&format!(
        "[hub]\nlanguage = \"en\"\n[omp]\npath = \"{}\"\n[work]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{}",
        installed_omp().display(),
        sandbox.root.join("work").display(),
        discord.config(&token, OWNER, &[HOME])
    ));
    hub.start();
    hub.until(CASE, || {
        (hub.json(&["status", "--json"])["omp"].is_object()
            && hub.json(&["status", "discord", "--json"])["healthy"] == true)
            .then_some(())
    });
    let opened = hub
        .call(
            "lane",
            json!({"op": "open", "key": "priced", "title": "Priced",
                "thread": format!("discord:{THREAD}"), "request": "Return a short answer.",
                "checks": [{"kind": "owner", "text": "Read the answer."}]}),
        )
        .unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");
    let warnings = || {
        discord
            .bot_messages(THREAD)
            .into_iter()
            .filter(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("warning threshold"))
            })
            .collect::<Vec<_>>()
    };
    let first = hub.until(CASE, || {
        let observed = warnings();
        (!observed.is_empty()).then_some(observed)
    });
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(
        first[0]["content"].as_str().unwrap().contains("$0.001"),
        "{first:?}"
    );
    hub.call(
        "lane",
        json!({"op": "send", "key": "priced", "text": "RETURN after-threshold"}),
    )
    .unwrap();
    discord.wait(CASE, |fake| {
        fake.bot_messages(THREAD)
            .iter()
            .any(|message| message["content"] == "after-threshold")
            .then_some(())
    });
    assert_eq!(warnings().len(), 1, "OMP already deduplicates its warning");
}
