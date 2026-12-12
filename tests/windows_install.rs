//! Native Windows installation: signed assets, a durable activation, and safe removal.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(debug_assertions)]
use serde_json::Value;

use support::discord::{FakeDiscord, GUILD};
use support::release::{SEED, V1, key_hex, sign_folder, text};
use support::{BIN, TempRoot, TestHub};

/// Run this test executable as the terminal program so both sides of the Windows
/// launcher exercise native argv, inherited handles and the actual child exit status.
#[test]
fn tern_console_preserves_environment_arguments_and_stdio() {
    let image = std::env::current_exe().unwrap();
    let name = "session & test=1.exe";
    if image.ends_with(name) {
        assert_eq!(std::env::var("CATALY_LAUNCH").unwrap(), "test-tern-console");
        assert_eq!(std::env::var("PI_JS").unwrap(), "0");
        assert_eq!(std::env::var("PI_PY").unwrap(), "0");
        assert_eq!(
            std::env::var("CATALY_SOCKET").unwrap(),
            r"C:\test & work=here\hub.sock"
        );
        assert_eq!(
            Path::new(&std::env::var_os("CATALY_BRIDGE_EXE").unwrap())
                .canonicalize()
                .unwrap(),
            Path::new(BIN).canonicalize().unwrap()
        );
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "terminal input");
        writeln!(std::io::stdout().lock(), "terminal output").unwrap();
        std::process::exit(17);
    }
    let dir = TempRoot::new("cy-tern");
    let program = dir.join(name);
    std::fs::copy(image, &program).unwrap();
    let mut launcher = Install::command_in(&dir, Path::new(BIN))
        .env("PI_JS", "1")
        .env("PI_PY", "1")
        .env("CATALY_BRIDGE_EXE", "wrong.exe")
        .args([
            "--internal-tern",
            "CATALY_LAUNCH=test-tern-console",
            r"CATALY_SOCKET=C:\test & work=here\hub.sock",
            "PI_JS=0",
            "PI_PY=0",
            "--",
        ])
        .arg(&program)
        .args([
            "--exact",
            "tern_console_preserves_environment_arguments_and_stdio",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(launcher.stdin.take().unwrap(), "terminal input").unwrap();
    let result = launcher.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(17), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("terminal output"));
}

struct Install {
    dir: TempRoot,
    signed: PathBuf,
    extension: Vec<u8>,
}

impl Install {
    fn new() -> Self {
        let dir = TempRoot::new("cy-windows-install");
        let signed = dir.join("signed");
        std::fs::create_dir(&signed).unwrap();
        std::fs::copy(BIN, signed.join(format!("cataly-{V1}-windows-x64"))).unwrap();
        let output = Self::command_in(&dir, Path::new(BIN))
            .arg("extension")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        std::fs::write(signed.join(format!("cataly-{V1}.ts")), &output.stdout).unwrap();
        sign_folder(&signed, SEED);
        Self {
            dir,
            signed,
            extension: output.stdout,
        }
    }

