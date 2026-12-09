//! `cataly setup` end to end against the fake Discord, a fake `gh`, a fake OMP and a fake service
//! manager, in a temporary home with `umask 0002`: the first run at a terminal (token typed hidden,
//! the Message Content intent switched on, the invite awaited, channels created, avatar and banner
//! set, config written, home backup and service set up), a second run that changes nothing, a
//! hand-set avatar that is kept until `--profile`, the scripted `--yes` path, and the stops that
//! need the owner.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use support::discord::{APP_OWNER, FakeDiscord, GUILD};
use support::{Step, TestHub};

const TOKEN: &str = "setup-token-not-real";
const LEAD: &str = "500000000000000010";
const OPS: &str = "500000000000000011";
const WORK: &str = "500000000000000013";
/// The status tags `#cataly-work` is made with, in the owner's default language.
const TAGS: [&str; 3] = ["진행", "확인 필요", "끝남"];
const MODEL: &str = "anthropic/claude-opus-5-5";
/// The installed binary of a sandbox that looks installed.
const INSTALLED: &[u8] = b"#!/bin/sh\n";
const RUN: Duration = Duration::from_secs(60);
const COMPONENTS_V2: u64 = 1 << 15;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A home where an earlier run under `umask 0002` left the config folder open to the group, the
/// config points at the fake Discord, and fake `omp`, `gh`, `systemctl` and `launchctl` come first
/// on PATH. With `installed`, Cataly looks installed from a release (the service needs that).
fn sandbox(installed: bool) -> (TestHub, FakeDiscord) {
    let fake = FakeDiscord::start();
    fake.set_token(TOKEN);
    let mut hub = TestHub::new("");
    let config_dir = hub.root.join("config/cataly");
    std::fs::remove_dir_all(&config_dir).unwrap();
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o775)).unwrap();
    hub.write_config(&format!(
        "# mine\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    hub.install_fake("omp");
    hub.install_fake("gh");
    hub.fixture(
        "omp",
        "model-roles.json",
        Some(
            &json!({ "key": "modelRoles", "value": { "default": format!("{MODEL}:high") } })
                .to_string(),
        ),
    );
    hub.fixture(
        "gh",
        "user.json",
        Some(&json!({ "login": "owner", "name": "Owner", "id": 7 }).to_string()),
    );
    for manager in ["systemctl", "launchctl"] {
        let path = hub.root.join("bin").join(manager);
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/manager.log\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if installed {
        let root = hub.root.join("home/.local/share/cataly");
        std::fs::create_dir_all(root.join("versions/0.1.0")).unwrap();
        std::fs::write(root.join("versions/0.1.0/cataly"), INSTALLED).unwrap();
        std::fs::create_dir_all(root.join("records")).unwrap();
        let record = json!({
            "version": "0.1.0",
            "commit": "c",
            "target": support::release::target(),
            "binary_sha256": support::release::sha256(INSTALLED),
            "extension_sha256": support::release::sha256(b""),
            "source": "test",
            "installed_ms": 0,
            "role": "current",
        });
        let file = root.join("records/0.1.0.json");
        std::fs::write(&file, record.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("versions/0.1.0", root.join("current")).unwrap();
    }
    let mut path = std::ffi::OsString::from(hub.root.join("bin"));
    path.push(":");
    path.push(support::path_without_omp());
    hub.env.push(("PATH".into(), path.into()));
    (hub, fake)
}

fn config_dir(hub: &TestHub) -> PathBuf {
    hub.root.join("config/cataly")
}

/// The names of the channels created; categories are counted by `categories`.
fn creates(fake: &FakeDiscord) -> Vec<String> {
    fake.calls("POST", "/guilds/")
        .into_iter()
        .filter(|s| s.body["type"] != 4)
        .map(|s| s.body["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The service definition and the manager's log.
fn service(hub: &TestHub) -> (String, String) {
    let unit = if cfg!(target_os = "macos") {
        hub.root
            .join("home/Library/LaunchAgents/dev.cataly.hub.plist")
    } else {
        hub.root.join("config/systemd/user/cataly.service")
    };
    (read(&unit), read(&hub.root.join("bin/manager.log")))
}

/// The service runs the runtime, the installed binary's copy at a path every version shares.
fn assert_runs_the_runtime(hub: &TestHub, unit: &str) {
    let runtime = hub.root.join("home/.local/share/cataly/runtime/cataly");
    assert!(unit.contains(&runtime.display().to_string()), "{unit}");
    assert_eq!(std::fs::read(&runtime).unwrap(), INSTALLED);
}

/// Runs `cataly setup` with `args` and `--json`: success, the report, stderr.
fn json_run(hub: &TestHub, args: &[&str]) -> (bool, Value, String) {
    let mut all = vec!["setup", "--json"];
    all.extend_from_slice(args);
    let out = hub.umask_command("0002", &all).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "token leaked"
    );
    let report = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (out.status.success(), report, stderr)
}

fn item<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["summary"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item"] == name)
        .unwrap()
}

#[test]
fn first_run_at_a_terminal_then_a_second_run_changes_nothing() {
    let (hub, fake) = sandbox(true);
    fake.set_app_flags(1 << 23);
    let steps: Vec<Step<'_>> = vec![
        (
            "Bot token (not shown):",
            Box::new(|| Some(format!("{TOKEN}\n"))),
        ),
        (
            "Add the bot to your server",
            Box::new(|| {
                fake.join(GUILD, "home");
                None
            }),
        ),
        (
            "Apply these changes? [Y/n]",
            Box::new(|| Some("y\n".into())),
        ),
    ];
    let (code, shown) = hub.pty(&["setup"], steps, RUN);
    assert_eq!(code, Some(0), "{shown}");
    assert!(!shown.contains(TOKEN), "the token is never shown:\n{shown}");
    assert!(
        shown.contains("Message Content intent: switched on"),
        "{shown}"
    );
    assert!(
        shown.contains("browser/computer use: on") && !shown.contains("needs your approval"),
        "eval is on by default, under the owner's own OMP approvals:\n{shown}"
    );
    assert_eq!(fake.app_flags(), (1 << 23) | (1 << 19));
    assert!(
        shown.contains("permissions=2252126234414160"),
        "the invite link:\n{shown}"
    );
    assert_eq!(creates(&fake), ["cataly", "cataly-ops", "cataly-work"]);
    // The work-session forum, with a tag for each status in the owner's language.
    assert_eq!(made_forum_tags(&fake), TAGS);

    // Owner-only folders and files whatever the umask; the loose config folder was tightened.
    let dir = config_dir(&hub);
    for d in [dir.clone(), dir.join("secrets"), hub.state()] {
        assert_eq!(mode(&d), 0o700, "{d:?}");
    }
    for f in [
        hub.config_path(),
        dir.join("secrets/discord-token"),
        dir.join("secrets/service.env"),
    ] {
        assert_eq!(mode(&f), 0o600, "{f:?}");
    }
    assert_eq!(read(&dir.join("secrets/discord-token")).trim(), TOKEN);

    let text = read(&hub.config_path());
    assert!(text.starts_with("# mine\n"), "{text}");
    let first_create = fake.calls("POST", "/guilds/")[0].path.clone();
    assert!(first_create.contains(GUILD), "{first_create}");
    for line in [
        format!("guild = \"{GUILD}\""),
        format!("owner = \"{APP_OWNER}\""),
        "remote_approvals = true".to_string(),
        "[destinations.cataly-ops]\nkind = \"discord\"".to_string(),
        format!("[cataly]\nmodel = \"{MODEL}\""),
        "[jobs.health]\nkind = \"health\"\ndestinations = [\"cataly-ops\"]".to_string(),
        "[jobs.home]\nkind = \"backup\"".to_string(),
        format!("path = \"{}\"", hub.root.join("bin/omp").display()),
    ] {
        assert!(text.contains(&line), "{line} missing:\n{text}");
    }
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");

    // The bot's avatar and banner are Cataly's, and so is the application's icon (the avatar).
    for field in ["avatar", "banner", "icon"] {
        let (_, data) = fake.image(field).unwrap();
        assert!(data.starts_with("data:image/jpeg;base64,/9j/"), "{field}");
    }
    assert_eq!(
        fake.image("icon").unwrap().1,
        fake.image("avatar").unwrap().1
    );
    // The home backup's private repository and the service.
    let gh = read(&hub.root.join("bin/gh-data/calls.log"));
    assert!(
        gh.contains("repo create owner/cataly-home --private"),
        "{gh}"
    );
    assert!(hub.state().join(".git").exists());
    let (unit, log) = service(&hub);
    assert_runs_the_runtime(&hub, &unit);
    if cfg!(target_os = "macos") {
        assert!(log.contains("bootstrap"), "{log}");
    } else {
        assert!(log.contains("--user enable --now cataly.service"), "{log}");
    }

    // A second run shows what is set and changes nothing: no question, no request that writes.
    let patches = fake.calls("PATCH", "/users/@me").len();
    let app_patches = fake.calls("PATCH", "/applications/@me").len();
    let (code, shown) = hub.pty(&["setup"], Vec::new(), RUN);
    assert_eq!(code, Some(0), "{shown}");
    assert!(shown.contains("nothing to change"), "{shown}");
    assert!(!shown.contains("Apply these changes"), "{shown}");
    assert_eq!(read(&hub.config_path()), text);
    assert_eq!(creates(&fake).len(), 3);
    assert_eq!(fake.calls("PATCH", "/users/@me").len(), patches);
    assert_eq!(fake.calls("PATCH", "/applications/@me").len(), app_patches);
    assert_eq!(service(&hub).1, log);
}

#[test]
fn a_hand_set_avatar_is_kept_until_profile_is_asked() {
    let (hub, fake) = sandbox(false);
    let secrets = config_dir(&hub).join("secrets");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(secrets.join("discord-token"), TOKEN).unwrap();
    std::fs::set_permissions(
        secrets.join("discord-token"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    let (ok, done, stderr) = json_run(&hub, &["--yes", "--backup", "off"]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    let first = fake.image("avatar").unwrap();

    assert!(
        read(&hub.config_path()).contains("[setup]\nbackup = false\n"),
        "the turned-off backup is remembered"
    );

    // The owner sets his own avatar and application icon: a plain run keeps them and Cataly's
    // banner, and does not offer the backup he turned off.
    fake.set_image("avatar", "mine");
    fake.set_image("icon", "my-icon");
    let (ok, again, stderr) = json_run(&hub, &["--yes"]);
    assert!(ok, "{stderr}");
    assert_eq!(again["action"], "keep", "{again}");
    let backup = item(&again, "backup");
    assert_eq!(backup["change"], false);
    assert!(
        backup["value"]
            .as_str()
            .unwrap()
            .contains("you turned it off"),
        "{backup}"
    );
    let profile = item(&again, "profile");
    assert_eq!(profile["change"], false);
    assert!(
        profile["value"]
            .as_str()
            .unwrap()
            .contains("avatar and icon: yours, kept"),
        "{profile}"
    );
    assert_eq!(fake.image("avatar").unwrap().0, "mine");
    assert_eq!(fake.image("icon").unwrap().0, "my-icon");
    assert_eq!(fake.calls("PATCH", "/users/@me").len(), 1);

    // `--profile` applies Cataly's images again, after the same one confirmation.
    let (ok, _, stderr) = json_run(&hub, &["--profile", "--yes", "--backup", "off"]);
    assert!(ok, "{stderr}");
    let (hash, data) = fake.image("avatar").unwrap();
    assert_ne!(hash, "mine");
    assert_eq!(data, first.1);
    let (icon, icon_data) = fake.image("icon").unwrap();
    assert_ne!(icon, "my-icon");
    assert_eq!(icon_data, first.1, "the icon is the avatar image");
}

#[test]
fn a_configured_ops_destination_is_kept() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    let alerts = "500000000000000012";
    hub.write_config(&format!(
        "[discord]\napi_base = \"{}\"\n\n[destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{alerts}\"\n",
        fake.base()
    ));
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(alerts, "alerts", 0, GUILD);
    let mut flags = script(&token);
    flags.push("--yes".into());
    let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
    let (ok, done, stderr) = json_run(&hub, &flags);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(creates(&fake), ["cataly-work"], "no #cataly-ops made");
    let text = read(&hub.config_path());
    assert!(text.contains(&format!("channel = \"{alerts}\"")), "{text}");
}

/// A config that watches `watched` (the first one the lead's channel, the home when there are
/// several) and names the `cataly-ops` destination `ops` by ID.
fn with_channels(hub: &TestHub, fake: &FakeDiscord, watched: &[&str], ops: &str) -> String {
    let list: Vec<String> = watched.iter().map(|c| format!("\"{c}\"")).collect();
    let home = if watched.len() > 1 {
        format!("home = \"{}\"\n", watched[0])
    } else {
        String::new()
    };
    let lines = format!("channels = [{}]\n{home}", list.join(", "));
    hub.write_config(&format!(
        "[discord]\napi_base = \"{}\"\nguild = \"{GUILD}\"\nowner = \"100000000000000001\"\n{lines}\n[destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{ops}\"\n",
        fake.base()
    ));
    fake.join(GUILD, "home");
    lines
}

/// The tag names of the forum setup created last.
fn made_forum_tags(fake: &FakeDiscord) -> Vec<String> {
    let forum = fake.calls("POST", "/guilds/").pop().unwrap().body;
    assert_eq!(forum["type"], 15);
    forum["available_tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn apply_flags(token: &Path) -> Vec<String> {
    let mut flags = script(token);
    flags.push("--yes".into());
    flags
}

/// #418: the channels the config names are kept by their IDs after the owner renamed them, the
/// work-session forum too (the watched forum with the status tags); setup makes no new channel and
/// leaves the config as it is.
#[test]
fn renamed_configured_channels_are_kept() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    let watched = with_channels(&hub, &fake, &[LEAD, WORK], OPS);
    fake.named(LEAD, "talk-with-the-lead", 0, GUILD);
    fake.named(OPS, "status", 0, GUILD);
    fake.forum(WORK, "sessions", &["In progress", "Needs you", "Done"]);
    let before = read(&hub.config_path());
    let (ok, done, stderr) = run_with(&hub, &apply_flags(&token), &[]);
    assert!(ok, "{stderr}");
    assert_eq!(creates(&fake), Vec::<String>::new(), "no channel made");
    assert_eq!(item(&done, "channels")["change"], false, "{done}");
    let found = done["discord"]["channels"].as_array().unwrap();
    assert!(
        found.len() == 3 && found.iter().all(|c| c["state"] == "configured"),
        "{done}"
    );
    let text = read(&hub.config_path());
    assert!(text.contains(&watched), "{text}");
    assert!(text.contains(&format!("channel = \"{OPS}\"")), "{text}");
    assert!(before.lines().all(|l| text.contains(l)), "{text}");
}

/// #418: a configured channel setup cannot read (outside the server's list, and Discord does not
/// answer for it) stops the run; nothing is made on a guess.
#[test]
fn an_unreadable_configured_channel_stops_setup() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    let thread = "500000000000000030";
    with_channels(&hub, &fake, &[thread], OPS);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.fail_reads(&format!("/channels/{thread}"), 500);
    let before = read(&hub.config_path());
    let (ok, report, stderr) = run_with(&hub, &apply_flags(&token), &[]);
    assert!(!ok);
    assert_eq!(report["discord"]["stage"], "channels", "{report}");
    assert!(stderr.contains(thread), "{stderr}");
    assert_eq!(creates(&fake), Vec::<String>::new(), "no channel made");
    assert_eq!(read(&hub.config_path()), before);
}

/// #418: only Discord's unknown channel makes a configured channel gone; setup says so, makes
/// the channel again and points the config at the new one.
#[test]
fn gone_configured_channels_are_made_again() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    with_channels(&hub, &fake, &[LEAD], OPS);
    for gone in [LEAD, OPS] {
        fake.fail_reads(&format!("/channels/{gone}"), 404);
    }
    let (ok, done, stderr) = run_with(&hub, &apply_flags(&token), &[]);
    assert!(ok, "{stderr}");
    assert_eq!(creates(&fake), ["cataly", "cataly-ops", "cataly-work"]);
    let found = done["discord"]["channels"].as_array().unwrap();
    let made: Vec<&str> = found.iter().map(|c| c["id"].as_str().unwrap()).collect();
    for (c, gone) in found.iter().zip([LEAD, OPS]) {
        assert_eq!(c["state"], "created", "{done}");
        assert_eq!(c["gone"], gone, "{done}");
    }
    let text = read(&hub.config_path());
    for line in [
        format!("channels = [\"{LEAD}\", \"{}\", \"{}\"]", made[0], made[2]),
        format!("home = \"{}\"", made[0]),
        format!("channel = \"{}\"", made[1]),
    ] {
        assert!(text.contains(&line), "{line} missing:\n{text}");
    }
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");
}

#[test]
fn a_service_turned_off_stays_off() {
    let (hub, fake) = sandbox(true);
    let secrets = config_dir(&hub).join("secrets");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(secrets.join("discord-token"), TOKEN).unwrap();
    std::fs::set_permissions(
        secrets.join("discord-token"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    let (ok, _, stderr) = json_run(&hub, &["--yes", "--backup", "off", "--service", "off"]);
    assert!(ok, "{stderr}");
    assert!(read(&hub.config_path()).contains("service = false"));

    // A plain re-run keeps it off: no unit, no call to the service manager.
    let (ok, again, stderr) = json_run(&hub, &["--yes"]);
    assert!(ok, "{stderr}");
    let service_item = item(&again, "service");
    assert_eq!(service_item["change"], false, "{again}");
    assert!(
        service_item["value"]
            .as_str()
            .unwrap()
            .contains("you turned it off"),
        "{service_item}"
    );
    assert_eq!(service(&hub), (String::new(), String::new()));

    // `--service on` turns it on again; `service disable` removes it without recording an off.
    let (ok, _, stderr) = json_run(&hub, &["--yes", "--service", "on"]);
    assert!(ok, "{stderr}");
    assert!(service(&hub).0.contains("cataly"));
    assert!(read(&hub.config_path()).contains("service = true"));
    let off = hub.cli(&["service", "disable"]);
    assert!(off.status.success(), "{off:?}");
    assert_eq!(service(&hub).0, "");
    assert!(read(&hub.config_path()).contains("service = true"));
}

#[test]
fn a_script_sets_up_with_yes_and_flags() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let owner = "100000000000000001";
    let flags = [
        "--discord-token-file",
        token.to_str().unwrap(),
        "--owner",
        owner,
        "--model",
        "openai-codex/gpt-5",
        "--approvals",
        "off",
        "--backup",
        "off",
        "--service",
        "off",
    ];
    // Without --yes a script gets the report and nothing changes.
    let before = read(&hub.config_path());
    let (ok, preview, stderr) = json_run(&hub, &flags);
    assert!(ok, "{stderr}");
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["action"], "update");
    assert_eq!(item(&preview, "channels")["change"], true);
    assert_eq!(read(&hub.config_path()), before);
    assert_eq!(creates(&fake), Vec::<String>::new());

    // --expect guards a scripted edit of the file the preview saw.
    let mut apply = flags.to_vec();
    apply.extend(["--yes", "--expect", "0000"]);
    let (ok, _, stderr) = json_run(&hub, &apply);
    assert!(
        !ok && stderr.contains("changed since its preview"),
        "{stderr}"
    );
    let digest = preview["before"].as_str().unwrap().to_string();
    let mut apply = flags.to_vec();
    apply.extend(["--yes", "--expect", &digest]);
    let (ok, done, stderr) = json_run(&hub, &apply);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(
        creates(&fake),
        ["cataly-ops", "cataly-work"],
        "only the missing channels"
    );
    let work = done["discord"]["channels"][2]["id"].as_str().unwrap();
    let text = read(&hub.config_path());
    for line in [
        format!("owner = \"{owner}\""),
        format!("channels = [\"{LEAD}\", \"{work}\"]"),
        format!("home = \"{LEAD}\""),
        "remote_approvals = false".to_string(),
        "model = \"openai-codex/gpt-5\"".to_string(),
    ] {
        assert!(text.contains(&line), "{line} missing:\n{text}");
    }
    assert!(!text.contains("[jobs.home]"), "{text}");
    assert_eq!(service(&hub).0, "");
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");

    // Run again with the same flags: nothing changes.
    let (ok, again, stderr) = json_run(&hub, &flags);
    assert!(ok, "{stderr}");
    assert_eq!(again["action"], "keep", "{again}");
    assert!(
        again["summary"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["change"] == false),
        "{again}"
    );
}

#[test]
fn setup_preview_reports_jobs_blocked_by_occupied_names() {
    use std::fmt::Write as _;

    let base = "[cataly]\nmodel = \"fake/model\"\n[telegram]\nowner = 7\n\
                [setup]\nservice = false\nbackup = false\n";
    let hub = TestHub::new(base);
    for (names, expected, change) in [
        (
            &["health"][..],
            "health not added: name health is used by a cron job; pressure with its defaults",
            true,
        ),
        (
            &["pressure"][..],
            "health with its defaults; pressure not added: name pressure is used by a cron job",
            true,
        ),
        (
            &["health", "pressure"][..],
            "health not added: name health is used by a cron job; \
             pressure not added: name pressure is used by a cron job",
            false,
        ),
        (&[][..], "health, pressure with their defaults", true),
    ] {
        let mut text = base.to_string();
        for name in names {
            writeln!(
                text,
                "\n[jobs.{name}]\nkind = \"cron\"\ncron = \"0 3 * * *\"\nzone = \"UTC\"\n\
                 argv = [\"/bin/true\"]\ncwd = \"/\""
            )
            .unwrap();
        }
        // Write exactly these jobs, without the default pressure fixture that would mask a collision.
        std::fs::write(hub.config_path(), &text).unwrap();
        let (ok, preview, stderr) = json_run(&hub, &[]);
        assert!(ok, "{stderr}\n{preview}");
        assert_eq!(preview["valid"], true);
        assert_eq!(preview["applied"], false);
        assert_eq!(item(&preview, "jobs")["value"], expected);
        assert_eq!(item(&preview, "jobs")["change"], change);
        assert_eq!(read(&hub.config_path()), text);
    }
}

#[test]
fn telegram_and_slack_only_setup_rejects_discord_flags() {
    for (config, owner_flag) in [
        ("[telegram]\nowner = 7\n", ["--telegram-owner", "7"]),
        (
            "[slack]\nowner = \"U0123ABCD\"\n",
            ["--slack-owner", "U0123ABCD"],
        ),
    ] {
        for existing in [true, false] {
            let hub = TestHub::new(if existing { config } else { "" });
            let dir = config_dir(&hub);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
            let before = read(&hub.config_path());
            let mut base = vec![
                "--yes",
                "--model",
                "fake/new",
                "--backup",
                "off",
                "--service",
                "off",
            ];
            if !existing {
                base.extend(owner_flag);
            }

            for flags in [
                &["--approvals", "on"][..],
                &["--approvals", "off"],
                &["--profile"],
            ] {
                let mut args = vec!["setup", "--json"];
                args.extend_from_slice(&base);
                args.extend_from_slice(flags);
                let out = hub.cli(&args);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(2), "{stderr}");
                assert!(
                    stderr.contains(flags[0]) && stderr.contains("requires Discord"),
                    "{stderr}"
                );
                assert!(stderr.contains("--discord-token-file"), "{stderr}");
                assert_eq!(read(&hub.config_path()), before);
                assert_eq!(mode(&dir), 0o775);
                assert!(!dir.join("secrets").exists());
                assert!(!hub.state().exists());
            }

            let (ok, done, stderr) = json_run(&hub, &base);
            assert!(ok, "{stderr}");
            assert_eq!(done["applied"], true, "{done}");
            assert!(done["discord"].is_null(), "{done}");
            let text = read(&hub.config_path());
            assert!(text.contains("model = \"fake/new\""), "{text}");
            assert!(!text.contains("[discord]"), "{text}");
        }
    }
}

#[test]
fn setup_flags_update_an_existing_lead_section() {
    let hub = TestHub::new(
        "# keep this\n[lead] # existing chat settings\nmodel = \"fake/old\"\ncwd = \"/srv/old\"\n\
         [telegram]\nowner = 7\n",
    );
    let (ok, report, stderr) = json_run(
        &hub,
        &[
            "--yes",
            "--model",
            "fake/new",
            "--cwd",
            "/srv/new",
            "--service",
            "off",
            "--backup",
            "off",
        ],
    );
    assert!(ok, "{stderr}\n{report}");
    assert_eq!(report["applied"], true);
    let sources = report["sources"].as_array().unwrap();
    for (setting, value) in [("cataly.model", "fake/new"), ("cataly.cwd", "/srv/new")] {
        assert!(
            sources.iter().any(|s| {
                s["setting"] == setting
                    && s["value"] == value
                    && s["source"].as_str().unwrap().starts_with("this file")
            }),
            "{sources:?}"
        );
    }
    let text = read(&hub.config_path());
    assert!(
        text.contains("# keep this\n[lead] # existing chat settings"),
        "{text}"
    );
    assert!(!text.contains("[cataly]"), "{text}");
    assert!(hub.cli(&["config", "check"]).status.success());
}

#[test]
fn steps_that_need_the_owner_stop_a_script() {
    let (hub, fake) = sandbox(false);
    let (ok, report, stderr) = json_run(&hub, &["--yes"]);
    assert!(!ok);
    assert_eq!(report["discord"]["stage"], "token");
    assert!(stderr.contains("Developer Portal"), "{stderr}");
    assert!(fake.seen().is_empty(), "no token, no request");

    let token = hub.private_file("discord-token", TOKEN);
    let file = ["--discord-token-file", token.to_str().unwrap(), "--yes"];
    let (ok, report, stderr) = json_run(&hub, &file);
    assert!(!ok);
    assert_eq!(report["discord"]["stage"], "guild");
    assert!(stderr.contains("no server yet"), "{stderr}");

    fake.join(GUILD, "home");
    fake.join("500000000000000099", "work");
    let (ok, report, stderr) = json_run(&hub, &file);
    assert!(!ok);
    assert_eq!(report["discord"]["stage"], "guild");
    assert!(stderr.contains("--guild"), "{stderr}");
    assert_eq!(creates(&fake), Vec::<String>::new());
}

/// The flags of a scripted run that settles Discord and leaves the backup and service alone.
fn script(token: &Path) -> Vec<String> {
    [
        "--discord-token-file",
        token.to_str().unwrap(),
        "--owner",
        "100000000000000001",
        "--backup",
        "off",
        "--service",
        "off",
    ]
    .map(str::to_string)
    .to_vec()
}

fn run_with(hub: &TestHub, base: &[String], more: &[&str]) -> (bool, Value, String) {
    let mut args: Vec<&str> = base.iter().map(String::as_str).collect();
    args.extend_from_slice(more);
    json_run(hub, &args)
}

#[cfg(feature = "voice")]
/// Saves the voice key where setup looks for it, owner-only.
fn voice_key(hub: &TestHub) -> PathBuf {
    let secrets = config_dir(hub).join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    let key = secrets.join("voice-key");
    std::fs::write(&key, "voice-key-not-real").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    key
}

#[cfg(feature = "voice")]
fn config_warnings(hub: &TestHub) -> Value {
    let check = hub.cli(&["config", "check", "--json"]);
    assert!(check.status.success(), "{check:?}");
    let report: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(report["valid"], true);
    report["warnings"].clone()
}

#[cfg(feature = "voice")]
#[test]
fn first_discord_setup_enables_voice_only_when_the_key_is_ready() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let base = script(&token);

    let (ok, preview, stderr) = run_with(&hub, &base, &[]);
    assert!(ok, "{stderr}");
    assert!(
        item(&preview, "voice")["value"]
            .as_str()
            .unwrap()
            .contains("not enabled")
    );

    // No key file: the run stops before it enables anything or creates a channel.
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice", "on", "--yes"]);
    assert!(!ok);
    assert!(stderr.contains("secrets/voice-key"), "{stderr}");
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(!read(&hub.config_path()).contains("[voice]"));
    assert_eq!(creates(&fake), Vec::<String>::new());

    // With the key and no voice channel, a `Cataly` voice channel is created.
    let key = voice_key(&hub);
    let (ok, done, stderr) = run_with(&hub, &base, &["--yes"]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    let cost = item(&done, "voice cost")["value"].as_str().unwrap();
    assert!(cost.contains("cost money on your OpenAI key"), "{cost}");
    assert!(cost.contains("30 minutes and 3.0 USD a day"), "{cost}");
    assert_eq!(creates(&fake), ["cataly-ops", "cataly-work", "Cataly"]);
    let made = fake.calls("POST", "/guilds/");
    assert_eq!(
        made.iter()
            .map(|p| p.body["type"].clone())
            .collect::<Vec<_>>(),
        [4, 0, 15, 2],
        "the category, #cataly-ops, #cataly-work, then the voice channel"
    );
    let text = read(&hub.config_path());
    for line in [
        "enabled = true",
        &format!("text_channel = \"{LEAD}\""),
        "speech_model = \"gpt-live-1\"",
        "backend_model = \"gpt-5.6-luna\"",
        "summary_model = \"gpt-6-luna\"",
        "voice = \"marin\"",
        "backend_prices = { input = 0.25, cached_input = 0.025, cache_write = 0.3, output = 2.0 }",
        "search_price = 0.01",
        "speech_price_per_minute = 0.06",
        "daily_minutes = 30",
        "spending_cap_usd = 3.0",
        &format!("key_file = \"{}\"", key.display()),
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
    assert!(
        text.contains("voice_channel = \"") && text.contains("zone = \""),
        "{text}"
    );
    assert_eq!(config_warnings(&hub), json!([]), "voice would start");

    // Again: nothing changes.
    let (ok, again, stderr) = run_with(&hub, &base, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(again["action"], "keep", "{again}");
}

#[cfg(feature = "voice")]
#[test]
fn first_discord_setup_with_tuning_and_no_default_key_finishes_text_setup() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let base = script(&token);
    let missing = config_dir(&hub).join("missing-key");

    // Invalid tuning and explicitly requested keys or enablement remain errors.
    for (flags, expected) in [
        (
            &["--voice-provider", "bard"][..],
            "expected openai or gemini",
        ),
        (&["--voice-daily-minutes", "0"][..], "expected 1-1440"),
        (&["--voice-cap-usd", "NaN"][..], "expected USD above 0"),
        (
            &["--voice-channel", "500000000000000099"][..],
            "has no voice channel",
        ),
        (
            &["--voice-key-file", missing.to_str().unwrap()][..],
            "missing-key",
        ),
        (
            &["--voice", "on", "--voice-provider", "gemini"][..],
            "Gemini API key",
        ),
    ] {
        let mut flags = flags.to_vec();
        flags.push("--yes");
        let (ok, _, stderr) = run_with(&hub, &base, &flags);
        assert!(!ok, "{flags:?}: {stderr}");
        assert!(stderr.contains(expected), "{flags:?}: {stderr}");
        assert!(!read(&hub.config_path()).contains("[voice]"));
        assert_eq!(creates(&fake), Vec::<String>::new());
    }

    // A key path already named in the file is not the missing default, either.
    let original = read(&hub.config_path());
    hub.write_config(&format!(
        "{original}\n[voice]\nkey_file = \"{}\"\n",
        missing.display()
    ));
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice-provider", "gemini", "--yes"]);
    assert!(!ok);
    assert!(stderr.contains("missing-key"), "{stderr}");
    assert_eq!(creates(&fake), Vec::<String>::new());
    hub.write_config(&original);

    let (ok, done, stderr) = run_with(
        &hub,
        &base,
        &[
            "--voice-provider",
            "gemini",
            "--voice-daily-minutes",
            "15",
            "--yes",
        ],
    );
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    let voice = item(&done, "voice")["value"].as_str().unwrap();
    assert!(
        voice.starts_with("not enabled")
            && voice.contains("Gemini key in secrets/voice-key")
            && voice.contains("chmod 600")
            && voice.contains("cataly setup --voice on --voice-provider gemini")
            && voice.contains("repeat your other voice options")
            && voice.contains("text chat is ready"),
        "{voice}"
    );
    let text = read(&hub.config_path());
    let file: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(file["discord"]["home"].as_str(), Some(LEAD));
    assert!(!file.contains_key("voice"), "{text}");
    assert_eq!(creates(&fake), ["cataly-ops", "cataly-work"]);

    // Once Discord is established and voice is off, tuning alone still requires --voice on.
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice-provider", "gemini"]);
    assert!(!ok);
    assert!(stderr.contains("voice is off; add --voice on"), "{stderr}");
}

#[cfg(feature = "voice")]
#[test]
fn first_discord_setup_keeps_an_explicit_voice_opt_out() {
    let (hub, fake) = sandbox(false);
    fake.join(GUILD, "home");
    voice_key(&hub);
    let token = hub.private_file("discord-token", TOKEN);
    let base = script(&token);
    for flags in [&["--voice", "off", "--yes"][..], &["--yes"][..]] {
        let (ok, _, stderr) = run_with(&hub, &base, flags);
        assert!(ok, "{stderr}");
        let file: toml::Table = toml::from_str(&read(&hub.config_path())).unwrap();
        assert_eq!(file["voice"]["enabled"].as_bool(), Some(false));
    }
    assert!(!creates(&fake).iter().any(|name| name == "Cataly"));
}

#[cfg(feature = "voice")]
#[test]
fn voice_on_keeps_the_keys_already_set() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let general = "500000000000000020";
    fake.named(general, "General", 2, GUILD);
    fake.named("500000000000000021", "Music", 2, GUILD);
    voice_key(&hub);
    let mut text = read(&hub.config_path());
    text.push_str("\n# my voice\n[voice]\nvoice = \"cedar\"\ndaily_minutes = 10\n");
    hub.write_config(&text);
    let base = script(&token);
    let (ok, done, stderr) = run_with(
        &hub,
        &base,
        &["--voice", "on", "--voice-cap-usd", "5", "--yes"],
    );
    assert!(ok, "{stderr}");
    assert_eq!(
        creates(&fake),
        ["cataly-ops", "cataly-work"],
        "General is the voice channel"
    );
    let cost = item(&done, "voice cost")["value"].as_str().unwrap();
    assert!(cost.contains("10 minutes and 5.0 USD a day"), "{cost}");
    let text = read(&hub.config_path());
    for line in [
        "# my voice",
        "voice = \"cedar\"",
        "daily_minutes = 10",
        "spending_cap_usd = 5.0",
        &format!("voice_channel = \"{general}\""),
        "enabled = true",
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
    assert!(
        !text.contains("marin") && !text.contains("daily_minutes = 30"),
        "{text}"
    );
    assert_eq!(config_warnings(&hub), json!([]));
}

/// `--voice on` after the ops panel's channel picker rewrote `[discord]` through the same writer
/// (another watched channel as home): setup keeps the picked lines, takes the call's text channel
/// from the home the picker chose and writes the file owner-only.
#[cfg(feature = "voice")]
#[test]
fn voice_on_follows_the_home_the_channel_picker_wrote() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    let other = "500000000000000012";
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(other, "work", 0, GUILD);
    fake.named("500000000000000020", "General", 2, GUILD);
    fake.forum(WORK, "cataly-work", &TAGS);
    voice_key(&hub);
    let picked = format!("channels = [\"{other}\", \"{LEAD}\", \"{WORK}\"]\nhome = \"{other}\"\n");
    let known = format!("guild = \"{GUILD}\"\nowner = \"100000000000000001\"\n{picked}");
    let text = read(&hub.config_path()).replacen("[discord]\n", &format!("[discord]\n{known}"), 1);
    hub.write_config(&text);
    let (ok, _, stderr) = run_with(&hub, &script(&token), &["--voice", "on", "--yes"]);
    assert!(ok, "{stderr}");
    let text = read(&hub.config_path());
    assert!(text.contains(&picked), "the picked lines stay:\n{text}");
    assert!(
        text.contains(&format!("text_channel = \"{other}\"")),
        "{text}"
    );
    assert!(text.contains("enabled = true"), "{text}");
    let mode = std::fs::metadata(hub.config_path())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(config_warnings(&hub), json!([]));
}

/// `--voice-provider gemini` fills in Gemini's starting values; naming `openai` later moves the
/// models, voice and prices back and drops what only Gemini takes, keeping the caps.
#[cfg(feature = "voice")]
#[test]
fn voice_provider_gemini_and_back() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named("500000000000000020", "General", 2, GUILD);
    voice_key(&hub);
    let base = script(&token);

    let (ok, _, stderr) = run_with(&hub, &base, &["--voice", "on", "--voice-provider", "bard"]);
    assert!(!ok);
    assert!(stderr.contains("expected openai or gemini"), "{stderr}");

    let (ok, done, stderr) = run_with(
        &hub,
        &base,
        &[
            "--voice",
            "on",
            "--voice-provider",
            "gemini",
            "--voice-cap-usd",
            "5",
            "--yes",
        ],
    );
    assert!(ok, "{stderr}");
    let voice = item(&done, "voice")["value"].as_str().unwrap();
    assert!(
        voice.contains("gemini, models gemini-4-live / gemini-3.5-flash-lite, voice Kore"),
        "{voice}"
    );
    let cost = item(&done, "voice cost")["value"].as_str().unwrap();
    assert!(cost.contains("cost money on your Gemini key"), "{cost}");
    let text = read(&hub.config_path());
    for line in [
        "provider = \"gemini\"",
        "speech_model = \"gemini-4-live\"",
        "summary_model = \"gemini-3.5-flash-lite\"",
        "voice = \"Kore\"",
        "live_prices = { text_input = 0.75, audio_input = 3.0, text_output = 4.5, audio_output = 12.0 }",
        "summary_prices = { input = 0.3, cached_input = 0.3, cache_write = 0.3, output = 2.5 }",
        "search_price = 0.014",
        "spending_cap_usd = 5.0",
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
    for key in ["backend_model", "backend_prices", "speech_price_per_minute"] {
        assert!(!text.contains(key), "{key} is OpenAI's:\n{text}");
    }
    assert_eq!(config_warnings(&hub), json!([]), "Gemini voice would start");

    // Switch from a hand-edited, but equivalent, config with quoted TOML keys.
    let text = text
        .replace("[voice]", "[\"voice\"] # custom voice section")
        .replace("live_prices =", "'live_prices' =")
        .replace("spending_cap_usd = 5.0", "'spending_cap_usd' = 5.0 # cap");
    hub.write_config(&text);
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice-provider", "openai", "--yes"]);
    assert!(ok, "{stderr}");
    let text = read(&hub.config_path());
    for line in [
        "provider = \"openai\"",
        "speech_model = \"gpt-live-1\"",
        "backend_model = \"gpt-5.6-luna\"",
        "voice = \"marin\"",
        "speech_price_per_minute = 0.06",
        "'spending_cap_usd' = 5.0 # cap",
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
    assert!(!text.contains("live_prices"), "{text}");
    assert!(
        text.contains("[\"voice\"] # custom voice section"),
        "{text}"
    );
    assert_eq!(config_warnings(&hub), json!([]), "OpenAI voice would start");
}

#[test]
fn voice_off_keeps_the_other_keys() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let mut text = read(&hub.config_path());
    text.push_str(
        "\n[voice]\nenabled = true\nvoice_channel = \"500000000000000020\"\nvoice = \"cedar\"\n",
    );
    hub.write_config(&text);
    let (ok, done, stderr) = run_with(&hub, &script(&token), &["--voice", "off", "--yes"]);
    assert!(ok, "{stderr}");
    assert_eq!(item(&done, "voice")["change"], true);
    let text = read(&hub.config_path());
    for line in [
        "enabled = false",
        "voice_channel = \"500000000000000020\"",
        "voice = \"cedar\"",
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
    assert!(!text.contains("enabled = true"), "{text}");
    assert_eq!(creates(&fake), ["cataly-ops", "cataly-work"]);
}

#[cfg(feature = "voice")]
#[test]
fn voice_on_stops_when_the_bot_cannot_join() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    let general = "500000000000000020";
    fake.named(general, "General", 2, GUILD);
    voice_key(&hub);
    let base = script(&token);
    let enabled = |hub: &TestHub| read(&hub.config_path()).contains("[voice]");

    // The channel denies @everyone Connect: setup names the overwrite and enables nothing.
    fake.overwrites(
        general,
        json!([{ "id": GUILD, "type": 0, "allow": "0", "deny": (1u64 << 20).to_string() }]),
    );
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice", "on", "--yes"]);
    assert!(!ok);
    assert!(
        stderr.contains("denies the bot Connect") && stderr.contains("overwrite for @everyone"),
        "{stderr}"
    );
    assert!(!enabled(&hub));

    // The bot's roles lack Speak server-wide: a fresh invite link with the voice permissions.
    fake.overwrites(general, json!([]));
    fake.everyone_permissions((1 << 10) | (1 << 11) | (1 << 20));
    let (ok, _, stderr) = run_with(&hub, &base, &["--voice", "on", "--yes"]);
    assert!(!ok);
    assert!(
        stderr.contains("lacks Speak") && stderr.contains("permissions=2252126234414160"),
        "{stderr}"
    );
    assert!(!enabled(&hub));
    assert_eq!(creates(&fake), Vec::<String>::new());
}

/// A first Discord setup turns voice on by itself only when it can: a key file open to others or a
/// voice channel the bot may not join is shown, and the text setup still applies.
#[cfg(feature = "voice")]
#[test]
fn first_discord_setup_goes_on_without_voice_when_voice_cannot_start() {
    for loose_key in [true, false] {
        let (hub, fake) = sandbox(false);
        let token = hub.private_file("discord-token", TOKEN);
        fake.join(GUILD, "home");
        fake.named(LEAD, "cataly", 0, GUILD);
        let key = voice_key(&hub);
        if loose_key {
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        } else {
            let general = "500000000000000020";
            fake.named(general, "General", 2, GUILD);
            fake.overwrites(
                general,
                json!([{ "id": GUILD, "type": 0, "allow": "0", "deny": (1u64 << 20).to_string() }]),
            );
        }
        let (ok, done, stderr) = run_with(&hub, &script(&token), &["--yes"]);
        assert!(ok, "{stderr}");
        assert_eq!(done["applied"], true, "{done}");
        let voice = item(&done, "voice")["value"].as_str().unwrap().to_string();
        let why = if loose_key {
            "open to others"
        } else {
            "denies the bot Connect"
        };
        assert!(
            voice.starts_with("not enabled") && voice.contains(why),
            "{voice}"
        );
        let text = read(&hub.config_path());
        assert!(!text.contains("[voice]"), "{text}");
        assert!(text.contains("[discord]"), "{text}");
        assert!(!creates(&fake).iter().any(|name| name == "Cataly"));
    }
}

const CATEGORY_ID: &str = "500000000000000020";

/// The categories (channel type 4) created.
fn categories(fake: &FakeDiscord) -> Vec<Value> {
    fake.calls("POST", "/guilds/")
        .into_iter()
        .filter(|s| s.body["type"] == 4)
        .map(|s| s.body)
        .collect()
}

/// A server the bot joined, the token saved, and the flags of a scripted run that applies.
fn scripted() -> (TestHub, FakeDiscord, Vec<String>) {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    let flags = apply_flags(&token);
    (hub, fake, flags)
}

#[test]
fn a_fresh_server_gets_one_category_holding_the_new_channels() {
    let (hub, fake, flags) = scripted();
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(categories(&fake).len(), 1);
    assert_eq!(categories(&fake)[0]["name"], "Cataly");
    assert_eq!(creates(&fake), ["cataly", "cataly-ops", "cataly-work"]);
    assert_eq!(done["discord"]["category"]["state"], "created", "{done}");
    let category = done["discord"]["category"]["id"].as_str().unwrap();
    let posts = fake.calls("POST", "/guilds/");
    assert_eq!(posts[0].body["type"], 4, "the category comes first");
    for post in &posts[1..] {
        assert_eq!(post.body["parent_id"], category, "{:?}", post.body);
    }
    assert!(fake.calls("PATCH", "/channels/").is_empty());
}

#[test]
fn a_second_run_makes_no_second_category_and_no_second_channel() {
    let (hub, fake, flags) = scripted();
    let (ok, _, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(fake.calls("POST", "/guilds/").len(), 4);
    let (ok, again, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(again["action"], "keep", "{again}");
    assert_eq!(fake.calls("POST", "/guilds/").len(), 4);
    assert_eq!(again["discord"]["category"]["state"], "existing", "{again}");
    assert!(fake.calls("PATCH", "/channels/").is_empty());
}

/// A category the owner made himself is reused whatever its letter case.
#[test]
fn an_existing_category_is_reused() {
    let (hub, fake, flags) = scripted();
    fake.named(CATEGORY_ID, "CATALY", 4, GUILD);
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert!(categories(&fake).is_empty(), "no second category");
    assert_eq!(done["discord"]["category"]["state"], "existing", "{done}");
    let posts = fake.calls("POST", "/guilds/");
    assert_eq!(posts.len(), 3);
    for post in &posts {
        assert_eq!(post.body["parent_id"], CATEGORY_ID, "{:?}", post.body);
    }
}

#[test]
fn two_categories_with_the_name_stop_before_anything_is_made() {
    let (hub, fake, flags) = scripted();
    fake.named(CATEGORY_ID, "Cataly", 4, GUILD);
    fake.named("500000000000000021", "cataly", 4, GUILD);
    let (ok, _, stderr) = run_with(&hub, &flags, &[]);
    assert!(!ok);
    assert!(stderr.contains("2 categories are named Cataly"), "{stderr}");
    assert!(fake.calls("POST", "/guilds/").is_empty());
}

/// Channels that already exist stay where they are, in or out of a category: setup moves nothing
/// and, with nothing to create, makes no category either.
#[test]
fn existing_channels_are_never_moved_and_need_no_category() {
    let (hub, fake, flags) = scripted();
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.forum(WORK, "cataly-work", &TAGS);
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert!(fake.calls("POST", "/guilds/").is_empty());
    assert!(fake.calls("PATCH", "/channels/").is_empty());
    assert!(done["discord"]["category"].is_null(), "{done}");
}

/// One channel is missing: only it is made, inside a new category; the existing one stays at the
/// root.
#[test]
fn a_missing_channel_goes_in_the_category_and_the_existing_one_stays() {
    let (hub, fake, flags) = scripted();
    fake.named(LEAD, "cataly", 0, GUILD);
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(creates(&fake), ["cataly-ops", "cataly-work"]);
    let category = done["discord"]["category"]["id"].as_str().unwrap();
    assert_eq!(
        fake.calls("POST", "/guilds/")[1].body["parent_id"],
        category
    );
    assert!(fake.calls("PATCH", "/channels/").is_empty());
}

/// The owner renamed the category and deleted one of its channels: setup makes that channel again
/// beside the one still there, in the renamed category, and neither adds a `Cataly` category nor
/// renames his.
#[test]
fn a_channel_made_again_goes_in_the_category_the_owner_renamed() {
    let (hub, fake, flags) = scripted();
    let (ok, first, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    let category = first["discord"]["category"]["id"].as_str().unwrap();
    let ops = first["discord"]["channels"][1]["id"].as_str().unwrap();
    fake.named(category, "Team", 4, GUILD);
    fake.delete_channel(ops);
    let before = fake.calls("POST", "/guilds/").len();
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    let posts = fake.calls("POST", "/guilds/").split_off(before);
    assert_eq!(posts.len(), 1, "only #cataly-ops, no category: {posts:?}");
    assert_eq!(posts[0].body["name"], "cataly-ops");
    assert_eq!(posts[0].body["parent_id"], category);
    assert_eq!(done["discord"]["category"]["name"], "Team", "{done}");
    assert_eq!(done["discord"]["category"]["state"], "existing", "{done}");
    let said = item(&done, "channels")["value"].as_str().unwrap();
    assert!(said.contains("new ones go in the Team category"), "{said}");
    assert!(fake.calls("PATCH", "/channels/").is_empty());
    let made = done["discord"]["channels"][1]["id"].as_str().unwrap();
    let text = read(&hub.config_path());
    assert!(text.contains(&format!("channel = \"{made}\"")), "{text}");
}

/// The renamed category takes the bot's Manage Channels: the channel cannot be made there, and
/// setup stops naming that category instead of making a `Cataly` one beside it.
#[test]
fn a_renamed_category_closed_to_the_bot_stops_setup_without_a_second_one() {
    let (hub, fake, flags) = scripted();
    let (ok, first, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    let category = first["discord"]["category"]["id"].as_str().unwrap();
    let ops = first["discord"]["channels"][1]["id"].as_str().unwrap();
    fake.named(category, "Team", 4, GUILD);
    fake.deny(category, 50013);
    fake.delete_channel(ops);
    let before = read(&hub.config_path());
    let made = fake.calls("POST", "/guilds/").len();
    let (ok, _, stderr) = run_with(&hub, &flags, &[]);
    assert!(!ok);
    assert!(
        stderr.contains("may not create channels in the category Team")
            && stderr.contains("create #cataly-ops yourself"),
        "{stderr}"
    );
    let posts = fake.calls("POST", "/guilds/").split_off(made);
    assert!(posts.iter().all(|p| p.body["type"] != 4), "{posts:?}");
    assert_eq!(read(&hub.config_path()), before);
}

/// The channel still there sits outside any category: the one made again goes in the category
/// named `Cataly`, as on a first run, not in another category of the server.
#[test]
fn a_kept_channel_outside_a_category_leaves_the_choice_to_the_name() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    with_channels(&hub, &fake, &[LEAD, WORK], OPS);
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.forum(WORK, "cataly-work", &TAGS);
    fake.named(CATEGORY_ID, "cataly", 4, GUILD);
    fake.named("500000000000000021", "Team", 4, GUILD);
    fake.delete_channel(OPS);
    let (ok, done, stderr) = run_with(&hub, &apply_flags(&token), &[]);
    assert!(ok, "{stderr}");
    assert_eq!(creates(&fake), ["cataly-ops"]);
    assert!(categories(&fake).is_empty(), "no second category");
    assert_eq!(
        fake.calls("POST", "/guilds/")[0].body["parent_id"],
        CATEGORY_ID
    );
    assert_eq!(done["discord"]["category"]["id"], CATEGORY_ID, "{done}");
    assert!(fake.calls("PATCH", "/channels/").is_empty());
}

/// Only the forum is missing: it goes beside the home channel (here at the root, like it), so two
/// categories named Cataly, which stop a run that makes text channels, do not stop this one.
#[test]
fn a_lone_missing_forum_goes_beside_the_home_channel() {
    let (hub, fake, flags) = scripted();
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.named(CATEGORY_ID, "Cataly", 4, GUILD);
    fake.named("500000000000000021", "cataly", 4, GUILD);
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(creates(&fake), ["cataly-work"]);
    assert!(categories(&fake).is_empty(), "no category made");
    let posts = fake.calls("POST", "/guilds/");
    assert!(
        posts[0].body.get("parent_id").is_none_or(Value::is_null),
        "{:?}",
        posts[0].body
    );
}

/// A server that refuses the forum: setup notes it and finishes the rest; the config names no
/// forum, and work sessions open their threads on the owner's messages.
#[test]
fn a_refused_forum_is_noted_and_setup_goes_on() {
    let (hub, fake, flags) = scripted();
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.refuse_forums();
    let (ok, done, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(creates(&fake), ["cataly-work"], "tried once");
    let notes = done["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap().starts_with("#cataly-work not made")),
        "{done}"
    );
    let text = read(&hub.config_path());
    assert!(text.contains(&format!("channels = [\"{LEAD}\"]")), "{text}");
    assert!(!text.contains("home ="), "{text}");
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");
}

#[test]
fn setup_posts_one_greeting_and_panel_when_the_hub_starts_later() {
    let (mut hub, fake, flags) = scripted();
    with_channels(&hub, &fake, &[LEAD, WORK], OPS);
    let config = read(&hub.config_path()).replace(&format!("home = \"{LEAD}\"\n"), "");
    hub.write_config(&format!("{config}\n[update]\ncheck = false\n"));
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.forum(WORK, "cataly-work", &TAGS);

    let (ok, _, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert!(fake.creates().is_empty(), "setup itself sends no messages");

    let held = fake.hold_create(LEAD);
    hub.start();
    assert_greeting(&fake, LEAD, "설정 완료, 여기에 말하면 됩니다");
    fake.wait(Duration::from_secs(10), |f| {
        f.bot_messages(OPS)
            .iter()
            .any(|message| message["flags"] == COMPONENTS_V2)
            .then_some(())
    });

    hub.crash();
    drop(held);
    let config = read(&hub.config_path())
        .replace(&format!("home = \"{LEAD}\""), &format!("home = \"{WORK}\""));
    hub.write_config(&config);
    hub.start();
    hub.until(Duration::from_secs(10), || {
        let connection = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
        let sent: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM event_deliveries d JOIN events e ON e.id = d.event_id \
             WHERE e.kind = 'setup.completed' AND d.state = 'sent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (sent == 1).then_some(())
    });
    assert!(
        fake.bot_messages(WORK).is_empty(),
        "a safe replay stays at the approved home"
    );
    let (ok, _, stderr) = run_with(&hub, &flags, &["--log-level", "debug"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        hub.event_kinds()
            .iter()
            .filter(|kind| kind.as_str() == "setup.completed")
            .count(),
        1,
        "restarting and applying setup again do not queue another greeting"
    );
    assert_eq!(fake.bot_messages(LEAD).len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn confirmed_setup_greets_the_configured_home_of_a_running_hub_without_a_config_edit() {
    let (mut hub, fake) = sandbox(false);
    hub.fixture("omp", "rpc", Some(""));
    let token = hub.private_file("discord-token", TOKEN);
    let home = "500000000000000031";
    with_channels(&hub, &fake, &[home, LEAD, WORK], OPS);
    fake.named(home, "my-home", 0, GUILD);
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.forum(WORK, "cataly-work", &["In progress", "Needs you", "Done"]);
    let config = read(&hub.config_path()).replace(
        "[discord]\n",
        &format!(
            "[discord]\ntoken_file = \"{}\"\nprofile = false\nremote_approvals = true\n",
            token.display(),
        ),
    );
    hub.write_config(&format!(
        "{config}\n[hub]\nlanguage = \"en\"\n[update]\ncheck = false\n\
         [cataly]\nmodel = \"{MODEL}\"\n[setup]\nservice = false\nbackup = false\n\
         [jobs.health]\nkind = \"health\"\ndestinations = [\"cataly-ops\"]\n"
    ));
    let before = read(&hub.config_path());
    let flags = script(&token);
    hub.start();
    hub.until(Duration::from_secs(20), || {
        let lead = hub.json(&["chat", "status", "--json"]);
        (lead["phase"] == "live").then_some(())
    });

    let (ok, preview, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(preview["applied"], false);
    let reloaded = hub.cli(&["config", "reload"]);
    assert!(reloaded.status.success(), "{reloaded:?}");
    assert!(
        !hub.event_kinds()
            .iter()
            .any(|kind| kind == "setup.completed")
    );

    let (ok, done, stderr) = run_with(&hub, &flags, &["--yes"]);
    assert!(ok, "{stderr}");
    assert_eq!(done["applied"], true);
    assert_eq!(read(&hub.config_path()), before);
    assert_greeting(&fake, home, "Setup complete. You can talk to me here.");
    assert!(
        fake.bot_messages(LEAD).is_empty(),
        "home beats the channel name"
    );
    assert!(hub.stop().success());
    assert_eq!(read(&hub.root.join("bin/omp-data/prompts")), "");
}

#[test]
fn failed_setup_does_not_greet_on_the_next_hub_start() {
    let (mut hub, fake) = sandbox(true);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    fake.named(LEAD, "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    let config = read(&hub.config_path());
    hub.write_config(&format!("{config}\n[update]\ncheck = false\n"));
    let manager = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    std::fs::write(
        hub.root.join("bin").join(manager),
        "#!/bin/sh\necho 'service refused in the fixture' >&2\nexit 42\n",
    )
    .unwrap();

    let (ok, _, stderr) = json_run(
        &hub,
        &[
            "--yes",
            "--discord-token-file",
            token.to_str().unwrap(),
            "--backup",
            "off",
            "--service",
            "on",
        ],
    );
    assert!(
        !ok && stderr.contains("service refused in the fixture"),
        "{stderr}"
    );

    hub.start();
    let reloaded = hub.cli(&["config", "reload"]);
    assert!(reloaded.status.success(), "{reloaded:?}");
    assert!(
        !hub.event_kinds()
            .iter()
            .any(|kind| kind == "setup.completed")
    );
    assert_eq!(fake.bot_messages(LEAD), [] as [Value; 0]);
    assert!(hub.stop().success());
}

fn assert_greeting(fake: &FakeDiscord, channel: &str, wording: &str) {
    let messages = fake.wait(Duration::from_secs(10), |f| {
        let messages = f.bot_messages(channel);
        (!messages.is_empty()).then_some(messages)
    });
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0]["content"], wording);
}

/// An avatar the owner chose in chat (`avatar.set` records it with `chosen`) is kept by a plain run
/// even though its image is not Cataly's default; without the mark the same record is Cataly's
/// stale default and is replaced.
#[test]
fn an_avatar_chosen_in_chat_is_kept_by_setup() {
    let (hub, fake) = sandbox(false);
    let token = hub.private_file("discord-token", TOKEN);
    fake.join(GUILD, "home");
    let flags = apply_flags(&token);
    let (ok, _, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(fake.calls("PATCH", "/users/@me").len(), 1);
    let path = hub.state().join("discord-profile.json");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for field in ["avatar", "icon"] {
        record[field]["image"] = json!("0".repeat(64));
    }
    std::fs::write(&path, record.to_string()).unwrap();

    // The image is not the default and nothing says the owner chose it: Cataly's own, stale.
    let (ok, again, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(fake.calls("PATCH", "/users/@me").len(), 2, "{again}");

    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for field in ["avatar", "icon"] {
        record[field]["image"] = json!("0".repeat(64));
        record[field]["chosen"] = json!(true);
    }
    std::fs::write(&path, record.to_string()).unwrap();
    let (ok, kept, stderr) = run_with(&hub, &flags, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(fake.calls("PATCH", "/users/@me").len(), 2, "{kept}");
    let profile = item(&kept, "profile");
    assert!(
        profile["value"]
            .as_str()
            .unwrap()
            .contains("avatar and icon: yours, kept"),
        "{profile}"
    );
}
