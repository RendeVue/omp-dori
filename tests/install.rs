//! Milestone 7 acceptance checks 1-4 and 7 (DESIGN 11; IR req. 13-40): install through
//! `install.sh` from a local folder, reinstall, update, rollback, status repair, every refusal with
//! nothing changed, the restart option (switch, switch back, hold while busy), and the daily release
//! notice against a fake GitHub. Everything runs in a temporary home and program folder; releases
//! are signed with a test key handed to the debug binary through `CATALY_RELEASE_KEY`. Higher
//! versions are real builds of a copy of this crate with the manifest version raised.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::io::{BufRead as _, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::discord::FakeDiscord;
use support::github::FakeGithub;
use support::release::{
    SEED, V1, bump, command_link, copy_tree, hub_version, installed_hub, release, root, run,
    sha256, sign_folder, stop_hub, target, text, trust_test_key, variant, with_env,
};
use support::{ADMISSION, BIN, TestHub};

/// A sandbox home with the test release key.
fn sandbox(config: &str) -> TestHub {
    let mut hub = TestHub::new(config);
    trust_test_key(&mut hub);
    hub
}

/// Every entry under the program folder and both links, with type, mode, size and link target;
/// the lock and staging folders are bookkeeping and left out.
fn snapshot(hub: &TestHub) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.filter_map(Result::ok) {
            let path = e.path();
            let rel = path.strip_prefix(base).unwrap().display().to_string();
            if rel == "lock" || rel.starts_with("staging") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let link = std::fs::read_link(&path).map_or_default(|l| l.display().to_string());
            let content = if meta.is_file() {
                sha256(&std::fs::read(&path).unwrap())
            } else {
                String::new()
            };
            out.push(format!(
                "{rel} {:o} {} {link} {content}",
                meta.mode(),
                meta.len()
            ));
            if meta.is_dir() {
                walk(&path, base, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(&root(hub), &root(hub), &mut out);
    for link in [
        command_link(hub),
        hub.root.join("home/.omp/agent/extensions/cataly.ts"),
    ] {
        out.push(format!(
            "{} {:?}",
            link.display(),
            std::fs::read_link(&link).ok()
        ));
    }
    out.sort();
    out
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn status_install(hub: &TestHub) -> (Output, Value) {
    let out = run(hub, BIN.as_ref(), &["status", "--install", "--json"]);
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out, v)
}

fn install_sh(hub: &TestHub, folder: &Path) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    with_env(hub, Path::new("sh"))
        .arg(script)
        .arg(folder)
        .output()
        .unwrap()
}

/// DESIGN 11.2 layout and modes after a first install; returns the program folder and extension link.
fn assert_layout(hub: &TestHub) -> (PathBuf, PathBuf) {
    let program = root(hub);
    let vdir = program.join("versions").join(V1);
    assert_eq!(mode(&program), 0o700);
    assert_eq!(mode(&vdir), 0o555);
    assert_eq!(mode(&vdir.join("cataly")), 0o555);
    assert_eq!(mode(&vdir.join("cataly.ts")), 0o444);
    let current = std::fs::read_link(program.join("current")).unwrap();
    assert_eq!(current, Path::new("versions").join(V1));
    assert_runtime(hub, V1);
    let command = std::fs::read_link(command_link(hub)).unwrap();
    assert_eq!(command, program.join("current/cataly"));
    let ext = hub.root.join("home/.omp/agent/extensions/cataly.ts");
    let target = std::fs::read_link(&ext).unwrap();
    assert_eq!(target, program.join("current/cataly.ts"));
    (program, ext)
}

/// The hub's runtime is a read-only file, not a link, with `version`'s exact bytes.
fn assert_runtime(hub: &TestHub, version: &str) {
    let runtime = root(hub).join("runtime/cataly");
    assert!(std::fs::symlink_metadata(&runtime).unwrap().is_file());
    assert_eq!(mode(&runtime), 0o555);
    assert_eq!(
        std::fs::read(&runtime).unwrap(),
        std::fs::read(root(hub).join("versions").join(version).join("cataly")).unwrap()
    );
}

/// Check 1 and the refusals of check 3: install through install.sh, layout and modes, both links,
/// a reinstall that changes nothing, and each refused candidate leaving everything as it was.
#[test]
fn install_reinstall_and_refusals() {
    let hub = sandbox("");
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let started = Instant::now();
    let out = install_sh(&hub, &r1);
    let took = started.elapsed();
    assert!(out.status.success(), "{}", text(&out));
    eprintln!(
        "measure: install through install.sh {} ms",
        took.as_millis()
    );
    let (program, ext) = assert_layout(&hub);
    assert_eq!(mode(ext.parent().unwrap()), 0o700);
    let version = run(&hub, &command_link(&hub), &["version", "--json"]);
    let v: Value = serde_json::from_slice(&version.stdout).unwrap();
    assert_eq!(v["version"], V1);
    assert_eq!(v["target"], target());
    // Install leaves the config as the sandbox wrote it: empty but for `TestHub`'s admission floors.
    assert!(
        !hub.root.join("config/cataly/config.toml").exists()
            || std::fs::read_to_string(hub.config_path()).unwrap() == ADMISSION
    );
    assert!(
        !hub.root.join("state/cataly").exists(),
        "install creates no state"
    );
    let (out, s) = status_install(&hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s["current"]["version"], V1);
    assert_eq!(s.get("previous"), Some(&Value::Null));
    assert_eq!(
        s["current"]["binary_sha256"],
        sha256(&std::fs::read(r1.join(format!("cataly-{V1}-{}", target()))).unwrap())
    );

    let before = snapshot(&hub);
    let out = install_sh(&hub, &r1);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("아무것도 바뀌지 않았습니다."),
        "{}",
        text(&out)
    );
    assert_eq!(snapshot(&hub), before, "a reinstall changes nothing");

    let refused = |folder: &Path, why: &str| {
        let out = run(
            &hub,
            BIN.as_ref(),
            &["install", "--from", folder.to_str().unwrap()],
        );
        assert_eq!(out.status.code(), Some(6), "{why}: {}", text(&out));
        assert_eq!(snapshot(&hub), before, "{why}: nothing changed");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let bin_name = format!("cataly-{V1}-{}", target());
    let ext_name = format!("cataly-{V1}.ts");
    let copy = |tag: &str| {
        let dir = hub.root.join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        support_copy(&r1, &dir);
        dir
    };
    let d = copy("tampered-bin");
    append(&d.join(&bin_name), b"x");
    assert!(refused(&d, "tampered binary").contains("does not match"));
    let d = copy("tampered-ext");
    append(&d.join(&ext_name), b"// x\n");
    assert!(refused(&d, "tampered extension").contains("does not match"));
    let d = copy("missing-line");
    std::fs::remove_file(d.join(&ext_name)).unwrap();
    sign_folder(&d, SEED);
    std::fs::copy(r1.join(&ext_name), d.join(&ext_name)).unwrap();
    assert!(refused(&d, "missing checksum line").contains("no line"));
    let d = copy("bad-signature");
    sign_folder(&d, [3; 32]);
    assert!(refused(&d, "bad signature").contains("does not match"));
    let d = copy("wrong-target");
    let foreign: &[u8] = if target().starts_with("linux-") {
        &[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1, 0, 0, 0, 0]
    } else {
        &[
            0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0x3e, 0,
        ]
    };
    std::fs::write(d.join(&bin_name), foreign).unwrap();
    sign_folder(&d, SEED);
    assert!(refused(&d, "wrong-target binary").contains("not an executable"));

    // Uninstall removes the program folder and both links only.
    let out = run(&hub, BIN.as_ref(), &["uninstall"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!program.exists() && !command_link(&hub).exists() && !ext.exists());
    assert!(
        hub.root.join("home/.omp/agent/extensions").is_dir(),
        "OMP's folder stays"
    );
}

/// `cataly update --help` and `rollback --help` follow `[hub] language` when a config is
/// readable, and are English without one.
#[test]
fn update_and_rollback_help_follow_the_owner_language() {
    let hub = sandbox("[hub]\nlanguage = \"ko\"\n");
    let help = |args: &[&str]| {
        let out = run(&hub, BIN.as_ref(), args);
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        help(&["update", "--help"]).contains("\n  최신 안정 릴리스"),
        "{}",
        help(&["update", "--help"])
    );
    assert!(help(&["rollback", "--help"]).contains("\n  이전 버전으로 되돌리고"));
    hub.write_config("[hub]\nlanguage = \"en\"\n");
    assert!(help(&["update", "--help"]).contains("\n  install the latest stable release"));
    std::fs::remove_file(hub.config_path()).unwrap();
    assert!(help(&["rollback", "--help"]).contains("\n  switch back to the previous version"));
}

/// Check 3, the link collision: a foreign file at the command link path of a fresh home is refused
/// and nothing is created.
#[test]
fn foreign_link_is_refused() {
    let fresh = sandbox("");
    let r1 = release(&fresh.root.join("r1"), &variant(V1, false), V1);
    std::fs::create_dir_all(fresh.root.join("home/.local/bin")).unwrap();
    std::fs::write(command_link(&fresh), "mine").unwrap();
    let out = run(
        &fresh,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("move it away"));
    assert!(!root(&fresh).exists(), "nothing created");
    assert_eq!(std::fs::read(command_link(&fresh)).unwrap(), b"mine");
}

fn support_copy(from: &Path, to: &Path) {
    copy_tree(from, to);
}

fn append(path: &Path, bytes: &[u8]) {
    let mut data = std::fs::read(path).unwrap();
    data.extend_from_slice(bytes);
    std::fs::write(path, data).unwrap();
}

/// Check 2 and the running-hub refusal of check 3: update to a higher build (held while a hub
/// answers), rollback, status clean after each, and an interrupted switch repaired by status.
#[test]
fn update_rollback_and_repair() {
    let v2 = bump(V1, 1);
    let mut hub = sandbox("");
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));

    // --no-restart switches the files and leaves the running hub on its version.
    hub.start();
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--no-restart", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&format!(
            "cataly {V1} -> {v2} 전환을 마쳤습니다. 실행 중인 허브는 다시 시작할 때까지 {V1} 버전으로 \
             동작합니다."
        )),
        "{}",
        text(&out)
    );
    assert_eq!(
        hub_version(&hub).as_deref(),
        Some(V1),
        "the hub was not touched"
    );
    hub.stop();
    let (out, s) = status_install(&hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s["current"]["version"], v2.as_str());
    assert_runtime(&hub, &v2);
    assert_eq!(s["previous"]["version"], V1);
    let version = run(&hub, &command_link(&hub), &["version", "--json"]);
    assert!(String::from_utf8_lossy(&version.stdout).contains(&v2));
    a_runtime_left_behind_starts_the_current_hub(&hub, &v2);

    rollback_refuses_another_previous(&hub);
    let out = run(&hub, &command_link(&hub), &["rollback", "--expect", V1]);
    assert!(out.status.success(), "{}", text(&out));
    let (out, s) = status_install(&hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s["current"]["version"], V1);
    assert_runtime(&hub, V1);
    assert_eq!(s["previous"]["version"], v2.as_str());
    assert_eq!(
        std::fs::read_to_string(root(&hub).join("silenced")).unwrap(),
        v2
    );
    // An older candidate is refused outside rollback.
    let out = run(
        &hub,
        BIN.as_ref(),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "updating to the newer one again works: {}",
        text(&out)
    );
    // Already current: nothing changes, said so.
    let out = run(
        &hub,
        BIN.as_ref(),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("cataly {v2} 버전이 이미 설치되어 있습니다. 아무것도 바뀌지 않았습니다.\n"),
    );
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`cataly rollback`으로만 돌아갑니다"),
        "{}",
        text(&out)
    );

    status_repairs_an_interrupted_switch(&hub, &v2);
}