    fn command_in(dir: &Path, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env("HOME", dir.join("home"))
            .env("USERPROFILE", dir.join("home"))
            .env("APPDATA", dir.join("roaming"))
            .env("LOCALAPPDATA", dir.join("local"))
            .env("PI_CODING_AGENT_DIR", dir.join("omp-agent"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_RUNTIME_DIR", dir.join("runtime"))
            .env("CATALY_RELEASE_KEY", key_hex())
            .env("PATH", "")
            .env_remove("CATALY_SOCKET")
            .env_remove("CATALY_FAULT");
        cmd
    }

    fn root(&self) -> PathBuf {
        self.dir.join("local/Cataly")
    }

    fn facade(&self) -> PathBuf {
        self.root().join("bin/cataly.exe")
    }

    fn bridge(&self) -> PathBuf {
        self.dir.join("omp-agent/extensions/cataly.ts")
    }

    fn install(&self) -> Command {
        let mut cmd = Self::command_in(&self.dir, Path::new(BIN));
        cmd.args(["install", "--no-path", "--from"])
            .arg(&self.signed);
        cmd
    }

    fn installed(&self, args: &[&str]) -> Output {
        Self::command_in(&self.dir, &self.facade())
            .args(args)
            .output()
            .unwrap()
    }
}

const TEST_BOT_TOKEN: &str = "onboarding-loopback-token";
const NO_WINDOW: u32 = 0x0800_0000;

fn install_for_wizard(hub: &TestHub) -> PathBuf {
    let i = Install::new();
    let install = hub
        .command(&["install", "--no-path", "--from"])
        .env("CATALY_RELEASE_KEY", key_hex())
        .arg(&i.signed)
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", text(&install));
    hub.root
        .join(format!("local/Cataly/versions/{V1}/cataly.exe"))
}

#[derive(Clone, Copy)]
enum WizardAction {
    StopAtInvite,
    StartAtSignIn,
    #[cfg(feature = "voice")]
    DeclineVoice,
    Apply(&'static str),
}

fn start_wizard(hub: &TestHub, runtime: &Path, action: WizardAction) -> std::process::Child {
    hub.sandboxed(runtime)
        .env("CATALY_RELEASE_KEY", key_hex())
        .env("PATH", "")
        .env("CATALY_SETUP_MODEL_LIST", "1")
        .arg("--internal-windows-onboarding")
        .args(matches!(action, WizardAction::StartAtSignIn).then_some("--start-at-sign-in"))
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

// Drive the same pipe protocol as the GUI, through the signed version that was just installed.
fn run_wizard(hub: &TestHub, runtime: &Path, action: WizardAction) -> Vec<String> {
    const VOICE_KEY: &str = "test-voice-key-must-not-be-logged";
    let stop_at_invite = matches!(action, WizardAction::StopAtInvite);
    let apply = matches!(action, WizardAction::Apply(_) | WizardAction::StartAtSignIn);
    let voice = match action {
        WizardAction::Apply(voice) => voice,
        WizardAction::StopAtInvite | WizardAction::StartAtSignIn => "",
        #[cfg(feature = "voice")]
        WizardAction::DeclineVoice => "OpenAI",
    };
    let mut child = start_wizard(hub, runtime, action);
    let mut input = child.stdin.take();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut error = child.stderr.take().unwrap();
    let (error_tx, error_rx) = std::sync::mpsc::sync_channel(1);
    let diagnostics = std::thread::spawn(move || {
        let mut text = String::new();
        error.read_to_string(&mut text).unwrap();
        let _ = error_tx.send(text);
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in output.lines() {
            let line = line.unwrap();
            let reply = if stop_at_invite && line.starts_with("\x1eL https://discord.com/oauth2/") {
                drop(input.take());
                None
            } else if line.starts_with("\x1eP Discord voice:") {
                Some(voice)
            } else if line.starts_with("\x1eP Voice channel") {
                Some("Lounge")
            } else if line.starts_with("\x1eP Daily call limit") {
                Some("12")
            } else if line.starts_with("\x1eP Daily spending limit") {
                Some("0.75")
            } else if line.starts_with("\x1eS ") && line.contains("voice API key") {
                Some(VOICE_KEY)
            } else if line.starts_with("\x1eS ") {
                Some(TEST_BOT_TOKEN)
            } else if line.starts_with("\x1eP Chat model:") {
                Some("1")
            } else if line.starts_with("\x1eP Apply these changes?") {
                Some(if apply { "yes" } else { "no" })
            } else {
                None
            };
            if tx.send(line).is_err() {
                break;
            }
            if let (Some(reply), Some(input)) = (reply, &mut input) {
                writeln!(input, "{reply}").unwrap();
                input.flush().unwrap();
            }
        }
    });
    let mut lines = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(if stop_at_invite { 18 } else { 55 });
    let timed_out = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => lines.push(line),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break true,
        }
    };
    let stderr = if timed_out {
        None
    } else {
        error_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    };
    if stderr.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        stderr.is_some(),
        "setup did not release its output pipes on exit:\n{}",
        lines.join("\n")
    );
    let stderr = stderr.unwrap();
    let status = child.wait().unwrap();
    diagnostics.join().unwrap();
    reader.join().unwrap();
    assert!(
        status.success() == apply,
        "{status}: {stderr}\n{}",
        lines.join("\n")
    );
    assert!(!stderr.contains(TEST_BOT_TOKEN));
    assert!(lines.iter().all(|line| !line.contains(TEST_BOT_TOKEN)));
    assert!(!stderr.contains(VOICE_KEY));
    assert!(lines.iter().all(|line| !line.contains(VOICE_KEY)));
    if stop_at_invite {
        assert!(stderr.contains("Discord setup was stopped."), "{stderr}");
    } else if !apply {
        assert!(stderr.contains("Settings were not applied."), "{stderr}");
    }
    lines
}

// Setup detaches the installed hub. Its lock is dropped before Windows unmaps
// the executable, so wait on the process itself before removing the installation.
fn stop_installed_hub(hub: &TestHub) {
    use winsafe::{HPROCESS, co};

    let status = hub.json(&["status", "--json"]);
    let pid = u32::try_from(status["pid"].as_u64().unwrap()).unwrap();
    let process = HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, pid).unwrap();
    hub.request_stop();
    assert_eq!(
        process.WaitForSingleObject(Some(30_000)).unwrap(),
        co::WAIT::OBJECT_0,
        "the installed hub did not exit after accepting its graceful stop"
    );
}

