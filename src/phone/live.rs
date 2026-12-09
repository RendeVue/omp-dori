//! The owner-gated live call: one real call through the configured carrier and GPT-Live.
//!
//! Ignored by default and never run in CI. It runs only when the owner sets
//! `CATALY_PHONE_LIVE_CONFIG` to a config file whose `[phone]` section is set up (numbers, hours,
//! carrier) with its key files next to it, as `phone.setup` writes them. The call costs carrier
//! and `OpenAI` minutes; the result (with its transcript) is printed and its record kept next to
//! the config file under `phone-live/`.
//!
//! Run: `CATALY_PHONE_LIVE_CONFIG=/path/config.toml cargo test --lib phone::live -- --ignored --nocapture`

use std::path::PathBuf;

use tokio::sync::watch;

use super::{Ask, Keys, call, plan};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "owner-gated: places a real phone call"]
async fn one_real_call_through_the_configured_carrier() {
    let file =
        PathBuf::from(std::env::var("CATALY_PHONE_LIVE_CONFIG").expect("CATALY_PHONE_LIVE_CONFIG"));
    let text = std::fs::read_to_string(&file).unwrap();
    let config = crate::config::parse(&text)
        .map_err(|e| crate::config::describe(&e))
        .unwrap();
    let settings = &config.phone.settings;
    let keys = Keys::read(settings, &file).unwrap();
    let dir = file.parent().unwrap().join("phone-live");
    std::fs::create_dir_all(&dir).unwrap();
    let ask = Ask {
        question: "Live test of Cataly phone calls: which works better, 1 or 2?".into(),
        options: vec!["1 the first".into(), "2 the second".into()],
        callee: None,
        incoming: None,
    };
    let id = format!("live-{}", crate::sys::now_ms());
    let plan = plan(
        settings,
        keys,
        config.hub.language,
        &dir,
        &id,
        &ask,
        "requested",
    )
    .unwrap();
    let (_stop, cancel) = watch::channel(false);
    let outcome = call::run(plan, cancel).await;
    println!("{:#}", outcome.value);
    assert_ne!(outcome.status, "not-started", "{:#}", outcome.value);
}