/// Killed between the two renames of the switch: `current` names v2 but the runtime still holds
/// V1. The hub the service would start from it brings the runtime to v2 and runs v2, at the
/// runtime's path, in the same process.
fn a_runtime_left_behind_starts_the_current_hub(hub: &TestHub, v2: &str) {
    let runtime = root(hub).join("runtime/cataly");
    let stale = runtime.with_file_name("stale");
    std::fs::copy(root(hub).join("versions").join(V1).join("cataly"), &stale).unwrap();
    std::fs::rename(&stale, &runtime).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut started = loop {
        match with_env(hub, &runtime)
            .arg("hub")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            child => break child.unwrap(),
        }
    };
    hub.until(Duration::from_secs(20), || {
        (hub_version(hub).as_deref() == Some(v2)).then_some(())
    });
    assert_runtime(hub, v2);
    assert_hub_runs_from_runtime(hub);
    let pid = started.id();
    let reply = hub
        .try_request(r#"{"v":1,"id":1,"method":"status","params":{}}"#)
        .unwrap();
    let v: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        v["ok"]["pid"].as_u64(),
        Some(u64::from(pid)),
        "the same process"
    );
    stop_hub(hub);
    let _ = started.wait();
}

const ROLLBACK_CANONICAL: &str = "[cataly] # keep this comment\n\
    model = 'fake/chat'\nautostart = false\nwork_threads = 'cataly' # keep quotes\n\
    [work]\nmodel = 'fake/work'\n";