#[test]
fn native_onboarding_saves_the_token_starts_the_hub_and_confirms_the_real_panel() {
    const OPS: &str = "500000000000000011";
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named("500000000000000010", "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[slack]\nowner = \"U0123ABCD\"\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let first = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(first.iter().any(|line| line.starts_with("\x1eS ")));
    assert!(first.iter().any(|line| line.starts_with("\x1eP Apply")));
    assert!(
        first
            .iter()
            .any(|line| line.starts_with("\x1eN Chat unavailable: OMP was not found")),
        "{first:?}"
    );
    let posts = fake.bot_messages(OPS);
    let panel = posts
        .iter()
        .find(|post| post["components"].is_array())
        .unwrap();
    let url = format!(
        "\x1eD https://discord.com/channels/{GUILD}/{OPS}/{}",
        panel["id"].as_str().unwrap()
    );
    assert!(first.contains(&url), "{}", first.join("\n"));
    let mut saved = std::fs::read(hub.config_path()).unwrap();
    assert!(String::from_utf8_lossy(&saved).contains("owner = \"U0123ABCD\""));
    let comment = b"\n# Settings edited after the hub started\n";
    std::fs::OpenOptions::new()
        .append(true)
        .open(hub.config_path())
        .unwrap()
        .write_all(comment)
        .unwrap();
    saved.extend_from_slice(comment);
    let second = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(second.contains(&url), "{}", second.join("\n"));
    assert!(!second.iter().any(|line| line.starts_with("\x1eS ")));
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), saved);
    assert_eq!(fake.bot_messages(OPS).len(), posts.len());
    let status = hub.call("status", serde_json::json!({})).unwrap();
    assert_eq!(status["config_digest"], support::release::sha256(&saved));
    assert!(!hub.root.join("local/Cataly/service").exists());
    // The Run key is per account, not per test home. Exercise it only on the disposable
    // Windows runner, never in a developer's real sign-in settings.
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted") {
        verify_sign_in_recovery(&hub, &runtime);
    } else {
        stop_installed_hub(&hub);
    }
}

fn verify_sign_in_recovery(hub: &TestHub, runtime: &Path) {
    use winsafe::{HPROCESS, co};

    let lines = run_wizard(hub, runtime, WizardAction::StartAtSignIn);
    assert!(
        !lines.iter().any(|s| s.contains("not monitored")),
        "{lines:?}"
    );
    assert!(!hub.root.join("local/Cataly/service.lock").exists());
    assert!(
        lines
            .iter()
            .any(|s| s.contains("Cataly will start when you sign in")),
        "{lines:?}"
    );
    let pid = u32::try_from(hub.json(&["status", "--json"])["pid"].as_u64().unwrap()).unwrap();
    let process = HPROCESS::OpenProcess(
        co::PROCESS::QUERY_LIMITED_INFORMATION | co::PROCESS::TERMINATE | co::PROCESS::SYNCHRONIZE,
        false,
        pid,
    )
    .unwrap();
    let image = process
        .QueryFullProcessImageName(co::PROCESS_NAME::WIN32)
        .unwrap();
    assert_eq!(
        Path::new(&image).canonicalize().unwrap(),
        runtime.canonicalize().unwrap()
    );
    process.TerminateProcess(70).unwrap();
    assert_eq!(
        process.WaitForSingleObject(Some(10_000)).unwrap(),
        co::WAIT::OBJECT_0
    );
    hub.until(Duration::from_secs(30), || {
        let out = hub.cli(&["status", "--json"]);
        let latest: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        (out.status.success() && latest["pid"].as_u64()? != u64::from(pid)).then_some(())
    });
    let disabled = hub
        .sandboxed(runtime)
        .args(["setup", "--service", "off", "--yes"])
        .output()
        .unwrap();
    assert!(disabled.status.success(), "{}", text(&disabled));
    assert!(!hub.root.join("local/Cataly/service").exists());
    assert_eq!(hub.cli(&["status"]).status.code(), Some(3));
}

