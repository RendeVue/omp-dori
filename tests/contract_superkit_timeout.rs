//! A hung managed-extension probe must not prevent a stock OMP session from binding.
//! Runs with `CATALY_CONTRACT_OMP=1` (`CATALY_CONTRACT_OMP_PATH` selects the executable).

#![allow(clippy::unwrap_used)]

mod support;

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::time::Duration;

use serde_json::json;
use support::TestHub;
use support::contract::{enabled, installed_omp};
use support::model::{FakeModel, models_yml};

/// A saved opt-in and complete cache entry without an executable receipt.
fn stage_opted_in_package(hub: &mut TestHub) {
    // Initialize the schema before recording the setting.
    hub.start();
    assert!(hub.stop().success());
    let state = hub.state();
    rusqlite::Connection::open(state.join("cataly.db"))
        .unwrap()
        .execute(
            "INSERT INTO meta (key, value) VALUES ('superkit.enabled', 'on')",
            [],
        )
        .unwrap();
    let root = state.join("superkit");
    let digest = "6".repeat(64);
    let dir = root.join(&digest);
    let package = dir.join("omp-superkit");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&package)
        .unwrap();
    fs::write(package.join("index.ts"), "").unwrap();
    fs::write(
        package.join("package.json"),
        r#"{"name":"omp-superkit","version":"0.5.5","omp":{"extensions":["./index.ts"]}}"#,
    )
    .unwrap();
    for name in ["package.zip", "LICENSE"] {
        fs::write(dir.join(name), "").unwrap();
    }
    let record = json!({"tag": "v0.5.5", "commit": "a".repeat(40), "digest": digest});
    for path in [dir.join("provenance.json"), root.join("active.json")] {
        fs::write(&path, record.to_string()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn starts_without_superkit(runtime: &str) {
    if !enabled() {
        return;
    }
    let model = FakeModel::start();
    let mut hub = TestHub::new("");
    stage_opted_in_package(&mut hub);
    let (agent, work) = (hub.root.join("agent"), hub.root.join("work"));
    for dir in [&agent, &work] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        agent.join("models.yml"),
        models_yml(model.port, &["primary"]),
    )
    .unwrap();
    fs::write(agent.join("config.yml"), "startup:\n  setupWizard: false\n").unwrap();
    hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
    let omp = hub.root.join("omp");
    // Only the offline compatibility check hangs. With exec, its recorded PID is the actual
    // probe process; the next session checks that PID was gone before it execs stock OMP.
    fs::write(
        &omp,
        format!(
            r#"#!/bin/sh
set -eu
for arg do
  case "$arg" in --extension=*/omp-superkit)
      printf '%s %s\n' "$$" "$(/bin/date +%s)" > '{root}/probe'
      trap '' TERM
      exec /bin/sleep 30
  esac
done
if [ -n "${{CATALY_LAUNCH:-}}" ]; then
  read -r probe started < '{root}/probe'
  if kill -0 "$probe" 2>/dev/null; then
    echo 'managed Superkit probe still alive at stock session spawn' >&2
    exit 1
  fi
  printf '%s\n' "$(( $(/bin/date +%s) - started ))" > '{root}/elapsed'
  printf '%s\n' "$@" > '{root}/argv'
fi
exec '{stock}' "$@"
"#,
            root = hub.root.display(),
            stock = installed_omp().to_string_lossy().replace('\'', "'\\''"),
        ),
    )
    .unwrap();
    fs::set_permissions(&omp, fs::Permissions::from_mode(0o700)).unwrap();
    let tern = hub.install_fake("tern");
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[sessions]\nruntime = \"{runtime}\"\ntern = \"{}\"\n\
         superkit_auto_update = false\n\
         extra_flags = [\"--no-skills\", \"--no-rules\", \"--no-context-files\"]\n\
         [lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        tern.display(),
        work.display(),
    ));
    hub.start();
    hub.until(Duration::from_secs(15), || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
    hub.call(
        "lane",
        json!({"op": "open", "key": "probe-timeout", "title": "Probe timeout", "request": "Do the work.",
            "checks": [{"kind": "command", "argv": ["true"]}]}),
    )
    .unwrap();
    hub.until(Duration::from_secs(15), || {
        let lanes = hub
            .call("lane", json!({"op": "status", "key": "probe-timeout"}))
            .unwrap();
        let lane = lanes.get(0)?;
        (lane["live"] == true && lane["session_id"].is_string()).then_some(())
    });
    let argv = fs::read_to_string(hub.root.join("argv")).unwrap();
    assert!(!argv.lines().any(|arg| arg == "-e"), "{argv}");
    let elapsed: u64 = fs::read_to_string(hub.root.join("elapsed"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        elapsed < 12,
        "{runtime} blocked for {elapsed}s on the probe"
    );
    let log = fs::read_to_string(hub.state().join("logs/hub.log")).unwrap();
    assert!(
        log.contains("managed Superkit verification timed out"),
        "{log}"
    );
    eprintln!("{runtime}: stock OMP launched after {elapsed}s, without -e");
}

#[test]
fn headless_starts_when_managed_superkit_verification_times_out() {
    starts_without_superkit("headless");
}

#[test]
fn tern_starts_when_managed_superkit_verification_times_out() {
    starts_without_superkit("tern");
}