const ROLLBACK_LEGACY: &str = "[lead] # keep this comment\n\
    model = 'fake/chat'\nautostart = false\nlane_threads = 'lead' # keep quotes\n\
    [lanes]\nmodel = 'fake/work'\n";

/// Use the real CLI/hub but give the installed previous version a narrower config grammar.
fn rollback_config_layout(hub: &TestHub, current: &str, previous: &str, accepted: Option<&str>) {
    use std::fs;
    use std::os::unix::fs::symlink;

    let program = root(hub);
    let versions = program.join("versions");
    let records = program.join("records");
    fs::create_dir_all(&records).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    for version in [current, previous] {
        fs::create_dir_all(versions.join(version)).unwrap();
        fs::write(versions.join(version).join("cataly.ts"), b"bridge").unwrap();
    }
    // A wrapper rather than a link to the test binary: a start copies the current binary into the
    // runtime, and a debug build is larger than a release binary may be.
    let wrapper = format!("#!/bin/sh\nexec '{BIN}' \"$@\"\n");
    let current_binary = versions.join(current).join("cataly");
    fs::write(&current_binary, &wrapper).unwrap();
    fs::set_permissions(&current_binary, fs::Permissions::from_mode(0o700)).unwrap();
    // Installed since the stable runtime path: the runtime already holds the current binary.
    let runtime = program.join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(runtime.join("cataly"), &wrapper).unwrap();
    fs::set_permissions(runtime.join("cataly"), fs::Permissions::from_mode(0o555)).unwrap();
    symlink(Path::new("versions").join(current), program.join("current")).unwrap();
    let accepted_file = hub.root.join("accepted.toml");
    if let Some(accepted) = accepted {
        fs::write(&accepted_file, format!("{accepted}{ADMISSION}")).unwrap();
    }
    let candidate = versions.join(previous).join("cataly");
    let version = serde_json::json!({
        "version": previous, "target": target(), "commit": "test",
        "omp_minimum": "", "extension_protocol": 1, "store_reader": 999,
    });
    let script = format!(
        r#"#!/bin/sh
case "$1" in
version) printf '%s\n' '{version}';;
config)
    if [ -f '{accepted}' ]; then
        if cmp -s "$4" '{accepted}'; then exec '{bin}' "$@"; fi
    elif [ "$3" = --json ] && [ "$#" = 3 ] && [ "$XDG_CONFIG_HOME" = "$HOME" ] &&
         [ "$XDG_CONFIG_HOME" != '{config_home}' ] &&
         [ ! -e "$XDG_CONFIG_HOME/cataly/config.toml" ]; then
        exec '{bin}' "$@"
    fi
    if [ -f "$4" ] && grep -q '^\[cataly\]' "$4"; then
        setting=cataly.work_threads
    elif [ -f "$4" ] && grep -q '^\[lead\]' "$4"; then
        setting=lead.lane_threads
    else
        setting=unsupported-by-previous
    fi
    printf '{{"valid":false,"errors":[{{"path":"%s"}}]}}\n' "$setting"
    exit 1;;
hub)
    if [ -f '{accepted}' ]; then
        cmp -s '{active}' '{accepted}' || exit 1
    else
        [ ! -e '{active}' ] || exit 1
    fi
    exec '{bin}' "$@";;
