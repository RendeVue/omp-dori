use serde_json::{Value, json};

use super::support::discord::FakeDiscord;
use super::support::panel_models::{assert_private, callback};
use super::{LANE, OPS, OWNER, WAIT, live_model_panel, model_hub, stored_lane};

const MOVED: &str = "600000000000000003";

fn work_row<'a>(panel: &'a Value, stop: &str) -> Option<&'a str> {
    panel["components"][0]["components"]
        .as_array()?
        .iter()
        .find(|row| row["accessory"]["custom_id"] == stop)?
        .get("components")?
        .get(0)?
        .get("content")?
        .as_str()
}

fn work_list(fake: &FakeDiscord, channel: &str, panel: &str, stop: &str) -> Value {
    let reply = callback(fake, || fake.press(OWNER, channel, panel, "ops:work:0"));
    assert_eq!(reply.body["type"], 5);
    let token = reply.path.rsplit('/').nth(1).unwrap();
    let page = fake.wait(WAIT, |f| {
        f.original(token).filter(|v| work_row(v, stop).is_some())
    });
    assert_private(&page);
    page
}

#[test]
fn ops_work_rows_show_only_progress_omp_reported() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    fake.channel(MOVED, 0, None);
    let before = stored_lane(&hub);
    let stop = format!("ops:stop:{}:{LANE}", before["run_id"].as_str().unwrap());
    let page = work_list(&fake, OPS, &panel, &stop);
    let title = work_row(&page, &stop).unwrap().to_string();
    assert!(title.contains("Model controls"), "{title}");
    assert!(!title.contains('\n'), "{title}");

    hub.fixture(
        "omp",
        "progress",
        Some(
            r#""todoPhases":[{"name":"Plan","tasks":[{"content":"Draft plan","status":"completed"},{"content":"Private task title","status":"in_progress"},{"content":"Verify","status":"pending"}]}],"contextUsage":{"tokens":84500,"contextWindow":200000}"#,
        ),
    );
    let send = |text: &str| {
        hub.call("lane", json!({"op": "send", "key": LANE, "text": text}))
            .unwrap();
    };
    let wait_for = |percent: Option<u64>| {
        hub.until(WAIT, || {
            let status = hub.json(&["status", "work", LANE, "--json"]);
            (status[0]["agent"] == "idle"
                && status[0]["progress"]["context_percent"].as_u64() == percent)
                .then_some(())
        });
    };
    send("Update progress");
    wait_for(Some(42));

    // Opening the panel in a new sandbox room gives a fresh render without bypassing its cooldown.
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace(
        &format!("channel = \"{OPS}\""),
        &format!("channel = \"{MOVED}\""),
    ));
    assert!(hub.cli(&["config", "reload"]).status.success());
    let posted = fake.wait(WAIT, |f| {
        f.bot_messages(MOVED)
            .into_iter()
            .find(|v| work_row(v, &stop).is_some())
    });
    let now = work_row(&posted, &stop).unwrap();
    assert_eq!(now, format!("{title}\nTODO 1/3 · Context 42%"));
    let id = posted["id"].as_str().unwrap();
    let page = work_list(&fake, MOVED, id, &stop);
    assert_eq!(work_row(&page, &stop), Some(now));

    hub.fixture(
        "omp",
        "progress",
        Some(r#""todoPhases":[],"contextUsage":{"tokens":0,"contextWindow":200000}"#),
    );
    send("Replace progress");
    wait_for(Some(0));
    let page = work_list(&fake, MOVED, id, &stop);
    assert_eq!(
        work_row(&page, &stop).unwrap(),
        format!("{title}\nContext 0%")
    );

    hub.fixture("omp", "progress", None);
    send("Clear progress");
    wait_for(None);
    let page = work_list(&fake, MOVED, id, &stop);
    assert_eq!(work_row(&page, &stop), Some(title.as_str()));
    assert!(hub.stop().success());
}
