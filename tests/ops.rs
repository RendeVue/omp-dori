//! The ops room through the real hub and a fake Discord: the panel is one Components V2 message
//! created with its banner and pinned; its buttons answer the owner only; events routed to the
//! room are never posted as plain lines.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;
#[path = "ops/work_progress.rs"]
mod work_progress;

use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::TestHub;
use support::discord::{APP, FakeDiscord, GUILD, Gw, Seen, dm_channel};
use support::panel_models::{
    ModelPanel, apply_manual, assert_private, callback, choice_result, component, original_path,
    submission_result, target_binding, target_selection, working_reply,
};

const OWNER: &str = "400000000000000001";
const OTHER: &str = "400000000000000002";
const CH: &str = "600000000000000001";
const OPS: &str = "600000000000000002";
const OTHER_GUILD: &str = "500000000000000098";
const LANE: &str = "model-lane";
const PRIMARY: &str = "fake/primary";
const RECOMMENDED: &str = "fake/second:high";
const LITERAL: &str = "ollama/qwen:14b";
const LEAD_IDLE: &str = r#"'idle_sleep' = "0s" # Keep the lead running."#;
const WAIT: Duration = Duration::from_secs(30);
/// The message flag of a Components V2 message.
const COMPONENTS_V2: u64 = 1 << 15;

fn hub(fake: &FakeDiscord, language: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    fake.channel(OPS, 0, None);
    let probe = support::probe(
        "ping",
        r#"["printf", "pong"]"#,
        "destinations = [\"cataly-ops\"]\n",
    );
    hub.write_config(&format!(
        "[hub]\nlanguage = \"{language}\"\n[omp]\npath = \"{}\"\n{}guild = \"{GUILD}\"\n\
         [destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{OPS}\"\n\n{probe}",
        omp.display(),
        fake.config(&token, OWNER, &[CH])
    ));
    hub
}

fn panel(fake: &FakeDiscord) -> Seen {
    fake.wait(WAIT, |f| {
        f.creates()
            .into_iter()
            .find(|c| c.path == format!("/channels/{OPS}/messages"))
    })
}

/// `n` workers in the hub's config, behind a fake `ssh` that reaches none of them.
fn with_workers(hub: &mut TestHub, n: usize) {
    hub.install_fake("ssh");
    let path = std::env::join_paths(
        std::iter::once(hub.root.join("bin"))
            .chain(std::env::split_paths(&support::path_without_omp())),
    )
    .unwrap();
    hub.env.push(("PATH".into(), path.into()));
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let mut workers = String::new();
    for i in 1..=n {
        use std::fmt::Write as _;
        let _ = write!(workers, "\n[workers.w{i}]\ndestination = \"dev@w{i}\"\n");
    }
    hub.write_config(&format!("{config}{workers}"));
}

/// The custom IDs of the panel's section buttons, top to bottom.
fn accessories(created: &Seen) -> Vec<&str> {
    created.body["components"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["type"] == 9)
        .map(|p| p["accessory"]["custom_id"].as_str().unwrap())
        .collect()
}

/// The panel's message once the hub has pinned it, which it does only after recording it.
fn pinned(fake: &FakeDiscord) -> String {
    let message = fake
        .bot_messages(OPS)
        .first()
        .and_then(|m| m["id"].as_str().map(str::to_string))
        .unwrap();
    fake.wait(WAIT, |f| {
        f.calls("PUT", &format!("/channels/{OPS}/messages/pins/{message}"))
            .into_iter()
            .next()
    });
    message
}

/// The interaction answers so far.
fn answers(fake: &FakeDiscord) -> Vec<Value> {
    fake.calls("POST", "/callback")
        .into_iter()
        .map(|s| s.body)
        .collect()
}

fn press(fake: &FakeDiscord, user: &str, message: &str, id: &str) -> Value {
    callback(fake, || fake.press(user, OPS, message, id)).body
}

#[test]
fn the_panel_is_one_pinned_message_with_owner_only_buttons() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "ko");
    hub.start();
    let created = panel(&fake);
    let names: Vec<&str> = created.files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["panel-banner.jpg"]);
    assert!(created.files.iter().all(|(_, size)| *size > 1000));
    assert_eq!(created.body["flags"], COMPONENTS_V2);
    assert!(created.body["embeds"].is_null() && created.body["content"].is_null());
    let container = &created.body["components"][0];
    assert_eq!(container["type"], 17);
    assert_eq!(
        container["components"][0]["items"][0]["media"]["url"],
        "attachment://panel-banner.jpg"
    );
    let header = container["components"][1]["content"].as_str().unwrap();
    assert!(
        header.starts_with("-# Cataly 상황판 · 🕒 갱신 <t:"),
        "the update time: {header}"
    );
    assert_eq!(
        created.body["attachments"][0]["filename"],
        "panel-banner.jpg"
    );
    assert_eq!(created.body["enforce_nonce"], true);
    let message = pinned(&fake);
    fake.wait_connections(1, WAIT);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    // Someone else's press gets the ephemeral refusal and changes nothing.
    let refused = press(&fake, OTHER, &message, "ops:mute");
    assert_eq!(refused["type"], 4);
    assert_eq!(refused["data"]["flags"], 64);
    assert_eq!(
        refused["data"]["content"],
        "이 버튼은 주인님만 누를 수 있어요."
    );
    // The owner's presses: the usage table, a refresh too soon, the mute.
    let usage = press(&fake, OWNER, &message, "ops:usage");
    assert_eq!(usage["data"]["flags"], 64 | COMPONENTS_V2);
    assert!(
        usage["data"]["components"][0]["components"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("## 📊 사용량 자세히")
    );
    let soon = press(&fake, OWNER, &message, "ops:refresh");
    assert!(
        soon["data"]["content"]
            .as_str()
            .unwrap()
            .starts_with("⏳ 방금 갱신했어요."),
        "{soon}"
    );
    let mute = press(&fake, OWNER, &message, "ops:mute");
    assert!(
        mute["data"]["content"]
            .as_str()
            .unwrap()
            .starts_with("🔕 1시간 동안 알림을 끌게요"),
        "{mute}"
    );
    // The probe's events went to the panel, not into the room as lines.
    hub.until(WAIT, || {
        hub.events()
            .iter()
            .any(|e| e["kind"] == "probe.fired")
            .then_some(())
    });
    let room: Vec<Seen> = fake
        .creates()
        .into_iter()
        .filter(|c| c.path == format!("/channels/{OPS}/messages"))
        .collect();
    assert!(room.iter().all(|c| c.body["content"].is_null()), "{room:?}");
    assert_eq!(room.len(), 1, "one panel, no alert for a probe");
    assert!(hub.stop().success());
}