esac
"#,
        accepted = accepted_file.display(),
        bin = BIN,
        active = hub.config_path().display(),
        config_home = hub.root.join("config").display(),
    );
    fs::write(&candidate, &script).unwrap();
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700)).unwrap();
    // Each record names its own binary: a start of the current version copies it into the runtime.
    for (version, role, binary) in [
        (current, "current", wrapper.as_bytes()),
        (previous, "previous", script.as_bytes()),
    ] {
        let record = serde_json::json!({
            "version": version, "target": target(), "commit": "test", "source": "test",
            "binary_sha256": sha256(binary), "extension_sha256": sha256(b"bridge"),
            "installed_ms": 0, "role": role,
        });
        let record_path = records.join(format!("{version}.json"));
        fs::write(&record_path, record.to_string()).unwrap();
        fs::set_permissions(record_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn rollback_backups(hub: &TestHub) -> Vec<PathBuf> {
    std::fs::read_dir(hub.config_path().parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("config.toml.before-rollback-")
        })
        .collect()
}

fn rollback_hub_pid(hub: &TestHub) -> Option<u64> {
    let line = hub.try_request(r#"{"v":1,"id":1,"method":"status"}"#)?;
    serde_json::from_str::<Value>(&line).ok()?["ok"]["pid"].as_u64()
}

#[test]
fn rollback_config_keeps_already_compatible_config_without_replacing_it() {
    let hub = sandbox(ROLLBACK_LEGACY);
    rollback_config_layout(&hub, &bump(V1, 1), V1, Some(ROLLBACK_LEGACY));
    let original = std::fs::metadata(hub.config_path()).unwrap().ino();

    let out = hub.cli(&["rollback", "--no-restart"]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        std::fs::metadata(hub.config_path()).unwrap().ino(),
        original
    );
    assert_eq!(rollback_backups(&hub), Vec::<PathBuf>::new());
}

#[test]
fn rollback_config_keeps_absent_config_absent() {
    let hub = sandbox("");
    let config = hub.config_path();
    std::fs::remove_file(&config).unwrap();
    rollback_config_layout(&hub, &bump(V1, 1), V1, None);

    let out = hub.cli(&["rollback", "--no-restart"]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        std::fs::read_link(root(&hub).join("current")).unwrap(),
        Path::new("versions").join(V1)
    );
    assert_eq!(
        std::fs::symlink_metadata(&config).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(rollback_backups(&hub), Vec::<PathBuf>::new());
    assert_eq!(
        std::fs::read_dir(root(&hub).join("staging"))
            .unwrap()
            .count(),
        0
    );
}

/// A file the previous version accepts stays accepted when its warnings outgrow the captured report.
#[test]
fn rollback_config_accepts_a_valid_config_with_more_warnings_than_the_report_keeps() {
    use std::fmt::Write as _;

    let mut config = ROLLBACK_LEGACY.to_string();
    for n in 0..400 {
        write!(
            config,
            "[jobs.host{n}]\nkind = 'pressure'\nenabled = false\nalert_load = 80\n\
             ready_load = 150\nmax_sessions = 20\n"
        )
        .unwrap();
    }
    let hub = sandbox(&config);
    rollback_config_layout(&hub, &bump(V1, 1), V1, Some(&config));
    let check = hub.cli(&["config", "check", "--json"]);
    assert!(check.status.success(), "{}", text(&check));
    assert!(check.stdout.len() > 64 * 1024, "{}", check.stdout.len());
    let original = std::fs::read(hub.config_path()).unwrap();

    let out = hub.cli(&["rollback", "--no-restart"]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        std::fs::read_link(root(&hub).join("current")).unwrap(),
        Path::new("versions").join(V1)
    );
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), original);
    assert_eq!(rollback_backups(&hub), Vec::<PathBuf>::new());
}

#[test]
fn rollback_config_refusal_keeps_the_live_hub_and_install_untouched() {
    let mut hub = sandbox(ROLLBACK_CANONICAL);
    rollback_config_layout(&hub, V1, "0.0.0", Some(ROLLBACK_LEGACY));
    let original = std::fs::read(hub.config_path()).unwrap();
    hub.start();
    let before = snapshot(&hub);

    let out = hub.cli(&["rollback"]);

    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "the candidate cannot read {} (rejected: \"cataly.work_threads\")",
            hub.config_path().display()
        )),
        "{stderr}"
    );
    assert_eq!(snapshot(&hub), before);
    assert_eq!(rollback_hub_pid(&hub), Some(u64::from(hub.pid())));
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), original);
    assert_eq!(rollback_backups(&hub), Vec::<PathBuf>::new());
    assert_eq!(
        std::fs::read_dir(root(&hub).join("staging"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn rollback_config_concurrent_edit_during_stop_is_kept_and_current_hub_restarted() {
    use std::fs;

    let hub = sandbox(ROLLBACK_CANONICAL);
    rollback_config_layout(&hub, V1, "0.0.0", Some(ROLLBACK_CANONICAL));
    let socket = hub.socket();
    let dir = socket.parent().unwrap();
    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let active = hub.config_path();
    let original = fs::read(&active).unwrap();
    let edit = format!("# Edited while the hub was stopping\n{ROLLBACK_CANONICAL}{ADMISSION}");
    let (edit_text, stop_socket) = (edit.clone(), socket.clone());
    let stopping_hub = std::thread::spawn(move || {
        let status = serde_json::json!({
            "version": V1, "protocol": 1, "pid": 1, "started_ms": 0, "uptime_s": 0,
            "socket": "", "state_dir": "", "config_file": "",
            "jobs": 0, "jobs_running": 0, "last_event_id": 0,
        });
        let mut original_at_stop = None;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            if std::io::BufReader::new(&stream)
                .read_line(&mut line)
                .unwrap()
                == 0
            {
                break;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "whoami" => serde_json::json!({ "role": "owner" }),
                "status" => status.clone(),
                "hub.stop" => {
                    original_at_stop = Some(fs::read(&active).unwrap());
                    fs::write(&active, &edit_text).unwrap();
                    fs::remove_file(&stop_socket).unwrap();
                    Value::Null
                }
                other => panic!("unexpected method: {other}"),
            };
            let reply = serde_json::json!({ "v":1, "id":request["id"], "ok":result });
            writeln!(stream, "{reply}").unwrap();
            if original_at_stop.is_some() {
                break;
            }
        }
        original_at_stop
    });
    let before = snapshot(&hub);

    let out = hub.cli(&["rollback"]);
    // If the command never sent a stop, unblock the fixture without indefinitely waiting.
    drop(UnixStream::connect(&socket));
    let original_at_stop = stopping_hub.join().unwrap();
    let restarted = original_at_stop.as_ref().and_then(|_| hub_version(&hub));
    if restarted.is_some() {
        stop_hub(&hub);
    }

    assert_eq!(
        original_at_stop.as_deref(),
        Some(original.as_slice()),
        "{}",
        text(&out)
    );
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("changed meanwhile"));
    assert_eq!(restarted.as_deref(), Some(V1));
    assert_eq!(snapshot(&hub), before);
    assert_eq!(fs::read_to_string(hub.config_path()).unwrap(), edit);
    assert_eq!(rollback_backups(&hub), Vec::<PathBuf>::new());
}

/// `rollback --expect` naming another previous version is refused in the owner's language.
fn rollback_refuses_another_previous(hub: &TestHub) {
    let out = run(hub, &command_link(hub), &["rollback", "--expect", "9.9.9"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("cataly: 보류: 이전 버전은 9.9.9이(가) 아니라 {V1}입니다.\n"),
    );
    // The owner's language decides: in English, the same refusal.
    hub.write_config("[hub]\nlanguage = \"en\"\n");
    let out = run(hub, &command_link(hub), &["rollback", "--expect", "9.9.9"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("cataly: held: the previous version is {V1}, not 9.9.9\n"),
    );
    hub.write_config("");
}

/// Killed between rename and record: the link names the other version, records and runtime do
/// not. Status repairs both records and the runtime once.
fn status_repairs_an_interrupted_switch(hub: &TestHub, v2: &str) {
    let current = root(hub).join("current");
    let tmp = root(hub).join("current.tmp");
    std::os::unix::fs::symlink(Path::new("versions").join(V1), &tmp).unwrap();
    std::fs::rename(&tmp, &current).unwrap();
    let (out, s) = status_install(hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s["repaired"].as_array().unwrap().len(), 3, "{s}");
    assert_eq!(s["current"]["version"], V1);
    assert_eq!(s["previous"]["version"], v2);
    assert_runtime(hub, V1);
    let (out, s) = status_install(hub);
    assert!(
        out.status.success() && s["repaired"].as_array().unwrap().is_empty(),
        "{s}"
    );
}

/// Check 4: a plain `cataly update` restarts a running hub on the new version, switches back when
/// the new hub does not report healthy within 30 s, and holds while a session is busy.
#[test]
fn restart_switches_back_and_holds_while_busy() {
    let (v2, v3) = (bump(V1, 1), bump(V1, 2));
    // An enrolled worker that cannot be reached: the new hub's worker pass names it.
    let mut hub = sandbox("[workers.gone]\ndestination = \"dev@gone\"\n");
    hub.install_fake("ssh");
    hub.fixture("ssh", "down", Some(""));
    let path = std::env::join_paths(
        std::iter::once(hub.root.join("bin"))
            .chain(std::env::split_paths(&support::path_without_omp())),
    )
    .unwrap();
    hub.env.push(("PATH".into(), path.into()));
    hub.env
        .push(("CATALY_PUBLISHED".into(), std::path::PathBuf::from("1")));
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let r3 = release(&hub.root.join("r3"), &variant(&v3, true), &v3);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));

    let mut old = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(V1)).then_some(())
    });
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("measure: update: {said}");
    assert!(
        said.contains(&format!(
            "cataly {V1} -> {v2} 전환을 마쳤습니다. 새 허브가 이전 허브가 닫힌 뒤 "
        )) && said.contains("ms 만에 응답했습니다."),
        "{said}"
    );
    assert!(
        said.contains("\ngone: 연결 안 됨: gone: unreachable: ssh: connect to host gone"),
        "the new hub updated its workers: {said}"
    );
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
    assert_runtime(&hub, &v2);
    assert_hub_runs_from_runtime(&hub);
    let _ = old.wait();

    // The broken build's hub never answers: after 30 s the switch goes back to v2.
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r3.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(7), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.starts_with(&format!(
            "cataly: 되돌림: {v3} 버전이 올라오지 않아 (30초 안에 {v3} 버전으로 응답한 허브가 \
             없습니다) {v2} 버전으로 되돌렸습니다. {v2} 버전이 다시 실행 중입니다."
        )),
        "{said}"
    );
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
    let (_, s) = status_install(&hub);
    assert_eq!(s["current"]["version"], v2.as_str());
    assert_runtime(&hub, &v2);
    assert_hub_runs_from_runtime(&hub);
    stop_hub(&hub);
}

