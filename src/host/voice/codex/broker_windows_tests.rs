use std::fs;

use super::windows::broker_command;
use super::*;
use crate::sys::fs::tests::scratch;

fn fixture_env(root: &Path, key: &str) -> Option<OsString> {
    match key {
        "USERPROFILE" | "APPDATA" | "LOCALAPPDATA" | "SystemRoot" => Some(root.into()),
        "CODEX_HOME" => Some(root.join("managed login").into()),
        "PATH" | "HOME" => Some(root.join("untrusted").into()),
        "OPENAI_API_KEY" | "CODEX_API_KEY" | "RUST_LOG" => Some("fixture-secret".into()),
        _ => None,
    }
}

#[test]
fn finds_native_npm_and_local_installations_but_never_shims_or_path() {
    let root = scratch("codex-discovery");
    let install = |path: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"fixture").unwrap();
        path
    };
    install(r"untrusted\codex.exe");
    install(r"npm\codex.cmd");
    install(r".local\bin\codex.cmd");
    install(r"managed login\bin\codex.exe");
    let prepare = || broker_command(|key| fixture_env(&root, key));
    assert!(prepare().is_err());

    for relative in [
        r"npm\node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\codex\codex.exe",
        r"npm\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\codex\codex.exe",
        r".local\bin\codex.exe",
        r".codex\bin\codex.exe",
        r"Programs\Codex\codex.exe",
    ] {
        let image = install(relative);
        {
            let (command, _cwd, _pins) = prepare().unwrap();
            assert_eq!(command.as_std().get_program(), image.as_os_str());
            assert!(fs::remove_file(&image).is_err(), "image was not pinned");
        }
        fs::remove_file(image).unwrap();
    }
}

#[test]
fn isolates_profile_environment_and_private_working_directory() {
    let root = scratch("codex-isolation");
    let bin = root.join(r".local\bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("codex.exe"), b"fixture").unwrap();
    let (command, cwd, _pins) = broker_command(|key| fixture_env(&root, key)).unwrap();
    crate::sys::fs::check_private_dir(&cwd.0).unwrap();
    let command = command.as_std();
    let vars: std::collections::BTreeMap<_, _> = command
        .get_envs()
        .map(|(key, value)| (key.to_str().unwrap(), value.unwrap()))
        .collect();
    assert_eq!(vars["USERPROFILE"], root.as_os_str());
    assert_eq!(vars["HOME"], root.as_os_str());
    assert_eq!(vars["CODEX_HOME"], root.join("managed login").as_os_str());
    assert_eq!(vars["TEMP"], cwd.0.as_os_str());
    assert_eq!(vars["TMP"], cwd.0.as_os_str());
    assert_eq!(vars["RUST_LOG"], "off");
    for key in ["OPENAI_API_KEY", "CODEX_API_KEY", "PATH"] {
        assert!(!vars.contains_key(key));
    }
    let path = cwd.0.clone();
    drop(cwd);
    assert!(!path.exists());

    for (key, invalid) in [
        ("USERPROFILE", r"C:relative"),
        ("APPDATA", r"\\remote\share"),
        ("LOCALAPPDATA", r"\relative"),
        ("CODEX_HOME", r"..\login"),
    ] {
        let result = broker_command(|name| {
            if name == key {
                Some(invalid.into())
            } else {
                fixture_env(&root, name)
            }
        });
        assert!(result.is_err(), "accepted {key}");
    }
}

const MODE: &str = "CATALY_CODEX_BROKER_FIXTURE";
const FIXTURE: &str = "host::voice::codex::broker::windows_tests::child_fixture";

#[test]
fn child_fixture() {
    use std::io::Write as _;

    match env::var(MODE).as_deref() {
        Ok("launcher") => {
            std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", FIXTURE, "--nocapture"])
                .env(MODE, "leaf")
                .status()
                .unwrap();
        }
        Ok("leaf") => {
            let mut output = std::io::stdout().lock();
            writeln!(output, "leaf ready").unwrap();
            output.flush().unwrap();
            std::thread::sleep(Duration::from_secs(20));
        }
        _ => {}
    }
}

#[tokio::test]
async fn shutdown_and_cancellation_close_the_whole_broker_job() {
    let root = scratch("codex-broker-job");
    for cancel in [true, false] {
        let cwd = PrivateCwd::create(&root).unwrap();
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", FIXTURE, "--nocapture"])
            .env_clear()
            .env("SystemRoot", env::var_os("SystemRoot").unwrap())
            .env(MODE, "launcher")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut broker = Broker::spawn(command, &cwd.0).unwrap();
        let mut lines = BufReader::new(broker.0.stdout().take().unwrap()).lines();
        timeout(Duration::from_secs(5), async {
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                if line.ends_with("leaf ready") {
                    break;
                }
            }
        })
        .await
        .expect("grandchild did not inherit stdout");
        if !cancel {
            broker.finish().await.unwrap();
        }
        drop(broker);
        timeout(Duration::from_secs(2), async {
            while lines.next_line().await.unwrap().is_some() {}
        })
        .await
        .expect("broker or grandchild still held stdout");
    }
}