#[test]
fn the_panel_speaks_english_when_asked() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "en");
    hub.start();
    let created = panel(&fake);
    let parts = created.body["components"][0]["components"]
        .as_array()
        .unwrap();
    assert!(
        parts[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("-# Cataly status · 🕒 updated ")
    );
    // The details button beside the usage, then the row of actions.
    let usage = parts.iter().find(|p| p["type"] == 9).unwrap();
    assert_eq!(usage["accessory"]["label"], "Details");
    assert_eq!(usage["accessory"]["custom_id"], "ops:usage");
    let row = parts.iter().find(|p| p["type"] == 1).unwrap();
    let labels: Vec<(&str, &str)> = row["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["label"].as_str().unwrap(),
                b["custom_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        labels,
        [
            ("Refresh", "ops:refresh"),
            ("Mute 1 hour", "ops:mute"),
            ("Watched channels", "ops:watch"),
            ("Models", "ops:model")
        ]
    );
    assert!(hub.stop().success());
}

/// A PNG the hub takes as it is: only the magic bytes are checked, so a few bytes suffice.
fn png(tag: &str) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

/// Adds the owner's images to the hub's config under `[ops]`.
fn with_images(hub: &TestHub, banner: &std::path::Path, thumbnail: &std::path::Path) {
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}[ops]\nbanner = \"{}\"\nthumbnail = \"{}\"\n",
        banner.display(),
        thumbnail.display()
    ));
}

/// The owner's banner is the panel's image: uploaded under its own format, with its bytes, so
/// Discord shows it. The thumbnail is the alerts' image, uploaded with an alert, not the panel.
#[test]
fn the_owner_s_banner_reaches_the_panel_post() {
    let fake = FakeDiscord::start();
    let hub = hub(&fake, "en");
    let skin = hub.root.join("skin");
    std::fs::create_dir(&skin).unwrap();
    let banner = skin.join("board.png");
    let thumbnail = skin.join("small.png");
    let banner_bytes = png("the owner's board");
    std::fs::write(&banner, &banner_bytes).unwrap();
    std::fs::write(&thumbnail, png("the owner's thumbnail")).unwrap();
    with_images(&hub, &banner, &thumbnail);
    let mut hub = hub;
    let check = hub.json(&["config", "check", "--json"]);
    assert_eq!(check["valid"], true);
    let warnings = check["warnings"].as_array().unwrap();
    assert!(
        !warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("[ops]")),
        "{warnings:?}"
    );
    hub.start();
    let created = panel(&fake);
    let names: Vec<&str> = created.files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["panel-banner.png"]);
    assert_eq!(
        created.file_bytes,
        vec![("panel-banner.png".to_string(), banner_bytes.clone())]
    );
    assert_eq!(
        created.body["attachments"][0]["filename"],
        "panel-banner.png"
    );
    assert_eq!(
        created.body["components"][0]["components"][0]["items"][0]["media"]["url"],
        "attachment://panel-banner.png"
    );
    assert!(hub.stop().success());
}

/// An image the hub cannot use is named by `config check` and the embedded artwork is shown
/// instead: the file is still valid configuration and the hub runs.
#[test]
fn a_bad_panel_image_warns_and_falls_back_to_the_embedded_artwork() {
    let fake = FakeDiscord::start();
    let hub = hub(&fake, "en");
    let banner = hub.root.join("banner.txt");
    std::fs::write(&banner, "not an image").unwrap();
    let missing = hub.root.join("gone.png");
    with_images(&hub, &banner, &missing);
    let mut hub = hub;
    let check = hub.json(&["config", "check", "--json"]);
    assert_eq!(check["valid"], true);
    let warnings: Vec<String> = check["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_string())
        .filter(|w| w.contains("[ops]"))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].contains("[ops] banner") && warnings[0].contains("not a PNG or JPEG image"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("[ops] thumbnail") && warnings[1].contains("gone.png"),
        "{warnings:?}"
    );
    hub.start();
    let created = panel(&fake);
    assert_eq!(
        created.file_bytes,
        vec![(
            "panel-banner.jpg".to_string(),
            include_bytes!("../assets/panel-banner.jpg").to_vec()
        )]
    );
    assert!(hub.stop().success());
}