/// The answering hub's image, as the OS reports it, is the runtime: one path for every version,
/// which macOS privacy grants are checked against.
fn assert_hub_runs_from_runtime(hub: &TestHub) {
    let reply = hub
        .try_request(r#"{"v":1,"id":1,"method":"status","params":{}}"#)
        .unwrap();
    let v: Value = serde_json::from_str(&reply).unwrap();
    let pid = v["ok"]["pid"].as_u64().unwrap();
    let image = if cfg!(target_os = "linux") {
        std::fs::read_link(format!("/proc/{pid}/exe")).unwrap()
    } else {
        let out = std::process::Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "txt", "-Fn"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(text.lines().find_map(|l| l.strip_prefix('n')).unwrap())
    };
    assert_eq!(
        image,
        std::fs::canonicalize(root(hub).join("runtime/cataly")).unwrap()
    );
}

/// The owner's plain `cataly update` while the hub runs: the new hub thanks the owner once in his
/// Discord home room, a rollback says so, and an ordinary restart says nothing.
#[test]
fn the_updated_hub_says_so_once_in_the_home_room() {
    const OWNER: &str = "400000000000000001";
    const CH: &str = "600000000000000001";
    let v2 = bump(V1, 1);
    let fake = FakeDiscord::start();
    fake.channel(CH, 0, None);
    let hub = sandbox("");
    let token = hub.private_file("discord-token", "fake-token");
    hub.write_config(&fake.config(&token, OWNER, &[CH]));
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let posts = |f: &FakeDiscord| -> Vec<String> {
        f.bot_messages(CH)
            .iter()
            .map(|m| m["content"].as_str().unwrap_or_default().to_string())
            .collect()
    };

    let mut first = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(V1)).then_some(())
    });
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
    let _ = first.wait();
    let updated = fake.wait(Duration::from_secs(90), |f| {
        let p = posts(f);
        (!p.is_empty()).then_some(p)
    });
    assert_eq!(updated.len(), 1, "{updated:?}");
    assert!(
        updated[0].starts_with(&format!(
            "{v2} 버전으로 업데이트했습니다. 주인님, 감사합니다!\n{V1} -> {v2}"
        )),
        "{updated:?}"
    );

    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(hub_version(&hub).as_deref(), Some(V1));
    let after = fake.wait(Duration::from_secs(90), |f| {
        let p = posts(f);
        (p.len() >= 2).then_some(p)
    });
    assert!(
        after[1].starts_with(&format!("{V1} 버전으로 되돌렸습니다.\n{v2} -> {V1}")),
        "{after:?}"
    );

    // An ordinary restart of the same version says nothing.
    stop_hub(&hub);
    let mut again = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(V1)).then_some(())
    });
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(posts(&fake).len(), 2, "{:?}", posts(&fake));
    stop_hub(&hub);
    let _ = again.wait();
}

