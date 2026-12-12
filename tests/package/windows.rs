//! Exercise real Windows image mappings, package ownership and the named-pipe hub.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::support::github::FakeGithub;
use crate::support::release::{
    V1, bump, hub_version, release, stop_hub, text, trust_test_key, variant,
};
use crate::support::{BIN, TestHub, create_private_dir};

fn image(src: &Path, dest: &Path) {
    let dest = dest
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join(dest.file_name().unwrap());
    let mut out = cigar_windows_ipc::create_owner_only_credential_file(&dest).unwrap();
    std::io::copy(&mut fs::File::open(src).unwrap(), &mut out).unwrap();
}

fn place(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    create_private_dir(dir);
    let exe = dir.join("cataly.exe");
    image(Path::new(BIN), &exe);
    exe
}

#[test]
fn signed_install_from_a_package_activates_only_the_native_destination() {
    let mut hub = TestHub::new("");
    trust_test_key(&mut hub);
    let exe = place(&hub.root.join("roaming/npm/node_modules/cataly-windows-x64"));
    let assets = release(&hub.root.join("assets"), Path::new(BIN), V1);
    let install = || {
        hub.sandboxed(&exe)
            .args(["install", "--no-path", "--from"])
            .arg(&assets)
            .output()
            .unwrap()
    };
    let signature = assets.join("SHA256SUMS.sig");
    let original = fs::read(&signature).unwrap();
    fs::write(&signature, b"invalid").unwrap();
    let facade = hub.root.join("local/Cataly/bin/cataly.exe");
    assert_eq!(install().status.code(), Some(6));
    assert!(!facade.exists());
    fs::write(&signature, original).unwrap();
    let out = install();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(fs::read(&exe).unwrap(), fs::read(BIN).unwrap());
    // The new command cannot depend on its invoking package.
    fs::remove_file(&exe).unwrap();
    let out = hub
        .sandboxed(facade)
        .args(["version", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["version"],
        V1
    );
}

#[test]
fn local_dependencies_cannot_select_a_global_manager() {
    let hub = TestHub::new("[hub]\nlanguage = \"en\"\n");
    for dir in ["project", "project/install/global"] {
        let exe = place(&hub.root.join(dir).join("node_modules/cataly-windows-x64"));
        let out = hub
            .sandboxed(exe)
            .args(["update", "--from", "."])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(6), "{}", text(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("no global npm or Bun install"),
            "{}",
            text(&out)
        );
    }
}

fn build_manager(tool: &Path) {
    let built = Command::new("rustc")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/package/manager.rs"))
        .args(["--edition=2024", "-o"])
        .arg(tool)
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", text(&built));
}

#[test]
fn npm_restarts_on_the_new_package_and_bun_leaves_the_answering_hub_alone() {
    let version = bump(V1, 1);
    let new = variant(&version, false);
    for npm in [true, false] {
        let github = FakeGithub::start();
        let mut hub = TestHub::new(&format!(
            "[hub]\nlanguage = \"en\"\n[update]\napi_base = \"{}\"\ncheck = false\n",
            github.base()
        ));
        let bin = hub.root.join("bin");
        fs::create_dir(&bin).unwrap();
        hub.env.push(("PATH".into(), bin.clone()));
        let (dir, tool) = if npm {
            let prefix = hub.root.join("npm & tools");
            hub.env.push(("NPM_CONFIG_PREFIX".into(), prefix.clone()));
            let script = prefix.join("node_modules/npm/bin/npm-cli.js");
            fs::create_dir_all(script.parent().unwrap()).unwrap();
            fs::write(script, "").unwrap();
            (prefix.join("node_modules/cataly/node_modules"), "node.exe")
        } else {
            let home = hub.root.join("Bun & tools");
            hub.env.push(("BUN_INSTALL".into(), home.clone()));
            (home.join("install/global/node_modules"), "bun.exe")
        };
        build_manager(&bin.join(tool));
        let exe = place(&dir.join("cataly-windows-x64"));
        github.publish(
            &format!("v{version}"),
            release(&hub.root.join("assets"), &new, &version),
        );
        hub.child = Some(
            hub.sandboxed(&exe)
                .arg("hub")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        hub.wait_ready();
        let bridge = hub.root.join("home/.omp/agent/extensions/cataly.ts");
        let update = || {
            let mut cmd = hub.sandboxed(&exe);
            cmd.arg("update");
            if !npm {
                cmd.arg("--no-restart");
            }
            // The replacement hub must not keep the update command's output pipes open.
            let (tx, rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let _ = tx.send(cmd.output());
            });
            let result = rx.recv_timeout(crate::support::patience(Duration::from_secs(45)));
            let output = result.unwrap_or_else(|e| {
                let log = fs::read_to_string(hub.root.join("manager.log"));
                panic!("update did not release its pipes (npm={npm}): {e}; manager: {log:?}")
            });
            reader.join().unwrap();
            output.unwrap()
        };
        if npm {
            // A successful manager exit is not sufficient: an unusable image must
            // be replaced through that manager and the previous hub started again.
            image(Path::new(BIN), &hub.root.join(format!("{V1}.exe")));
            hub.private_file(&format!("{version}.exe"), "corrupt package");
            let failed = update();
            assert_eq!(failed.status.code(), Some(7), "{}", text(&failed));
            assert_eq!(hub_version(&hub).as_deref(), Some(V1));
            let log = fs::read_to_string(hub.root.join("manager.log")).unwrap();
            assert_eq!(log.lines().collect::<Vec<_>>(), [version.as_str(), V1]);
        } else {
            fs::write(hub.root.join("fail"), "").unwrap();
            let failed = update();
            assert_eq!(failed.status.code(), Some(6), "{}", text(&failed));
            assert!(String::from_utf8_lossy(&failed.stderr).contains("registry unavailable"));
            assert_eq!(hub_version(&hub).as_deref(), Some(V1));
            fs::remove_file(hub.root.join("fail")).unwrap();
        }
        image(&new, &hub.root.join(format!("{version}.exe")));
        let out = update();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(
            hub_version(&hub).as_deref(),
            Some(if npm { version.as_str() } else { V1 })
        );
        let extension = hub.sandboxed(&exe).arg("extension").output().unwrap();
        assert_eq!(fs::read(&bridge).unwrap(), extension.stdout);
        let log = fs::read_to_string(hub.root.join("manager.log")).unwrap();
        assert_eq!(log.lines().last(), Some(version.as_str()));
        let again = update();
        assert!(again.status.success(), "{}", text(&again));
        assert_eq!(
            fs::read_to_string(hub.root.join("manager.log")).unwrap(),
            log
        );
        stop_hub(&hub);
        let uninstall = hub.sandboxed(&exe).arg("uninstall").output().unwrap();
        assert!(uninstall.status.success(), "{}", text(&uninstall));
        assert!(exe.is_file());
        assert!(!bridge.exists());
    }
}