/// An image replaced while the hub runs is uploaded to the panel already posted, not to a new one.
#[test]
fn a_replaced_banner_is_uploaded_to_the_existing_panel() {
    let fake = FakeDiscord::start();
    let hub = hub(&fake, "en");
    let skin = hub.root.join("skin");
    std::fs::create_dir(&skin).unwrap();
    let first = skin.join("first.png");
    let second = skin.join("second.png");
    std::fs::write(&first, png("the first board")).unwrap();
    let second_bytes = png("the second board");
    std::fs::write(&second, &second_bytes).unwrap();
    with_images(&hub, &first, &first);
    let mut hub = hub;
    hub.start();
    let created = panel(&fake);
    assert_eq!(
        created.file_bytes,
        vec![("panel-banner.png".to_string(), png("the first board"))]
    );
    let message = pinned(&fake);
    assert!(hub.stop().success());
    // The panel was edited a moment ago; its record waits for a minute before the next edit.
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace("first.png", "second.png"));
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let doc: String = db
        .query_row(
            "SELECT doc FROM coord WHERE kind = 'board' AND id = ?1",
            [format!("panel:{OPS}")],
            |row| row.get(0),
        )
        .unwrap();
    let mut post: Value = serde_json::from_str(&doc).unwrap();
    post["at_ms"] = json!(0);
    db.execute(
        "UPDATE coord SET doc = ?1 WHERE kind = 'board' AND id = ?2",
        [post.to_string(), format!("panel:{OPS}")],
    )
    .unwrap();
    drop(db);
    hub.start();
    let edit = fake.wait(WAIT, |f| {
        f.calls("PATCH", &format!("/channels/{OPS}/messages/{message}"))
            .into_iter()
            .find(|seen| {
                seen.file_bytes
                    .iter()
                    .any(|(name, bytes)| name == "panel-banner.png" && *bytes == second_bytes)
            })
    });
    assert_eq!(
        edit.body["components"][0]["components"][0]["items"][0]["media"]["url"],
        "attachment://panel-banner.png"
    );
    assert_eq!(edit.body["attachments"][0]["filename"], "panel-banner.png");
    assert!(hub.stop().success());
}

/// `cataly config reload` applies a new image: the panel the reloaded settings post carries it.
#[test]
fn a_reload_applies_a_new_banner() {
    const MOVED: &str = "600000000000000004";
    let fake = FakeDiscord::start();
    let hub = hub(&fake, "en");
    let skin = hub.root.join("skin");
    std::fs::create_dir(&skin).unwrap();
    let first = skin.join("first.png");
    let second = skin.join("second.png");
    std::fs::write(&first, png("the first board")).unwrap();
    let second_bytes = png("the second board");
    std::fs::write(&second, &second_bytes).unwrap();
    with_images(&hub, &first, &first);
    let mut hub = hub;
    fake.channel(MOVED, 0, None);
    hub.start();
    panel(&fake);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace("first.png", "second.png").replace(
        &format!("channel = \"{OPS}\""),
        &format!("channel = \"{MOVED}\""),
    ));
    assert!(hub.cli(&["config", "reload"]).status.success());
    let created = fake.wait(WAIT, |f| {
        f.creates()
            .into_iter()
            .find(|c| c.path == format!("/channels/{MOVED}/messages"))
    });
    assert_eq!(
        created.file_bytes,
        vec![("panel-banner.png".to_string(), second_bytes)]
    );
    assert!(hub.stop().success());
}