/// Check 4, the hold: a lead waiting on a dialog refuses the orderly stop; after 60 s the update is
/// held, nothing changed and the hub still runs.
#[test]
fn restart_holds_while_a_session_is_busy() {
    let v2 = bump(V1, 1);
    let mut hub = sandbox("");
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns", "ask"] {
        hub.fixture("omp", f, Some(""));
    }
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        work.display()
    ));
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    // Back on V1 (its extension matches the test hub), with v2 kept as the previous version.
    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert!(out.status.success(), "{}", text(&out));
    std::fs::remove_file(root(&hub).join("silenced")).unwrap();
    hub.start();
    hub.until(Duration::from_secs(20), || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live").then_some(())
    });
    let sent = hub.cli(&["chat", "send", "please ASK me"]);
    assert!(sent.status.success(), "{sent:?}");
    hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["chat", "status", "--json"]);
        v["session"]["dialogs"]
            .as_array()
            .is_some_and(|d| !d.is_empty())
            .then_some(())
    });
    let before = snapshot(&hub);
    let started = Instant::now();
    // This build, not the installed variant (variants are cached builds of an older commit).
    let out = run(&hub, BIN.as_ref(), &["rollback"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.starts_with(
            "cataly: 보류: 업데이트가 작업 중인 세션을 기다리고 있습니다 (Cataly가 대화 상자의 답을 \
             기다리는 중)."
        ) && said.contains("작업이 끝나면 다시 실행해주세요"),
        "{}",
        text(&out)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with("작업 중인 세션을 기다리는 중입니다 (Cataly가 대화 상자의"))
            .count(),
        1,
        "one waiting line: {}",
        text(&out)
    );
    assert!(started.elapsed() >= Duration::from_mins(1));
    assert_eq!(snapshot(&hub), before, "held: nothing changed");
    assert!(
        !root(&hub).join("silenced").exists(),
        "a held rollback does not silence the version"
    );
    assert_eq!(
        hub_version(&hub).as_deref(),
        Some(V1),
        "the hub was not stopped"
    );
}