#[test]
#[cfg(feature = "voice")]
fn native_voice_setup_requires_opt_in_and_keeps_separate_provider_keys() {
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named("500000000000000010", "cataly", 0, GUILD);
    fake.named("500000000000000011", "cataly-ops", 0, GUILD);
    fake.named("500000000000000012", "Lounge", 2, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[update]\ncheck = false\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let config = || {
        let text = std::fs::read_to_string(hub.config_path()).unwrap();
        assert!(!text.contains("test-voice-key"));
        text.parse::<toml::Table>().unwrap()
    };
    run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(!config().contains_key("voice"));
    run_wizard(&hub, &runtime, WizardAction::DeclineVoice);
    assert!(!config().contains_key("voice"));
    let secrets = hub.config_path().parent().unwrap().join("secrets");
    assert!(!secrets.join("voice-key-openai").exists());
    for (choice, provider) in [("OpenAI", "openai"), ("Gemini", "gemini")] {
        let lines = run_wizard(&hub, &runtime, WizardAction::Apply(choice));
        let cost = lines
            .iter()
            .position(|l| l.contains("12 minutes and 0.75 USD a day"))
            .unwrap();
        let apply = lines
            .iter()
            .position(|l| l.starts_with("\x1eP Apply"))
            .unwrap();
        assert!(cost < apply);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("\x1eS ") && l.contains("voice API key"))
        );
        let voice = &config()["voice"];
        assert_eq!(voice["enabled"].as_bool(), Some(true));
        assert_eq!(voice["voice_channel"].as_str(), Some("500000000000000012"));
        assert_eq!(voice["text_channel"].as_str(), Some("500000000000000010"));
        assert_eq!(voice["daily_minutes"].as_integer(), Some(12));
        assert_eq!(voice["spending_cap_usd"].as_float(), Some(0.75));
        let key = Path::new(voice["key_file"].as_str().unwrap());
        assert!(key.ends_with(format!("voice-key-{provider}")));
        assert_eq!(
            std::fs::read_to_string(key).unwrap(),
            "test-voice-key-must-not-be-logged"
        );
    }
    let saved = config()["voice"].clone();
    assert_eq!(saved["provider"].as_str(), Some("gemini"));
    run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert_eq!(config()["voice"], saved);
    let lines = run_wizard(&hub, &runtime, WizardAction::Apply("Codex"));
    assert!(
        lines.iter().all(|l| {
            !l.contains("voice API key") && !l.starts_with("\x1eP Daily spending limit")
        })
    );
    let login = lines
        .iter()
        .position(|l| l.contains("codex login") && l.contains("12 minutes a day"))
        .unwrap();
    let apply = lines
        .iter()
        .position(|l| l.starts_with("\x1eP Apply"))
        .unwrap();
    assert!(login < apply);
    let subscription = &config()["voice"];
    assert_eq!(subscription["provider"].as_str(), Some("codex"));
    assert_eq!(subscription["daily_minutes"].as_integer(), Some(12));
    assert!(subscription.get("key_file").is_none());
    assert!(subscription.get("spending_cap_usd").is_none());
    let lines = run_wizard(&hub, &runtime, WizardAction::Apply("Gemini"));
    assert!(!lines.iter().any(|l| l.contains("voice API key")));
    assert_eq!(config()["voice"], saved);
    run_wizard(&hub, &runtime, WizardAction::Apply("Off"));
    assert_eq!(config()["voice"]["enabled"].as_bool(), Some(false));
    stop_installed_hub(&hub);
}