fn model_hub(fake: &FakeDiscord) -> TestHub {
    let mut hub = hub(fake, "en");
    for fixture in ["rpc", "turns"] {
        hub.fixture("omp", fixture, Some(""));
    }
    hub.fixture("omp", "literal", Some(LITERAL));
    let roles = json!({"key": "modelRoles", "value": {"default": RECOMMENDED, "smol": LITERAL}});
    hub.fixture("omp", "model-roles.json", Some(&roles.to_string()));
    let work = hub.root.join("work");
    std::fs::create_dir(&work).unwrap();
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let cwd = work.display();
    hub.write_config(&format!(
        "{config}\n[lead]\n\"model\" = \"{PRIMARY}\"\n'thinking' = \"low\"\ncwd = \"{cwd}\"\n{LEAD_IDLE}\n\
         [lanes]\nmodel = \"{PRIMARY}\"\ncwd = \"{cwd}\"\n"
    ));
    std::fs::set_permissions(
        hub.config_path().parent().unwrap(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    hub.start();
    hub.until(WAIT, || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    let params = json!({
        "op": "open",
        "key": LANE, "title": "Model controls", "brief": "Do the work.",
        "checks": [{"kind": "command", "argv": ["true"]}]
    });
    hub.call("lane", params).unwrap();
    hub
}

fn live_model_panel(hub: &TestHub, fake: &FakeDiscord) -> String {
    hub.until(WAIT, || {
        let lead = hub.json(&["chat", "status", "--json"]);
        let lanes = hub.json(&["status", "work", "--json"]);
        let discord = hub.json(&["status", "discord", "--json"]);
        (lead["phase"] == "live"
            && discord["healthy"] == true
            && lanes.as_array().unwrap().iter().any(|lane| {
                lane["key"] == LANE && lane["live"] == true && lane["session_id"].is_string()
            }))
        .then_some(())
    });
    panel_message(fake, OPS)
}

fn panel_message(fake: &FakeDiscord, channel: &str) -> String {
    fake.wait(WAIT, |f| {
        f.bot_messages(channel)
            .into_iter()
            .find(|message| message["flags"] == COMPONENTS_V2)
            .and_then(|message| message["id"].as_str().map(str::to_owned))
    })
}

fn stored_lane(hub: &TestHub) -> Value {
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let record: String = db
        .query_row("SELECT record FROM lanes WHERE key = ?1", [LANE], |row| {
            row.get(0)
        })
        .unwrap();
    serde_json::from_str(&record).unwrap()
}

fn applied(fake: &FakeDiscord, picker: &Value, answer: &Seen, model: &str) -> Value {
    let result = submission_result(fake, picker, answer);
    assert_applied(&result, model);
    result
}

fn assert_applied(result: &Value, model: &str) {
    let text = result["content"].as_str().unwrap();
    assert!(text.contains(&format!("now uses {model}.")), "{result}");
}

fn lead_session(hub: &TestHub) -> Value {
    hub.json(&["chat", "status", "--json"])["session"].clone()
}

fn assert_same_session(before: &Value, after: &Value) {
    for field in ["handle", "session_id"] {
        assert!(before[field].is_string(), "missing {field} in {before}");
        assert_eq!(after[field], before[field], "{field} changed");
    }
}

fn select_suggested_model(picker: &Value, selector: &str) -> Value {
    let option = picker["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["value"] == selector)
        .unwrap_or_else(|| panic!("configured OMP role {selector} missing: {picker}"));
    json!({"component_type": 3, "custom_id": picker["custom_id"], "values": [option["value"]]})
}

fn assert_bare_lead_settings(before: &str, saved: &str, model: &str) {
    let mut expected: toml::Value = toml::from_str(before).unwrap();
    let lead = expected.get_mut("lead").unwrap().as_table_mut().unwrap();
    assert_eq!(lead.remove("thinking").unwrap().as_str(), Some("low"));
    lead.insert("model".into(), toml::Value::String(model.into()));
    assert!(
        saved.contains(&format!(r#""model" = "{model}""#)),
        "{saved}"
    );
    assert!(saved.contains(LEAD_IDLE), "{saved}");
    assert_eq!(toml::from_str::<toml::Value>(saved).unwrap(), expected);
}

#[test]
fn models_picker_changes_only_the_lead_and_persists_the_selection() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let targets = models.targets(&panel);
    let lead = target_binding(&targets, "Cataly");
    assert_ne!(
        lead,
        target_binding(&targets, &format!("Work session {LANE}"))
    );
    let original_lead = lead_session(&hub);
    let original_lane = stored_lane(&hub);

    let choices = models.choices(&targets, lead);
    let picker = component(&choices, &format!("ops:model:pick:{lead}"));
    assert_eq!(picker["type"], 3);
    assert_eq!(picker["max_values"], 1);
    let data = select_suggested_model(picker, LITERAL);
    let message = choices["id"].as_str().unwrap();
    let before = std::fs::read_to_string(hub.config_path()).unwrap();
    let pick =
        |id: &str, token: &str, (user, application, room, guild): (&str, &str, &str, &str)| {
            callback(&fake, || {
                fake.gw(Gw::Dispatch(
                    "INTERACTION_CREATE",
                    json!({
                        "id": id, "token": token, "application_id": application, "channel_id": room,
                        "guild_id": guild, "type": 3, "data": data, "message": {"id": message},
                        "member": {"user": {"id": user}}
                    }),
                ));
            })
        };
    let owner_refusal = "Only Master";
    let room_refusal = "currently configured ops channel";
    for (n, (guard, expected, actor)) in [
        ("owner", owner_refusal, (OTHER, APP, OPS, GUILD)),
        (
            "application",
            owner_refusal,
            (OWNER, "500000000000000099", OPS, GUILD),
        ),
        ("room", room_refusal, (OWNER, APP, CH, GUILD)),
    ]
    .into_iter()
    .enumerate()
    {
        let refused = pick(
            &format!("73000000000000000{n}"),
            &format!("denied-{n}"),
            actor,
        );
        assert_eq!(refused.body["type"], 4, "{guard}: {refused:?}");
        assert_private(&refused.body["data"]);
        let text = refused.body["data"]["content"].as_str().unwrap();
        assert!(text.contains(expected), "{guard}: {refused:?}");
    }

    let id = "730000000000000004";
    let token = "apply-lead";
    let ack = fake.hold("POST", &format!("/interactions/{id}/{token}/callback"));
    let answer = pick(id, token, (OWNER, APP, OPS, GUILD));
    working_reply(&answer);
    let working = fake.original(token).unwrap();
    assert_ne!(working["id"], choices["id"]);
    assert_eq!(fake.interaction_message(message).as_ref(), Some(&choices));
    assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), before);
    assert_eq!(lead_session(&hub)["model"], PRIMARY);
    drop(ack);
    let first = applied(&fake, &choices, &answer, LITERAL);
    assert_eq!(first["id"], working["id"]);
    let changed = lead_session(&hub);
    assert_same_session(&original_lead, &changed);
    assert_eq!(changed["model"], LITERAL);

    let saved = std::fs::read_to_string(hub.config_path()).unwrap();
    assert_bare_lead_settings(&before, &saved, LITERAL);

    // The same picker can submit a second model without replacing the first reply.
    let explicit = select_suggested_model(picker, RECOMMENDED);
    let answer = callback(&fake, || fake.interact(OWNER, OPS, message, 3, &explicit));
    let second = applied(&fake, &choices, &answer, RECOMMENDED);
    assert_ne!(second["id"], first["id"]);
    assert_eq!(fake.original(token), Some(first));
    let changed = lead_session(&hub);
    assert_same_session(&original_lead, &changed);
    assert_eq!(changed["model"], "fake/second");
    let saved = std::fs::read_to_string(hub.config_path()).unwrap();
    let saved: toml::Value = toml::from_str(&saved).unwrap();
    assert_eq!(saved["lead"]["model"].as_str(), Some("fake/second"));
    assert_eq!(saved["lead"]["thinking"].as_str(), Some("high"));
    let lane = stored_lane(&hub);
    assert_same_session(&original_lane, &lane);
    assert_eq!(lane["model"], PRIMARY);
    assert!(hub.stop().success());
}

#[test]
fn models_modal_pins_the_lane_and_refuses_a_pre_restart_submission() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let label = format!("Work session {LANE}");
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let original_lane = stored_lane(&hub);
    let original_lead = lead_session(&hub);
    assert_eq!(original_lane["model"], PRIMARY);
    let result = apply_manual(&fake, OPS, OWNER, &panel, &label, LITERAL);
    assert_applied(&result, LITERAL);
    let pinned = stored_lane(&hub);
    assert_eq!(pinned["model"], LITERAL);
    assert!(
        pinned["thinking"].is_null(),
        "a literal colon remains part of the model ID"
    );
    assert_same_session(&original_lane, &pinned);
    let lead = lead_session(&hub);
    assert_same_session(&original_lead, &lead);
    assert_eq!(lead["model"], PRIMARY);

    // Leave a fresh modal open while the hub restarts and restores the lane on its existing file.
    let menu = models.targets(&panel);
    let old_binding = target_binding(&menu, &label);
    let chosen = models.choices(&menu, old_binding);
    assert!(
        chosen["content"].as_str().unwrap().contains(LITERAL),
        "{chosen}"
    );
    let stale = models.manual_model(&chosen, old_binding, RECOMMENDED);
    let stale_message = chosen["id"].as_str().unwrap();
    assert!(hub.stop().success());
    hub.start();
    let panel = live_model_panel(&hub, &fake);
    let menu = models.targets(&panel);
    let replacement = target_binding(&menu, &label);
    assert_ne!(replacement, old_binding);
    let resumed = hub.until(WAIT, || {
        let record = stored_lane(&hub);
        (record["handle"].is_string() && record["handle"] != pinned["handle"]).then_some(record)
    });
    assert_eq!(resumed["session_file"], pinned["session_file"]);
    assert_eq!(resumed["session_id"], pinned["session_id"]);

    let refused = callback(&fake, || {
        fake.interact(OWNER, OPS, stale_message, 5, &stale);
    });
    assert_eq!(refused.body["type"], 4, "{refused:?}");
    assert_private(&refused.body["data"]);
    let refusal = refused.body["data"]["content"].as_str().unwrap();
    assert!(refusal.contains("restarted"), "{refused:?}");
    let readback = models.choices(&menu, replacement);
    assert!(
        readback["content"].as_str().unwrap().contains(LITERAL),
        "{readback}"
    );
    assert_eq!(stored_lane(&hub)["model"], LITERAL);
    assert_eq!(lead_session(&hub)["model"], PRIMARY);
    assert!(hub.stop().success());
}

fn model_interaction(
    fake: &FakeDiscord,
    (id, token): (&str, &str),
    kind: u64,
    picker: &Value,
    data: &Value,
) -> Seen {
    callback(fake, || {
        fake.gw(Gw::Dispatch(
            "INTERACTION_CREATE",
            json!({
                "id": id, "token": token, "application_id": APP, "channel_id": OPS,
                "guild_id": GUILD, "type": kind, "data": data, "message": {"id": picker["id"]},
                "member": {"user": {"id": OWNER}}
            }),
        ));
    })
}

#[test]
fn models_apply_marks_a_lost_acknowledgement_without_mutating() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let menu = models.targets(&panel);
    let binding = target_binding(&menu, "Cataly");
    let picker = models.choices(&menu, binding);
    let data = models.manual_model(&picker, binding, LITERAL);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let id = "730000000000000007";
    let token = "ack-lost";
    let hold = fake.hold("POST", &format!("/interactions/{id}/{token}/callback"));
    let answer = model_interaction(&fake, (id, token), 5, &picker, &data);
    // Keep the acknowledgement response on the wire until the hub reconciles the private reply.
    let result = submission_result(&fake, &picker, &answer);
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("was not attempted"),
        "{result}"
    );
    assert_eq!(lead_session(&hub)["model"], PRIMARY);
    assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), config);
    drop(hold);
    assert!(hub.stop().success());
}