/// Check 7: one notice per newer stable release, never for a version rolled back from, no request
/// with the check off; `cataly check` and `cataly update` read the same release and download its
/// assets through GitHub's redirect.
#[test]
fn update_notice_check_and_download() {
    let v2 = bump(V1, 1);
    let github = FakeGithub::start();
    let config = format!(
        "[update]\napi_base = \"{}\"\nfirst_after = \"1s\"\n",
        github.base()
    );
    let mut hub = sandbox(&config);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    github.publish(&format!("v{v2}"), r2);
    let latest = |g: &FakeGithub| g.seen().iter().filter(|p| p.ends_with("/releases")).count();

    hub.start();
    let notices = |h: &TestHub| {
        h.events()
            .into_iter()
            .filter(|e| e["kind"] == "update.available")
            .count()
    };
    hub.until(Duration::from_secs(20), || {
        (notices(&hub) == 1).then_some(())
    });
    let event = hub
        .events()
        .into_iter()
        .find(|e| e["kind"] == "update.available")
        .unwrap();
    assert!(
        event["text"].as_str().unwrap().contains("\"업데이트해\""),
        "{event}"
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(notices(&hub), 1);
    assert_eq!(latest(&github), 1, "one check a day");
    hub.stop();
    hub.start();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(notices(&hub), 1, "announced once, also after a restart");
    assert_eq!(latest(&github), 1);
    hub.stop();

    // `cataly check` and an update from GitHub through the redirect; the sandbox's bridge link
    // made for the hub above is not Cataly's install link, so it goes first.
    std::fs::remove_file(hub.root.join("home/.omp/agent/extensions/cataly.ts")).unwrap();
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let out = run(&hub, BIN.as_ref(), &["check", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    assert_eq!(v["verdict"], "newer", "{}", text(&out));
    let out = run(&hub, &command_link(&hub), &["update"]);
    assert!(out.status.success(), "{}", text(&out));
    let (_, s) = status_install(&hub);
    assert_eq!(s["current"]["version"], v2.as_str());
    assert!(
        s["current"]["source"]
            .as_str()
            .unwrap()
            .contains("/releases/tag/v"),
        "{s}"
    );

    // Rolled back from: never announced.
    let mut silenced = sandbox(&config);
    let data = root(&silenced);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("silenced"), &v2).unwrap();
    std::fs::set_permissions(
        data.join("silenced"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let seen = latest(&github);
    silenced.start();
    silenced.until(Duration::from_secs(20), || {
        (latest(&github) > seen).then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(notices(&silenced), 0);
    silenced.stop();

    // Off: no request at all.
    let mut off = sandbox(&format!(
        "[update]\ncheck = false\napi_base = \"{}\"\nfirst_after = \"1s\"\n",
        github.base()
    ));
    let seen = github.seen().len();
    off.start();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(github.seen().len(), seen, "no request while off");
    assert_eq!(notices(&off), 0);
    off.stop();
}

/// An explicit prerelease check compares the installed version to the exact tag, not the stable
/// release list. Checking needs only metadata, so no release binaries need to be built here.
#[test]
fn check_orders_numbered_prereleases() {
    let github = FakeGithub::start();
    let config = format!("[update]\napi_base = \"{}\"\n", github.base());
    for (installed, available, verdict) in [
        ("1.2.3-rc.2", "1.2.3-rc.10", "newer"),
        ("1.2.3-rc.10", "1.2.3-rc.2", "older"),
    ] {
        let hub = TestHub::new(&config);
        let program = root(&hub);
        let active = Path::new("versions").join(installed);
        std::fs::create_dir_all(program.join(&active)).unwrap();
        std::os::unix::fs::symlink(&active, program.join("current")).unwrap();

        let folder = hub.root.join("release");
        std::fs::create_dir(&folder).unwrap();
        for name in [
            "SHA256SUMS".to_string(),
            "SHA256SUMS.sig".to_string(),
            format!("cataly-{available}-{}", target()),
            format!("cataly-{available}.ts"),
        ] {
            std::fs::write(folder.join(name), []).unwrap();
        }
        let tag = format!("v{available}");
        github.publish(&tag, folder);
        let out = run(&hub, BIN.as_ref(), &["check", "--json", "--tag", &tag]);
        assert!(out.status.success(), "{}", text(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["installed"], installed);
        assert_eq!(v["release"], available);
        assert_eq!(v["verdict"], verdict, "{}", text(&out));
    }
}

/// `install.sh` with no tag reads the release list, as GitHub prints it, through a fake `curl`, and
/// installs the newest stable Cataly release: newer prereleases, drafts and releases of other
/// software are skipped, text in a release body is never taken for a tag, and a newest release
/// without this host's binary is refused by name.
#[test]
fn install_sh_picks_the_newest_stable_cataly_release() {
    let hub = sandbox("");
    // A debug build without debug info, so it stays under install.sh's 128 MiB bound.
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let fake = hub.root.join("curl-bin");
    let log = hub.root.join("curl.log");
    std::fs::create_dir_all(&fake).unwrap();
    let curl = format!(
        "#!/bin/sh\nout=''\nprev=''\nurl=''\n\
         for a in \"$@\"; do [ \"$prev\" = -o ] && out=$a; prev=$a; url=$a; done\n\
         echo \"$url\" >> '{log}'\n\
         case \"$url\" in\n\
         'https://api.github.com/repos/vntrevx/Cataly/releases?per_page=30') cp '{list}' \"$out\" ;;\n\
         https://github.com/vntrevx/Cataly/releases/download/v{V1}/*) cp '{r1}'/\"${{url##*/}}\" \"$out\" ;;\n\
         *) exit 22 ;;\nesac\n",
        log = log.display(),
        list = hub.root.join("releases.json").display(),
        r1 = r1.display(),
    );
    std::fs::write(fake.join("curl"), curl).unwrap();
    std::fs::set_permissions(fake.join("curl"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let names = |v: &str, binary: bool| -> Value {
        let mut names = vec![
            "SHA256SUMS".to_string(),
            "SHA256SUMS.sig".into(),
            format!("cataly-{v}.ts"),
            "install.sh".into(),
        ];
        if binary {
            names.push(format!("cataly-{v}-{}", target()));
        }
        names
            .into_iter()
            .map(|n| serde_json::json!({ "name": n, "state": "uploaded", "uploader": { "login": "o" } }))
            .collect()
    };
    let entry = |tag: &str, prerelease: bool, draft: bool, assets: Value| {
        serde_json::json!({
            "url": "https://api.github.com/x", "author": { "login": "o", "id": 1 },
            "tag_name": tag, "name": tag, "draft": draft, "prerelease": prerelease,
            "assets": assets,
            "body": "notes, with {braces} and \"tag_name\": \"v100.0.0\", \"name\": \"SHA256SUMS\"",
        })
    };
    let install = |list: Value| {
        std::fs::write(
            hub.root.join("releases.json"),
            serde_json::to_string_pretty(&list).unwrap(),
        )
        .unwrap();
        let mut path = std::ffi::OsString::from(&fake);
        path.push(":");
        path.push(support::path_without_omp());
        with_env(&hub, Path::new("sh"))
            .env("PATH", path)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
            .output()
            .unwrap()
    };

    let out = install(serde_json::json!([
        entry("v99.0.0-rc.1", false, false, names("99.0.0-rc.1", true)),
        entry("v98.0.0", true, false, names("98.0.0", true)),
        entry("v97.0.0", false, true, names("97.0.0", true)),
        entry(
            "v96.0.0",
            false,
            false,
            serde_json::json!([{ "name": "other-tool.tar.gz" }])
        ),
        entry(&format!("v{V1}"), false, false, names(V1, true)),
        entry("v0.0.1", false, false, names("0.0.1", true)),
    ]));
    assert!(out.status.success(), "{}", text(&out));
    let (_, s) = status_install(&hub);
    assert_eq!(s["current"]["version"], V1, "{s}");
    let fetched = std::fs::read_to_string(&log).unwrap();
    assert!(
        fetched
            .lines()
            .skip(1)
            .all(|u| u.contains(&format!("/download/v{V1}/"))),
        "{fetched}"
    );

    let out = install(serde_json::json!([
        entry("v50.0.0", false, false, names("50.0.0", false)),
        entry(&format!("v{V1}"), false, false, names(V1, true)),
    ]));
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains(&format!(
            "release v50.0.0 has no cataly-50.0.0-{}",
            target()
        )),
        "{said}"
    );
}

/// The sandbox's store.
fn store(hub: &TestHub) -> PathBuf {
    hub.root.join("state/cataly/cataly.db")
}

/// Sets the store's reader floor (`meta.min_reader`), as a later non-additive schema would.
fn set_floor(hub: &TestHub, floor: i64) {
    let conn = rusqlite::Connection::open(store(hub)).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'min_reader'",
        [floor.to_string()],
    )
    .unwrap();
}

/// Copies `from` into `to` as `copy_tree` does, writing a file only when its bytes (after
/// `rewrite`) changed, so an unchanged tree does not rebuild.
fn sync_tree(from: &Path, to: &Path, rewrite: &dyn Fn(&Path, Vec<u8>) -> Vec<u8>) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().filter_map(Result::ok) {
        let name = entry.file_name();
        if name == "target" || name == ".git" || name == "node_modules" {
            continue;
        }
        let (path, dest) = (entry.path(), to.join(&name));
        if entry.file_type().unwrap().is_dir() {
            sync_tree(&path, &dest, rewrite);
        } else if entry.file_type().unwrap().is_file() {
            let bytes = rewrite(&path, std::fs::read(&path).unwrap());
            if std::fs::read(&dest).ok().as_deref() != Some(&bytes[..]) {
                std::fs::write(&dest, bytes).unwrap();
            }
        }
    }
}

const CAPABILITY_LESS_VERSION: &str = "0.2.6";

/// A build reporting the last release without `store_reader`, under the variants' build lock.
fn capability_less() -> PathBuf {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("install-variants");
    std::fs::create_dir_all(&out_dir).unwrap();
    let lock = std::fs::File::create(out_dir.join(".lock")).unwrap();
    lock.lock().unwrap();
    let report = repo.join("src/sys/release.rs");
    let manifest = repo.join("Cargo.toml");
    let field = "store_reader: Some(crate::store::latest_schema()),";
    sync_tree(
        repo,
        &out_dir.join("src-capability-less"),
        &|path, bytes| {
            if path == manifest {
                return String::from_utf8(bytes)
                    .unwrap()
                    .replacen(
                        &format!("\nversion = \"{V1}\"\n"),
                        &format!("\nversion = \"{CAPABILITY_LESS_VERSION}\"\n"),
                        1,
                    )
                    .into_bytes();
            }
            if path != report {
                return bytes;
            }
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains(field), "the report no longer sets {field}");
            // `.and(None)` keeps the schema import in use, so the build stays free of warnings.
            let none = "store_reader: Some(crate::store::latest_schema()).and(None),";
            text.replacen(field, none, 1).into_bytes()
        },
    );
    // Its own target folder: the shared one's `target/debug/cataly` is whichever crate copy put it
    // there last, and a variant's binary (also 0.2.6, with the capability) was seen standing in
    // for this one after a build that found nothing to rebuild.
    let target = out_dir.join("target-capability-less");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let built = std::process::Command::new(cargo)
        .args(["build", "--offline", "--bin", "cataly"])
        .current_dir(out_dir.join("src-capability-less"))
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_PROFILE_DEV_DEBUG", "false")
        .env_remove("CATALY_RELEASE_KEY")
        .env_remove("CATALY_COMMIT")
        .status()
        .unwrap();
    assert!(built.success(), "the capability-less build failed");
    let out = out_dir.join("cataly-capability-less");
    let part = out_dir.join("cataly-capability-less.part");
    std::fs::copy(target.join("debug/cataly"), &part).unwrap();
    std::fs::rename(&part, &out).unwrap();
    out
}

/// The store refusal, held, in the default language (Korean), naming `version`.
fn refused_for_the_store(out: &Output, version: &str) -> bool {
    String::from_utf8_lossy(&out.stderr).contains(&format!(
        "cataly: 보류: 대화 보존을 위해 저장소를 업그레이드했습니다. {version} 버전은 이 저장소를 읽을 수 \
         없습니다"
    ))
}

/// An older reader is refused before the live hub is stopped or anything switched. Store reads
/// leave its writer usable. The permitted rollback also restarts normally; simulated floor changes
/// happen only while the hub is stopped, never through a second live writer.
#[test]
fn a_rollback_across_the_store_floor_is_refused_before_anything_stops() {
    let v2 = bump(V1, 1);
    let hub = sandbox("");
    let r1 = release(
        &hub.root.join("r1"),
        &capability_less(),
        CAPABILITY_LESS_VERSION,
    );
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", r1.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));

    let mut running = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(v2.as_str())).then_some(())
    });
    let before = snapshot(&hub);
    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(
        refused_for_the_store(&out, CAPABILITY_LESS_VERSION),
        "{}",
        text(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("업그레이드 전 저장소 사본이 없어"),
        "no copy is invented: {}",
        text(&out)
    );
    assert_eq!(snapshot(&hub), before, "nothing switched");
    assert!(!root(&hub).join("silenced").exists());
    assert_eq!(
        hub_version(&hub).as_deref(),
        Some(v2.as_str()),
        "the hub was not stopped"
    );

    // Normal CLI reads must leave the running hub and its store writer usable.
    let commands: &[&[&str]] = &[
        &["status", "--json"],
        &["chat", "status", "--json"],
        &[
            "chat",
            "send",
            "keep this queued across the reader preflight",
        ],
    ];
    for args in commands {
        let out = run(&hub, &command_link(&hub), args);
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));

    stop_hub(&hub);
    let _ = running.wait();
    // Simulate a compatible store only after its sole writer has stopped.
    set_floor(&hub, 10);
    let mut running = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(v2.as_str())).then_some(())
    });
    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(hub_version(&hub).as_deref(), Some(CAPABILITY_LESS_VERSION));
    let _ = running.wait();
    stop_hub(&hub);
}