#[test]
fn native_onboarding_finds_stock_omp_outside_path_and_answers_in_the_home_channel() {
    use support::contract::{enabled, installed_omp};
    use support::discord::APP_OWNER;
    use support::model::{FakeModel, models_yml};

    const HOME: &str = "500000000000000010";
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named(HOME, "cataly", 0, GUILD);
    fake.named("500000000000000011", "cataly-ops", 0, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[update]\ncheck = false\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let model = FakeModel::start();
    let agent = hub.root.join("home/.omp/agent");
    std::fs::write(
        agent.join("models.yml"),
        models_yml(model.port, &["primary"]),
    )
    .unwrap();
    std::fs::write(agent.join("config.yml"), "startup:\n  setupWizard: false\n").unwrap();
    let dir = hub.root.join("local/omp");
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("omp.exe");
    std::fs::copy(installed_omp(), &exe).unwrap();
    let lines = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(lines.iter().any(|s| s == "1. fake/primary"), "{lines:?}");
    assert!(lines.iter().any(|s| s == "\x1eM fake/primary"), "{lines:?}");
    assert!(
        lines.iter().any(|s| s.starts_with("\x1eP Chat model:")),
        "{lines:?}"
    );
    let saved: toml::Table = std::fs::read_to_string(hub.config_path())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(Path::new(saved["omp"]["path"].as_str().unwrap()), exe);
    assert_eq!(saved["cataly"]["model"].as_str(), Some("fake/primary"));
    let wait = Duration::from_secs(60);
    hub.until(wait, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let id = 910_000_000_000_000_001;
    fake.say(FakeDiscord::message(HOME, id, APP_OWNER, "hello"));
    let id = id.to_string();
    fake.wait(wait, |f| {
        f.bot_messages(HOME)
            .iter()
            .any(|m| m["message_reference"]["message_id"] == id && m["content"] == "ok")
            .then_some(())
    });
    stop_installed_hub(&hub);
}

#[test]
fn closing_the_native_wizard_during_the_discord_invite_does_not_start_a_hub() {
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    let hub = TestHub::new(&format!("[discord]\napi_base = \"{}\"\n", fake.base()));
    let runtime = install_for_wizard(&hub);
    let output = run_wizard(&hub, &runtime, WizardAction::StopAtInvite);
    assert!(
        output
            .iter()
            .any(|line| line.starts_with("\x1eL https://discord.com/oauth2/"))
    );
    assert!(!output.iter().any(|line| line.starts_with("\x1eD ")));
    assert!(
        hub.try_request(r#"{"v":1,"id":1,"method":"status"}"#)
            .is_none()
    );
}

#[test]
#[cfg(debug_assertions)]
fn a_crash_between_activation_and_extension_publication_repairs_from_the_signed_version() {
    let i = Install::new();
    let interrupted = i
        .install()
        .env("CATALY_FAULT", "install-windows-current")
        .output()
        .unwrap();
    assert!(!interrupted.status.success());
    assert_eq!(
        std::fs::read(i.root().join("current")).unwrap(),
        V1.as_bytes()
    );
    assert!(i.facade().is_file());
    assert!(!i.bridge().exists(), "publication not yet reached");

    let inspected = i.installed(&["status", "--install", "--json"]);
    assert!(inspected.status.success(), "{}", text(&inspected));
    let installation: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(installation["current"]["version"], V1);
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    assert!(
        !i.dir.join("state/cataly").exists(),
        "install must not start the hub"
    );

    let report = i.installed(&["version", "--json"]);
    assert!(report.status.success(), "{}", text(&report));
    let version: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(version["version"], V1);
    assert_eq!(version["target"], "windows-x64");
}

#[test]
fn windows_bootstrap_refuses_altered_assets_and_uninstall_preserves_owner_files() {
    let i = Install::new();
    let asset = i.signed.join(format!("cataly-{V1}.ts"));
    std::fs::write(&asset, b"modified signed asset").unwrap();
    let rejected = i.install().output().unwrap();
    assert!(!rejected.status.success());
    assert!(
        text(&rejected).contains("does not match"),
        "{}",
        text(&rejected)
    );
    assert!(!i.facade().exists());
    assert!(!i.bridge().exists());

    std::fs::write(&asset, &i.extension).unwrap();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let config = i.dir.join("config/cataly/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, b"# my settings").unwrap();
    let state = i.dir.join("state/cataly/owner.txt");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, b"my state").unwrap();
    std::fs::write(i.bridge(), b"my replacement extension").unwrap();
    let removed = i.installed(&["uninstall"]);
    assert!(removed.status.success(), "{}", text(&removed));
    let local = i.dir.join("local");
    let pending = || {
        i.root().exists()
            || std::fs::read_dir(&local).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cataly-retired-")
            })
    };
    let until = Instant::now() + Duration::from_secs(10);
    while pending() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pending(),
        "uninstaller did not remove {}",
        i.root().display()
    );
    assert_eq!(std::fs::read(config).unwrap(), b"# my settings");
    assert_eq!(std::fs::read(state).unwrap(), b"my state");
    assert_eq!(
        std::fs::read(i.bridge()).unwrap(),
        b"my replacement extension"
    );
}