#[test]
fn models_apply_refuses_an_owner_revoked_during_acknowledgement() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let menu = models.targets(&panel);
    let binding = target_binding(&menu, "Cataly");
    let picker = models.choices(&menu, binding);
    let data = models.manual_model(&picker, binding, LITERAL);
    let before = lead_session(&hub);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let changed_owner = config.replace(
        &format!("owner = \"{OWNER}\""),
        &format!("owner = \"{OTHER}\""),
    );
    assert_ne!(changed_owner, config);

    let id = "730000000000000005";
    let token = "revoked-owner";
    let ack = fake.hold("POST", &format!("/interactions/{id}/{token}/callback"));
    let answer = model_interaction(&fake, (id, token), 5, &picker, &data);
    working_reply(&answer);
    // Discord has created the reply. The hub receives that acknowledgement after the reload.
    let working = fake.original(token).unwrap();
    hub.write_config(&changed_owner);
    let reload = hub.cli(&["config", "reload"]);
    assert!(reload.status.success(), "{reload:?}");
    drop(ack);

    let result = submission_result(&fake, &picker, &answer);
    assert_eq!(result["id"], working["id"]);
    let text = result["content"].as_str().unwrap();
    assert!(text.contains("Only Master"), "{result}");
    let after = lead_session(&hub);
    assert_same_session(&before, &after);
    assert_eq!(after["model"], PRIMARY);
    let saved = std::fs::read_to_string(hub.config_path()).unwrap();
    assert_eq!(saved, changed_owner);
    assert!(hub.stop().success());
}