/// A previous version whose report predates the store reader capability is refused once the
/// store's floor is above the schema such releases read, and allowed at it; `install.sh` going
/// back over an install whose binary has the check is refused by that binary before anything is
/// replaced.
#[test]
fn unknown_capability_and_install_sh_downgrades_are_refused() {
    let v2 = bump(V1, 1);
    let hub = sandbox("");
    let old = release(
        &hub.root.join("old"),
        &capability_less(),
        CAPABILITY_LESS_VERSION,
    );
    let r1 = release(&hub.root.join("r1"), &variant(V1, false), V1);
    let r2 = release(&hub.root.join("r2"), &variant(&v2, false), &v2);
    let out = run(
        &hub,
        BIN.as_ref(),
        &["install", "--from", old.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let out = run(
        &hub,
        &command_link(&hub),
        &["update", "--from", r2.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", text(&out));
    let mut first = installed_hub(&hub);
    hub.until(Duration::from_secs(20), || {
        (hub_version(&hub).as_deref() == Some(v2.as_str())).then_some(())
    });
    stop_hub(&hub);
    let _ = first.wait();

    set_floor(&hub, 11);
    let before = snapshot(&hub);
    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(
        refused_for_the_store(&out, CAPABILITY_LESS_VERSION),
        "{}",
        text(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("스키마 10까지 읽고"),
        "{}",
        text(&out)
    );
    assert_eq!(snapshot(&hub), before, "nothing switched");

    for (folder, floor, version) in [(&old, 11, CAPABILITY_LESS_VERSION), (&r1, 99, V1)] {
        set_floor(&hub, floor);
        let out = install_sh(&hub, folder);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(refused_for_the_store(&out, version), "{}", text(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!(
                "the installed Cataly refused {version}; nothing was installed"
            )),
            "{}",
            text(&out)
        );
        assert_eq!(snapshot(&hub), before, "nothing replaced");
    }

    // At the schema capability-less releases read, the same rollback goes through.
    set_floor(&hub, 10);
    let out = run(&hub, &command_link(&hub), &["rollback"]);
    assert!(out.status.success(), "{}", text(&out));
    let (_, s) = status_install(&hub);
    assert_eq!(s["current"]["version"], CAPABILITY_LESS_VERSION);
}

/// An install leaves its version folders read-only. The sandbox holding one still goes when its
/// test ends, also when the test fails (unless `CATALY_TEST_KEEP=1` keeps it for debugging).
#[test]
fn a_sandbox_with_an_installed_layout_leaves_nothing_in_tmp() {
    let installed = |root: &Path| {
        let version = root.join("home/.local/share/cataly/versions/0.2.5");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(version.join("cataly"), "x").unwrap();
        std::fs::set_permissions(&version, std::fs::Permissions::from_mode(0o555)).unwrap();
    };
    let hub = TestHub::new("");
    let root = hub.root.clone();
    installed(&root);
    drop(hub);
    assert!(!root.exists(), "{} left behind", root.display());

    let temp = support::TempRoot::new("cy-guard");
    let root = temp.to_path_buf();
    installed(&root);
    drop(temp);
    assert!(!root.exists(), "{} left behind", root.display());

    let hub = TestHub::new("");
    let root = hub.root.clone();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        installed(&hub.root);
        panic!("a failing test");
    }));
    assert!(failed.is_err());
    let kept = std::env::var_os("CATALY_TEST_KEEP").is_some_and(|v| v == "1");
    assert_eq!(root.exists(), kept, "{}", root.display());
    if kept {
        support::tree::release(&root);
    }
}