#[test]
fn models_accept_numeric_ops_channels_outside_the_configured_guild() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "en");
    let dm = dm_channel(OWNER);
    fake.channel(&dm, 1, None);
    fake.named(OPS, "ops", 0, OTHER_GUILD);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace(
        &format!("channel = \"{OPS}\""),
        &format!("channel = \"{dm}\""),
    ));
    hub.start();
    let dm_panel = panel_message(&fake, &dm);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let models_button = json!({"component_type": 2, "custom_id": "ops:model"});
    let in_dm = || {
        callback(&fake, || {
            fake.interact_dm(OWNER, &dm, &dm_panel, 3, &models_button);
        })
    };
    assert_private_text(&in_dm().body, "No sessions are running.");

    hub.write_config(&config);
    let reload = hub.cli(&["config", "reload"]);
    assert!(reload.status.success(), "{reload:?}");
    let guild_panel = panel_message(&fake, OPS);
    let opened = callback(&fake, || {
        fake.interact_in(OTHER_GUILD, OWNER, OPS, &guild_panel, 3, &models_button);
    });
    assert_private_text(&opened.body, "No sessions are running.");
    assert_private_text(
        &in_dm().body,
        "Open Models in the currently configured ops channel.",
    );
    assert!(hub.stop().success());
}

#[test]
fn models_distinguish_named_ops_channel_lookup_failure_from_a_wrong_guild() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "en");
    fake.named(OPS, "ops-room", 0, GUILD);
    fake.named(CH, "ops-room", 0, OTHER_GUILD);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let (config, _) = config.split_once("[jobs.ping]").unwrap();
    hub.write_config(&config.replace(&format!("channel = \"{OPS}\""), "channel = \"ops-room\""));
    hub.start();
    let panel = panel_message(&fake, OPS);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });

    let lookup = format!("/guilds/{GUILD}/channels");
    fake.fail_reads(&lookup, 403);
    let wrong_guild = callback(&fake, || {
        let data = json!({"component_type": 2, "custom_id": "ops:model"});
        fake.interact_in(OTHER_GUILD, OWNER, CH, &panel, 3, &data);
    });
    assert_private_text(
        &wrong_guild.body,
        "Open Models in the currently configured ops channel.",
    );
    let retry_message =
        "Could not verify the configured ops channel. Try Models again in a moment.";
    let failed = press(&fake, OWNER, &panel, "ops:model");
    assert_private_text(&failed, retry_message);

    fake.allow_reads(&lookup);
    let held = fake.hold("GET", &lookup);
    let sent = Instant::now();
    let delayed = callback(&fake, || fake.press(OWNER, OPS, &panel, "ops:model"));
    assert!(delayed.received_at.duration_since(sent) < Duration::from_secs(3));
    assert_private_text(&delayed.body, retry_message);
    drop(held);
    assert_private_text(
        &press(&fake, OWNER, &panel, "ops:model"),
        "No sessions are running.",
    );
    assert!(hub.stop().success());
}

fn assert_private_text(body: &Value, text: &str) {
    assert_eq!(body["type"], 4, "{body}");
    assert_private(&body["data"]);
    assert_eq!(body["data"]["content"], text, "{body}");
}

#[test]
fn models_overlapping_target_choices_keep_their_own_private_messages() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let menu = models.targets(&panel);
    let lead = target_binding(&menu, "Cataly");
    let lane = target_binding(&menu, &format!("Work session {LANE}"));

    let token = "choose-lead-slow";
    let path = original_path(token);
    fake.limit_original_edit(token, Duration::ZERO);
    // The first Lead edit has no effect. Let it retry only after the lane's choices are ready.
    let held = fake.hold("PATCH", &path);
    let lead_ack = model_interaction(
        &fake,
        ("730000000000000008", token),
        3,
        &menu,
        &target_selection(lead),
    );
    fake.wait(WAIT, |f| f.calls("PATCH", &path).into_iter().next());
    let lane_choices = models.choices(&menu, lane);
    drop(held);
    let lead_choices = choice_result(&fake, &menu, lead, &lead_ack);
    assert_ne!(lead_choices["id"], lane_choices["id"]);
    assert_eq!(
        fake.interaction_message(lane_choices["id"].as_str().unwrap()),
        Some(lane_choices)
    );
    assert!(hub.stop().success());
}

#[test]
fn models_apply_retries_the_same_private_result_after_discords_delay() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let models = ModelPanel::new(&fake, OPS, OWNER);
    let menu = models.targets(&panel);
    let binding = target_binding(&menu, "Cataly");
    let picker = models.choices(&menu, binding);
    let data = models.manual_model(&picker, binding, LITERAL);

    let token = "final-reply-rate-limited";
    let retry_after = Duration::from_secs(6);
    fake.limit_original_edit(token, retry_after);
    let answer = model_interaction(&fake, ("730000000000000009", token), 5, &picker, &data);
    let reply = fake.original(token).unwrap();
    let path = original_path(token);
    let edits = fake.wait(Duration::from_secs(10), |f| {
        let edits = f.calls("PATCH", &path);
        (edits.len() >= 2).then_some(edits)
    });
    let [first, retry] = edits.as_slice() else {
        panic!("expected two edits: {edits:?}")
    };
    assert!(retry.received_at.duration_since(first.received_at) >= retry_after);
    assert_eq!(retry.body, first.body);
    let result = applied(&fake, &picker, &answer, LITERAL);
    assert_eq!(result["id"], reply["id"]);
    assert_eq!(lead_session(&hub)["model"], LITERAL);
    assert!(hub.stop().success());
}

/// A reload that moves the room posts the panel there right away, not at the panel's next 30 s
/// tick. No job runs, so no event wakes the panel instead.
#[test]
fn a_reload_that_moves_the_room_posts_the_panel_at_once() {
    const MOVED: &str = "600000000000000003";
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "ko");
    fake.channel(MOVED, 0, None);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let (config, _probe) = config.split_once("[jobs.ping]").unwrap();
    hub.write_config(config);
    hub.start();
    panel(&fake);
    hub.write_config(&config.replace(
        &format!("channel = \"{OPS}\""),
        &format!("channel = \"{MOVED}\""),
    ));
    assert!(hub.cli(&["config", "reload"]).status.success());
    fake.wait(Duration::from_secs(10), |f| {
        f.creates()
            .into_iter()
            .find(|c| c.path == format!("/channels/{MOVED}/messages"))
    });
    assert!(hub.stop().success());
}

#[test]
fn a_panel_created_before_a_crash_is_found_and_edited_without_a_duplicate() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "en");
    let acknowledgement = fake.hold_create(OPS);
    hub.start();
    panel(&fake);
    let message = panel_message(&fake, OPS);
    hub.crash();
    drop(acknowledgement);
    let history = format!("/channels/{OPS}/messages");
    fake.fail_reads(&history, 503);
    hub.start();
    fake.wait(WAIT, |f| f.calls("GET", &history).pop());
    assert_eq!(
        fake.bot_messages(OPS).len(),
        1,
        "failed history is not absence"
    );
    fake.allow_reads(&history);
    fake.press(OWNER, OPS, &message, "ops:refresh");
    fake.wait(WAIT, |f| {
        f.calls("PATCH", &format!("{history}/{message}")).pop()
    });
    assert_eq!(pinned(&fake), message);
    assert_eq!(
        fake.creates().iter().filter(|c| c.path == history).count(),
        1,
        "recovery edits the original panel"
    );
    assert!(hub.stop().success());
}

#[test]
fn stopping_from_the_work_list_keeps_the_conversation_and_rejects_old_buttons() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let before = stored_lane(&hub);
    let stop = format!("ops:stop:{}:{LANE}", before["run_id"].as_str().unwrap());
    let list = callback(&fake, || fake.press(OWNER, OPS, &panel, "ops:work:0"));
    assert_eq!(list.body["type"], 5);
    let token = list.path.rsplit('/').nth(1).unwrap();
    let page = fake.wait(WAIT, |f| {
        f.original(token).filter(|v| v.to_string().contains(&stop))
    });
    assert_private(&page);
    let button = &page["components"][0]["components"][0]["accessory"];
    assert_eq!(button["custom_id"], stop);
    assert_eq!(button["label"], "Stop");
    let message = page["id"].as_str().unwrap();
    let refused = press(&fake, OTHER, message, &stop);
    assert!(
        refused["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Only Master")
    );
    assert_ne!(stored_lane(&hub)["state"], "closed");
    fake.script_callbacks(&[403]);
    callback(&fake, || fake.press(OWNER, OPS, message, &stop));
    assert_ne!(
        stored_lane(&hub)["state"],
        "closed",
        "failed acknowledgement cannot stop"
    );
    let accepted = callback(&fake, || fake.press(OWNER, OPS, message, &stop));
    assert_eq!(accepted.body["type"], 5);
    hub.until(WAIT, || {
        (stored_lane(&hub)["state"] == "closed").then_some(())
    });
    let stopped = stored_lane(&hub);
    assert_eq!(stopped["session_file"], before["session_file"]);
    assert!(std::path::Path::new(before["session_file"].as_str().unwrap()).exists());
    let repeated = callback(&fake, || fake.press(OWNER, OPS, message, &stop));
    let token = repeated.path.rsplit('/').nth(1).unwrap();
    let result = fake.wait(WAIT, |f| {
        f.original(token)
            .filter(|v| v["content"] == "This work session has already ended.")
    });
    assert_private(&result);
    hub.call("lane", json!({"op": "reopen", "key": LANE}))
        .unwrap();
    let reopened = stored_lane(&hub);
    assert_eq!(reopened["session_file"], before["session_file"]);
    assert_ne!(reopened["run_id"], before["run_id"]);
    let stale = callback(&fake, || fake.press(OWNER, OPS, message, &stop));
    let token = stale.path.rsplit('/').nth(1).unwrap();
    let result = fake.wait(WAIT, |f| {
        f.original(token).filter(|v| {
            v["content"]
                .as_str()
                .is_some_and(|s| s.contains("earlier run"))
        })
    });
    assert_private(&result);
    assert_ne!(stored_lane(&hub)["state"], "closed");
    assert!(hub.stop().success());
}

#[test]
fn a_stop_press_rechecks_the_owner_after_its_acknowledgement() {
    let fake = FakeDiscord::start();
    let mut hub = model_hub(&fake);
    let panel = live_model_panel(&hub, &fake);
    let before = stored_lane(&hub);
    let stop = format!("ops:stop:{}:{LANE}", before["run_id"].as_str().unwrap());
    let id = "730000000000000081";
    let token = "stop-revoked-owner";
    let acknowledgement = fake.hold("POST", &format!("/interactions/{id}/{token}/callback"));
    let answer = model_interaction(
        &fake,
        (id, token),
        3,
        &json!({"id": panel}),
        &json!({"component_type": 2, "custom_id": stop}),
    );
    assert_eq!(answer.body["type"], 5);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let changed = config.replace(
        &format!("owner = \"{OWNER}\""),
        &format!("owner = \"{OTHER}\""),
    );
    assert_ne!(changed, config);
    hub.write_config(&changed);
    assert!(hub.cli(&["config", "reload"]).status.success());
    drop(acknowledgement);
    let result = fake.wait(WAIT, |f| {
        f.original(token).filter(|v| {
            v["content"]
                .as_str()
                .is_some_and(|s| s.contains("Only Master"))
        })
    });
    assert_private(&result);
    assert_eq!(stored_lane(&hub)["run_id"], before["run_id"]);
    assert_ne!(stored_lane(&hub)["state"], "closed");
    assert!(hub.stop().success());
}

/// The first panel already shows the lead, the lanes and every worker when the hub wires them only
/// once the panel task waits for them, as on a loaded host.
#[test]
fn the_first_panel_shows_the_people_the_hub_wires_late() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "en");
    with_workers(&mut hub, 2);
    hub.env.push(("CATALY_FAULT".into(), "people_late".into()));
    hub.start();
    let created = panel(&fake);
    assert_eq!(
        accessories(&created),
        ["ops:worker:w1", "ops:worker:w2", "ops:usage"]
    );
    let texts: Vec<&str> = created.body["components"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["content"].as_str())
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.starts_with("### 👥 Cataly and work sessions\nCataly: ")),
        "{texts:?}"
    );
    assert!(hub.stop().success());
}

/// Each shown worker has its own details button, the rest one select. Only the owner's press or
/// choice is answered, from what the hub knows; the owner's also starts the worker's check.
#[test]
fn worker_details_answer_the_owner_only() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "ko");
    with_workers(&mut hub, 6);
    hub.start();
    let created = panel(&fake);
    assert_eq!(
        accessories(&created),
        [
            "ops:worker:w1",
            "ops:worker:w2",
            "ops:worker:w3",
            "ops:worker:w4",
            "ops:workers",
            "ops:usage"
        ]
    );
    let message = fake
        .bot_messages(OPS)
        .first()
        .and_then(|m| m["id"].as_str().map(str::to_string))
        .unwrap();
    fake.wait_connections(1, WAIT);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let pick = |user: &str, values: &[&str]| {
        let before = answers(&fake).len();
        let data = json!({"component_type": 3, "custom_id": "ops:worker-pick", "values": values});
        fake.interact(user, OPS, &message, 3, &data);
        fake.wait(WAIT, |f| answers(f).get(before).cloned())
    };
    let heading = |answer: &Value| {
        answer["data"]["components"][0]["components"][0]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // Someone else's press and choice get the refusal.
    for refused in [
        press(&fake, OTHER, &message, "ops:worker:w1"),
        press(&fake, OTHER, &message, "ops:workers"),
        pick(OTHER, &["w6"]),
    ] {
        assert_eq!(refused["data"]["flags"], 64);
        assert_eq!(
            refused["data"]["content"],
            "이 버튼은 주인님만 누를 수 있어요."
        );
    }
    let details = press(&fake, OWNER, &message, "ops:worker:w1");
    assert_eq!(details["data"]["flags"], 64 | COMPONENTS_V2);
    assert_eq!(heading(&details), "## 🛰️ w1");
    let facts = details["data"]["components"][0]["components"][2]["content"]
        .as_str()
        .unwrap();
    assert!(
        facts.starts_with("상태: ") && facts.contains("\nCataly: 모름\n"),
        "{facts}"
    );
    let picker = press(&fake, OWNER, &message, "ops:workers");
    let values: Vec<&str> = picker["data"]["components"][0]["components"][0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(values, ["w1", "w2", "w3", "w4", "w5", "w6"]);
    assert_eq!(heading(&pick(OWNER, &["w6"])), "## 🛰️ w6");
    // The owner's press checked w1: the fake `ssh` was asked to reach it.
    hub.until(WAIT, || {
        std::fs::read_to_string(hub.root.join("bin/ssh-data/log"))
            .unwrap_or_default()
            .contains("dev@w1:22")
            .then_some(())
    });
    assert!(hub.stop().success());
}

/// While the lead runs on a fallback, the panel's lead line names the configured model, then the
/// fallback and why.
#[test]
fn the_panel_names_the_lead_fallback_and_why() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, "ko");
    for f in ["rpc", "turns"] {
        hub.fixture("omp", f, Some(""));
    }
    hub.fixture(
        "omp",
        "fallback",
        Some("Refusal (cyber): Cyber safeguards flagged this message."),
    );
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        work.display()
    ));
    hub.start();
    hub.until(WAIT, || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live" && v["session"]["status"] == "idle").then_some(())
    });
    assert!(
        hub.cli(&["chat", "send", "FALLBACK please"])
            .status
            .success()
    );
    // The panel is checked every 30 s and edited at most once a minute.
    let want = "Cataly: 대기 · primary (대체 중: backup, Refusal (cyber))\\n";
    fake.wait(Duration::from_secs(120), |f| {
        f.seen().into_iter().find(|s| {
            s.path.starts_with(&format!("/channels/{OPS}/messages"))
                && s.body.to_string().contains(want)
        })
    });
    assert!(hub.stop().success());
}
