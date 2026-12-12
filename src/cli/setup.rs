//! `cataly setup` (COORD-51, COORD-52, IR-09): the whole first run in one command, and every later
//! change of what it manages. It makes Cataly's folders owner-only (0700, files 0600, whatever the
//! umask), runs the Discord steps only the owner can take (the bot token, asked without echo; the
//! invite link, then a wait for the bot to join), and fills in the rest with defaults, asking
//! nothing: the application's owner as the owner, `#cataly`, `#cataly-ops` and the forum
//! `#cataly-work` found or created, OMP's default model for Cataly, remote approvals on, the home
//! backup to `<gh login>/cataly-home`, the health and pressure jobs, and the user service. It shows
//! one short summary and asks one yes/no before it changes anything; `--yes` answers it in scripts.
//! A default is applied only where the config says nothing yet, so a second run shows what is set
//! and changes nothing; a flag changes its setting on any run.
//!
//! The config file is written without clobbering a hand edit: setup snapshots it (identity and
//! SHA-256), re-checks the snapshot just before an atomic replace (or a create that never
//! overwrites), and reads the file back. Unknown keys and comments are kept: only the managed lines
//! change. `--expect <hash>` makes a scripted edit refuse a file that changed since its preview.

use std::io::BufRead as _;
#[cfg(windows)]
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
#[cfg(windows)]
use tokio::sync::watch;

use super::args::Parsed;
use super::install::block_on;
use super::setup_discord::{self as discord, Discord};
use super::{CALL_TIMEOUT, Failure, out};
use crate::config::file::{self, Snapshot, set_key, set_rendered, snapshot, toml_string};
use crate::config::{self, Config};
use crate::hub::setup_completion;
use crate::omp::transcript::model_selector;
use crate::proto::{Status, method};
use crate::sys::fs::read_private;
use crate::sys::install::Layout;
use crate::sys::paths::Paths;

/// The settings setup writes straight from their flags: (section, key, flag).
const MANAGED: [(&str, &str, &str); 11] = [
    ("hub", "log_level", "--log-level"),
    ("omp", "path", "--omp"),
    ("discord", "token_file", "--discord-token-file"),
    ("telegram", "token_file", "--telegram-token-file"),
    ("telegram", "owner", "--telegram-owner"),
    ("telegram", "group", "--telegram-group"),
    ("telegram", "topic", "--telegram-topic"),
    ("slack", "token_file", "--slack-token-file"),
    ("slack", "owner", "--slack-owner"),
    ("cataly", "model", "--model"),
    ("cataly", "cwd", "--cwd"),
];
/// The jobs a first run adds, each named after its kind, with their defaults.
const JOBS: [&str; 2] = ["health", "pressure"];
/// How long one question waits for its answer.
const ANSWER_WAIT: Duration = Duration::from_mins(30);

/// The owner's terminal. Answers are read on their own thread, so every wait for one is bounded.
pub(super) struct Terminal {
    lines: mpsc::Receiver<String>,
    #[cfg(windows)]
    read: mpsc::Sender<()>,
    #[cfg(windows)]
    wizard: Option<watch::Receiver<bool>>,
}

impl Terminal {
    /// The terminal, when stdin is one and JSON was not asked for; scripts get none.
    fn open(as_json: bool) -> Option<Self> {
        let stdin = std::io::stdin();
        #[cfg(unix)]
        let terminal = rustix::termios::isatty(&stdin);
        #[cfg(windows)]
        let terminal = stdin.is_terminal();
        if as_json || !terminal {
            return None;
        }
        Some(Self::reader(
            #[cfg(windows)]
            false,
        ))
    }

    #[cfg(windows)]
    pub(super) fn wizard() -> Self {
        Self::reader(true)
    }

    /// The GUI stopped waiting and closed its private input pipe.
    #[cfg(windows)]
    pub(super) fn wizard_closed(&self) -> bool {
        self.wizard.as_ref().is_some_and(|closed| *closed.borrow())
    }

    #[cfg(windows)]
    pub(super) async fn wait_for_wizard_close(&self) {
        if let Some(mut closed) = self.wizard.clone() {
            let _ = closed.wait_for(|closed| *closed).await;
        }
    }

    fn reader(#[cfg(windows)] wizard: bool) -> Self {
        let stdin = std::io::stdin();
        let (tx, lines) = mpsc::channel();
        #[cfg(windows)]
        let (read, requests) = mpsc::channel();
        #[cfg(windows)]
        let (notify_closed, closed) = wizard.then(|| watch::channel(false)).unzip();
        std::thread::spawn(move || {
            let input = stdin.lock().lines();
            // A Windows console read must start after the prompt sets its echo mode.
            #[cfg(windows)]
            let input = {
                let mut input = input;
                std::iter::from_fn(move || {
                    if !wizard {
                        requests.recv().ok()?;
                    }
                    input.next()
                })
            };
            for line in input {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
            #[cfg(windows)]
            if let Some(closed) = notify_closed {
                closed.send_replace(true);
            }
        });
        Self {
            lines,
            #[cfg(windows)]
            read,
            #[cfg(windows)]
            wizard: closed,
        }
    }

    /// One answer, trimmed; `None` when stdin closed or no answer came in time.
    pub(super) fn ask(&self, question: &str) -> Option<String> {
        #[cfg(windows)]
        if self.wizard.is_some() {
            return self.wizard_input('P', question);
        }
        out::prompt(&format!("{question} "));
        #[cfg(windows)]
        let answer = self
            .read
            .send(())
            .ok()
            .and_then(|()| self.lines.recv_timeout(ANSWER_WAIT).ok());
        #[cfg(unix)]
        let answer = self.lines.recv_timeout(ANSWER_WAIT).ok();
        if answer.is_none() {
            out::line("");
        }
        answer.map(|a| a.trim().to_string())
    }

    #[cfg(windows)]
    fn wizard_input(&self, kind: char, question: &str) -> Option<String> {
        out::wizard_frame(kind, question).ok()?;
        self.lines
            .recv_timeout(ANSWER_WAIT)
            .ok()
            .map(|line| line.trim().to_string())
    }

    fn yes(&self, question: &str) -> bool {
        match self.ask(&format!("{question} [Y/n]")).as_deref() {
            Some("") => true,
            Some(a) => matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"),
            None => false,
        }
    }

    fn choose_model(&self, models: &[String]) -> Result<String, Failure> {
        const PAGE: usize = 10;
        let mut start = 0;
        loop {
            for (i, model) in models.iter().enumerate().skip(start).take(PAGE) {
                #[cfg(windows)]
                if self.wizard.is_some() && std::env::var_os("CATALY_SETUP_MODEL_LIST").is_some() {
                    out::wizard_frame('M', model).map_err(|e| Failure::Refused(e.to_string()))?;
                }
                out::line(&format!("{}. {model}", i + 1));
            }
            let prompt = if models.is_empty() {
                "Enter a chat model (provider/id) or leave blank for panel only:"
            } else if models.len() <= PAGE {
                "Chat model: number or provider/id. Leave blank for panel only:"
            } else {
                "Chat model: number or provider/id. N/P: next/previous. Blank: panel only."
            };
            let answer = self
                .ask(prompt)
                .ok_or_else(|| Failure::Refused("Model selection cancelled.".into()))?;
            if models.is_empty() || answer.is_empty() || model_selector(&answer) {
                return Ok(answer);
            }
            if answer.eq_ignore_ascii_case("n") && start + PAGE < models.len() {
                start += PAGE;
            } else if answer.eq_ignore_ascii_case("p") && start > 0 {
                start -= PAGE;
            } else if let Ok(number) = answer.parse::<usize>()
                && let Some(index) = number.checked_sub(1)
                && (start..start + PAGE).contains(&index)
                && let Some(model) = models.get(index)
            {
                return Ok(model.clone());
            } else {
                out::line("Choose a number shown on this page or enter provider/id.");
            }
        }
    }

    /// One answer typed without echo. `None` also when echo cannot be turned off: then nothing is
    /// asked, so a token never shows on the screen.
    #[cfg(unix)]
    pub(super) fn hidden(&self, question: &str) -> Option<String> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let saved = tcgetattr(&stdin).ok()?;
        let mut quiet = saved.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Now, &quiet).ok()?;
        let answer = self.ask(question);
        let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
        out::line("");
        answer
    }

    #[cfg(windows)]
    pub(super) fn hidden(&self, question: &str) -> Option<String> {
        use winsafe::HSTD;
        use winsafe::co::{CONSOLE, STD_HANDLE};

        struct Restore(HSTD, CONSOLE);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = self.0.SetConsoleMode(self.1);
            }
        }

        if self.wizard.is_some() {
            return self.wizard_input('S', question);
        }

        // GetStdHandle borrows the process's stdin; closing it here affects the reader too.
        let stdin = HSTD::GetStdHandle(STD_HANDLE::INPUT).ok()?.leak();
        let mode = stdin.GetConsoleMode().ok()?;
        stdin
            .SetConsoleMode(mode ^ (mode & CONSOLE::ENABLE_ECHO_INPUT))
            .ok()?;
        let restore = Restore(stdin, mode);
        let answer = self.ask(question);
        drop(restore);
        out::line("");
        answer
    }
}

/// Why a managed owner, room or Cataly chat value is not valid, if it is not.
fn invalid(section: &str, key: &str, v: &str) -> Option<&'static str> {
    let int = v.parse::<i64>().ok();
    let ok = match (section, key) {
        ("telegram", "owner") => int.is_some_and(|n| n > 0),
        ("telegram", "group") => int.is_some_and(|n| n < 0),
        ("telegram", "topic") => int.is_some_and(|n| n > 0),
        ("slack", "owner") => v.starts_with(['U', 'W']) && crate::config::relays::slack_id(v),
        ("cataly", "model") => model_selector(v),
        ("cataly", "cwd") => Path::new(v).is_absolute(),
        _ => true,
    };
    (!ok).then_some(match (section, key) {
        ("telegram", "owner") => "expected the owner's Telegram user ID (a positive number)",
        ("telegram", "group") => "expected the group's Telegram chat ID (a negative number)",
        ("telegram", _) => "expected the forum topic's ID (a positive number)",
        ("slack", "owner") => "expected the owner's Slack member ID, such as U0123ABCD",
        ("cataly", "model") => "expected Cataly's model as provider/id",
        ("cataly", _) => "expected Cataly's working folder as an absolute path",
        _ => "expected app or member",
    })
}

const NEW_FILE: &str = "# Cataly configuration. Check it with `cataly config check`; apply it with\n\
                        # `cataly config reload`. Jobs and destinations go below.\n";

/// Where the effective value of each managed setting comes from.
fn sources(paths: &Paths, text: &str, hub: Option<&Status>, digest: &str) -> Vec<Value> {
    let parsed = config::parse(text).ok();
    let defaults = config::Config::default();
    let effective = match hub {
        Some(s) if s.config_digest.as_deref() == Some(digest) => {
            "this file (the running hub applied it)"
        }
        Some(_) => {
            "this file, once applied: the running hub has a different version (run cataly config reload)"
        }
        None => "this file, when the hub starts (no hub is running)",
    };
    let mut out = Vec::new();
    let config = parsed.unwrap_or(defaults);
    let cataly_section = file::cataly_section(text).unwrap_or("cataly");
    for (section, key, _) in MANAGED {
        let actual_section = if section == "cataly" {
            cataly_section
        } else {
            section
        };
        let from_file = in_file(text, actual_section, key);
        let (value, note) = value_of(paths, &config, section, key);
        out.push(json!({
            "setting": format!("{section}.{key}"),
            "value": value,
            "source": if from_file { effective } else { "built-in default" },
            "note": note,
        }));
    }
    for (name, var, path) in [
        (
            "config file",
            "XDG_CONFIG_HOME",
            paths.config_file.display().to_string(),
        ),
        (
            "state directory",
            "XDG_STATE_HOME",
            paths.state_dir.display().to_string(),
        ),
    ] {
        let source = if std::env::var_os(var).is_some() {
            format!("environment override ({var})")
        } else {
            "default under HOME".to_string()
        };
        out.push(json!({ "setting": name, "value": path, "source": source, "note": null }));
    }
    out
}

/// The effective value of one managed setting and a note on it.
fn value_of(
    paths: &Paths,
    config: &config::Config,
    section: &str,
    key: &str,
) -> (String, Option<String>) {
    match (section, key) {
        ("hub", _) => (config.hub.log_level.as_str().to_string(), None),
        ("omp", _) => {
            let resolved = crate::omp::resolve(&config.omp.path);
            let note = resolved.map_or_else(
                || {
                    format!(
                        "unavailable: '{}' is not an executable file or on PATH",
                        config.omp.path
                    )
                },
                |p| format!("resolves to {}", p.display()),
            );
            (config.omp.path.clone(), Some(note))
        }
        ("telegram" | "slack", _) => relay_value(paths, config, section, key),
        ("cataly", "model") => (
            config
                .lead
                .as_ref()
                .map_or_else(|| "-".to_string(), |l| l.model.clone()),
            Some(if config.lead.is_some() {
                "Cataly uses this model to answer your messages".to_string()
            } else {
                "messages to Cataly wait until [cataly] model is set".to_string()
            }),
        ),
        ("cataly", _) => (
            config
                .lead
                .as_ref()
                .and_then(|l| l.cwd.as_ref())
                .map_or_else(|| "-".to_string(), |c| c.display().to_string()),
            Some(format!(
                "Cataly's working folder for a new conversation; defaults to ~/{}",
                crate::config::session::LEAD_FOLDER
            )),
        ),
        _ => {
            let path = crate::jobs::owner::health::token_path(config, &paths.config_file);
            let note = match read_private(&path, 4096) {
                Ok(Some(_)) => "token present".to_string(),
                Ok(None) => "unavailable: no token in that file yet".to_string(),
                Err(e) => format!("unavailable: {e}"),
            };
            (path.display().to_string(), Some(note))
        }
    }
}

/// [`value_of`] for the Telegram and Slack settings.
fn relay_value(
    paths: &Paths,
    config: &config::Config,
    section: &str,
    key: &str,
) -> (String, Option<String>) {
    match (section, key) {
        (_, "token_file") => {
            let (configured, name) = if section == "telegram" {
                (config.telegram.token_file.as_ref(), "telegram-token")
            } else {
                (config.slack.token_file.as_ref(), "slack-tokens")
            };
            let path = crate::relay::intake::secret_path(configured, &paths.config_file, name);
            let note = match crate::relay::intake::read_secret(&path) {
                Ok(_) => "token present".to_string(),
                Err(e) => format!("unavailable: {e}"),
            };
            (path.display().to_string(), Some(note))
        }
        ("telegram", key) => {
            let value = match key {
                "owner" => config.telegram.owner,
                "group" => config.telegram.group,
                _ => config.telegram.topic,
            };
            let note = (key == "owner").then(|| {
                if config.telegram.intake() {
                    "intake runs".to_string()
                } else {
                    "intake is off until the owner is set".to_string()
                }
            });
            (
                value.map_or_else(|| "-".to_string(), |v| v.to_string()),
                note,
            )
        }
        _ => (
            config
                .slack
                .owner
                .clone()
                .unwrap_or_else(|| "-".to_string()),
            Some(if config.slack.intake() {
                "intake runs; only the owner's messages are admitted unless [slack] allow lists others"
                        .to_string()
            } else {
                "intake is off until the owner is set".to_string()
            }),
        ),
    }
}

/// Checks one managed value given on the command line and writes it into `text`.
fn set_value(
    text: &str,
    (section, key, flag): (&str, &str, &str),
    v: &str,
) -> Result<String, Failure> {
    if key == "log_level" && crate::log::Level::parse(v).is_none() {
        return Err(Failure::Usage(format!(
            "{flag}: expected error, warn, info or debug"
        )));
    }
    if key == "token_file" && !Path::new(v).is_absolute() {
        return Err(Failure::Usage(format!("{flag}: expected an absolute path")));
    }
    if let Some(why) = invalid(section, key, v.trim()) {
        return Err(Failure::Usage(format!("{flag}: {why}")));
    }
    match (section, key) {
        ("cataly", "model") => file::set_lead_model(text, v.trim(), file::Thinking::Keep),
        ("cataly", "cwd") => file::set_cataly_cwd(text, v.trim()),
        _ => Ok(set_key(text, section, key, v.trim())),
    }
    .map_err(|e| Failure::Refused(format!("{flag}: {e}")))
}

/// `on` or `off` from a flag such as `--approvals`.
pub(super) fn switch(p: &Parsed, flag: &str) -> Result<Option<bool>, Failure> {
    p.value(flag)
        .map(|v| match v {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(Failure::Usage(format!("{flag}: expected on or off"))),
        })
        .transpose()
}

/// Whether the TOML text sets `key` in `[section]` (a dotted section names nested tables).
pub(super) fn in_file(text: &str, section: &str, key: &str) -> bool {
    let table = toml::from_str::<toml::Table>(text).ok();
    let mut at = table.as_ref();
    for part in section.split('.') {
        at = at.and_then(|t| t.get(part)?.as_table());
    }
    at.and_then(|t| t.get(key)).is_some()
}

/// One line of the summary: what, its value, and whether this run changes it.
pub(super) struct Item {
    what: &'static str,
    value: String,
    change: bool,
}

impl Item {
    pub(super) fn new(what: &'static str, value: impl Into<String>, change: bool) -> Self {
        Self {
            what,
            value: value.into(),
            change,
        }
    }
}

/// What happens to the user service.
enum ServiceStep {
    Keep,
    Enable(Layout),
    Disable(Layout),
}

/// Everything one run decided before it changes anything.
struct Decided {
    text: String,
    discord: Option<Discord>,
    profile: Vec<&'static str>,
    home: Option<super::home::Home>,
    service: ServiceStep,
    items: Vec<Item>,
    voice: Option<super::setup_voice::Pending>,
    greeting: bool,
}

pub(super) fn run(p: &Parsed, paths: &Paths, as_json: bool) -> Result<(), Failure> {
    run_setup(p, paths, as_json, Terminal::open(as_json).as_ref()).map(drop)
}

/// Returns false when the owner declined a pending change.
pub(super) fn run_setup(
    p: &Parsed,
    paths: &Paths,
    as_json: bool,
    term: Option<&Terminal>,
) -> Result<bool, Failure> {
    let flags = discord::Flags::parse(p).map_err(Failure::Usage)?;
    if p.value("--backup-repo")
        .is_some_and(|r| !crate::jobs::owner::backup::valid_repo(r))
    {
        return Err(Failure::Usage("--backup-repo: expected owner/name".into()));
    }
    let (before, text) = load(paths)?;
    if let Some(expect) = p.value("--expect")
        && expect != before.digest()
    {
        return Err(Failure::Refused(format!(
            "{} changed since its preview (expected {expect}, found {}); your edit is kept, run setup again",
            paths.config_file.display(),
            before.digest()
        )));
    }
    let current = config::parse(&text).map_err(|e| {
        Failure::Refused(format!(
            "{} is not a valid config ({}); fix it first, cataly config check shows why",
            paths.config_file.display(),
            config::describe(&e)
        ))
    })?;
    // The desktop's Connect Discord button is an explicit choice, even if another relay
    // already serves this owner. Normal CLI setup still respects a non-Discord configuration.
    let wizard = out::wizard_active();
    let use_discord = wizard || uses_discord(p, &current)?;
    let tightened = own_folders(paths)?;
    let creating = before.bytes.is_none();
    let original = text;
    let text = managed(p, original.clone(), creating)?;
    let edited = (text != original).then(|| {
        if creating {
            "a new file".to_string()
        } else {
            let given: Vec<&str> = MANAGED
                .iter()
                .filter_map(|(_, _, f)| p.value(f).map(|_| *f))
                .collect();
            format!("{} as given", given.join(", "))
        }
    });
    // What the flags asked for, as the hub would read it.
    let planned = config::parse(&text).map_err(|e| {
        Failure::Usage(format!(
            "the result would not be a valid config: {}",
            config::describe(&e)
        ))
    })?;
    let discord = if use_discord {
        match block_on(discord::discover(paths, &planned, term, as_json, &flags)) {
            Ok(d) => Some(d),
            Err((report, next)) => {
                if as_json {
                    out::json(&json!({ "discord": report }));
                }
                return Err(Failure::Refused(next));
            }
        }
    } else {
        None
    };
    let mut decided = decide(p, paths, &planned, text, discord, term.filter(|_| wizard))?;
    if let Some(what) = edited {
        decided.items.insert(0, Item::new("config", what, true));
    }
    if let Some(item) = tightened_folders(&tightened) {
        decided.items.push(item);
    }
    let pending = decided.items.iter().any(|i| i.change);
    if !as_json {
        print_summary(paths, &decided.items, creating, pending);
    }
    let go = pending && (p.flag("--yes") || term.is_some_and(|t| t.yes("Apply these changes?")));
    let mut notes = Vec::new();
    let mut written = before.bytes.clone().unwrap_or_default();
    if go {
        written = apply(paths, &before, &planned, &mut decided, &mut notes)?.into_bytes();
    } else if pending && !as_json {
        out::line(if wizard {
            "Settings were not applied."
        } else {
            "Nothing changed. Run `cataly setup --yes` to apply it."
        });
    }
    if as_json {
        out::json(&report(paths, &before, &written, go, &decided, &notes));
    } else {
        for n in &notes {
            out::line(n);
        }
    }
    Ok(!pending || go)
}

fn tightened_folders(folders: &[PathBuf]) -> Option<Item> {
    if folders.is_empty() {
        return None;
    }
    let protection = if cfg!(windows) {
        "owner-only"
    } else {
        "owner-only (0700)"
    };
    let list: Vec<String> = folders
        .iter()
        .map(|dir| dir.display().to_string())
        .collect();
    Some(Item::new(
        "folders",
        format!("{} made {protection}", list.join(", ")),
        false,
    ))
}

/// Cataly's own folders: the config folder, its `secrets` and the state folder, made owner-only.
/// Returns the ones that were open to group or others and were tightened.
fn own_folders(paths: &Paths) -> Result<Vec<PathBuf>, Failure> {
    let config_dir = paths.config_file.parent().unwrap_or(Path::new("/"));
    let mut tightened = Vec::new();
    for dir in [
        config_dir.to_path_buf(),
        config_dir.join("secrets"),
        paths.state_dir.clone(),
    ] {
        if crate::sys::fs::claim_private_dir(&dir).map_err(|e| Failure::Refused(e.to_string()))? {
            tightened.push(dir);
        }
    }
    Ok(tightened)
}

/// Discord is set up unless the owner uses only Telegram or Slack, where Discord-only flags
/// are refused rather than implicitly setting up Discord.
fn uses_discord(p: &Parsed, config: &Config) -> Result<bool, Failure> {
    let d = &config.discord;
    let discord = d.owner.is_some()
        || d.guild.is_some()
        || !d.channels.is_empty()
        || p.value("--guild").is_some()
        || p.value("--owner").is_some()
        || p.value("--discord-token-file").is_some();
    let other = config.telegram.owner.is_some()
        || config.slack.owner.is_some()
        || p.value("--telegram-owner").is_some()
        || p.value("--slack-owner").is_some();
    if discord || !other {
        return Ok(true);
    }
    for (flag, given) in [
        ("--approvals", p.value("--approvals").is_some()),
        ("--profile", p.flag("--profile")),
    ] {
        if given {
            return Err(Failure::Usage(format!(
                "{flag} requires Discord; omit it or set up Discord as well with --discord-token-file"
            )));
        }
    }
    Ok(false)
}

/// Every default and flag applied to the config text, and the steps beyond it.
fn decide(
    p: &Parsed,
    paths: &Paths,
    planned: &Config,
    mut text: String,
    discord: Option<Discord>,
    wizard: Option<&Terminal>,
) -> Result<Decided, Failure> {
    let mut items = Vec::new();
    let mut profile = Vec::new();
    if let Some(d) = &discord {
        let owner_new =
            planned.discord.owner != Some(d.owner) || planned.discord.guild != Some(d.guild);
        items.push(Item::new(
            "discord",
            format!(
                "bot {} in {}; owner {} ({})",
                d.bot, d.server, d.owner, d.owner_source
            ),
            owner_new,
        ));
        items.push(discord_channels(planned, d));
        let flag = switch(p, "--approvals")?;
        let set = in_file(&text, "discord", "remote_approvals");
        let on = flag.unwrap_or(if set {
            planned.discord.remote_approvals
        } else {
            true
        });
        let change = !set || on != planned.discord.remote_approvals;
        if change {
            text = set_rendered(&text, "discord", "remote_approvals", &on.to_string());
        }
        items.push(Item::new(
            "approvals",
            if on {
                "on: OMP's permission requests get buttons; only your presses count"
            } else {
                "off: permission requests wait for `cataly chat answer`"
            },
            change,
        ));
        let force = p.flag("--profile");
        if planned.discord.profile || force {
            let plan = d.profile_plan(&paths.state_dir, force);
            items.push(Item::new("profile", plan.summary(), !plan.set.is_empty()));
            profile = plan.set;
        }
    }
    let greeting = discord.is_some()
        && !setup_completion::registered(&paths.state_dir).map_err(Failure::Refused)?;
    if greeting {
        items.push(Item::new(
            "greeting",
            "one message in the home channel",
            true,
        ));
    }
    let text = lead(planned, text, &mut items, wizard)?;
    let (text, voice) = if let Some(term) = wizard {
        #[cfg(all(windows, feature = "voice"))]
        {
            super::setup_voice::wizard(term, paths, planned, text, discord.as_ref(), &mut items)?
        }
        #[cfg(not(all(windows, feature = "voice")))]
        {
            let _ = term;
            (text, None)
        }
    } else {
        super::setup_voice::decide(p, paths, planned, text, discord.as_ref(), &mut items)?
    };
    items.push(eval_item(planned));
    let (text, home) = if wizard.is_some() {
        // Opening the desktop wizard never creates a GitHub backup or changes one already set.
        (text, None)
    } else {
        backup(p, paths, planned, text, &mut items)?
    };
    let text = jobs(planned, text, discord.is_some(), &mut items);
    let (text, service) = service(p, planned, text, &mut items)?;
    Ok(Decided {
        text,
        discord,
        profile,
        home,
        service,
        items,
        voice,
        greeting,
    })
}

fn discord_channels(planned: &Config, d: &Discord) -> Item {
    let shown = |name: &str, id: Option<crate::relay::discord::Snowflake>| {
        id.map_or_else(
            || format!("#{name} (to create)"),
            |id| format!("#{name} {id}"),
        )
    };
    let settled = match (d.lead, d.ops) {
        (Some(lead), ops) if (ops.is_some() || !d.ops_set) && d.work.is_some() => {
            discord::config_text(planned, String::new(), d, lead, ops).is_empty()
        }
        _ => false,
    };
    let makes = d.lead.is_none() || (d.ops.is_none() && d.ops_set) || d.work.is_none();
    Item::new(
        "channels",
        format!(
            "{} for Cataly, {} for job notices, {} for work sessions{}",
            shown(discord::LEAD, d.lead),
            if d.ops_set {
                shown(discord::OPS, d.ops)
            } else {
                format!("the configured {} destination", discord::OPS)
            },
            shown(discord::WORK, d.work),
            if makes {
                format!("; new ones go in the {} category", d.category_name())
            } else {
                String::new()
            }
        ),
        !settled,
    )
}

/// The flag or saved model wins. Only the desktop wizard asks when OMP has no default.
fn lead(
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
    wizard: Option<&Terminal>,
) -> Result<String, Failure> {
    let setting = &planned.omp.path;
    let omp = crate::omp::resolve(setting).filter(|path| wizard.is_none() || path.is_absolute());
    #[cfg(windows)]
    let omp = omp.or_else(|| {
        // Get OMP can install it while Setup is open. Neither Setup nor an already-running
        // hub inherits the resulting user PATH change.
        if wizard.is_none() || !setting.eq_ignore_ascii_case("omp") {
            return None;
        }
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
        let exe = local.join("omp").join("omp.exe");
        (exe.is_absolute() && exe.is_file()).then_some(exe)
    });
    if wizard.is_some() {
        if let Some(path) = &omp {
            if !Path::new(setting).is_absolute() {
                let path = path.display().to_string();
                text = file::set_omp_path(&text, &path).map_err(Failure::Refused)?;
                items.push(Item::new("omp", format!("OMP: {path}"), true));
            }
        } else {
            items.push(Item::new(
                "omp",
                "OMP not found. Chat is unavailable.",
                false,
            ));
        }
    }
    if let Some(l) = &planned.lead {
        items.push(Item::new("Cataly", l.model.clone(), false));
        return Ok(text);
    }
    let offered = omp
        .as_deref()
        .and_then(|path| block_on(crate::omp::usage::default_model(path)));
    match (offered, wizard, omp.as_deref()) {
        (Some(model), _, _) => {
            text = file::set_lead_model(&text, &model, file::Thinking::Keep)
                .map_err(Failure::Refused)?;
            items.push(Item::new(
                "Cataly",
                format!("{model} (OMP's default model)"),
                true,
            ));
        }
        (None, Some(input), Some(path)) => {
            let models = block_on(crate::omp::usage::chat_models(path));
            let model = input.choose_model(&models)?;
            if model.is_empty() {
                items.push(Item::new(
                    "Cataly",
                    "Panel only. Messages will wait for a chat model.",
                    false,
                ));
            } else {
                text = set_value(&text, ("cataly", "model", "--model"), &model)?;
                items.push(Item::new("Cataly", model, true));
            }
        }
        (None, _, _) => items.push(Item::new(
            "Cataly",
            "none: OMP names no default model; messages wait until `cataly setup --model provider/id`",
            false,
        )),
    }
    Ok(text)
}

/// Browser and computer use (OMP's `eval`, `[cataly] eval` and `[work] eval`): what setup shows.
fn eval_item(planned: &Config) -> Item {
    use crate::omp::tools::Eval;
    let shown = |eval| match eval {
        Eval::On => "on",
        Eval::Ask => "on, each run needs your approval",
        Eval::Deny => "off",
    };
    let lead = planned.lead.as_ref().map_or_default(|l| l.eval);
    let state = match (lead, planned.lanes.eval) {
        (Eval::Deny, Eval::Deny) => {
            "off; `eval = \"on\"` under [cataly] or [work] turns it on".to_owned()
        }
        (lead, work) if lead == work => shown(lead).to_owned(),
        (lead, work) => format!("Cataly {}; work sessions {}", shown(lead), shown(work)),
    };
    Item::new("eval", format!("browser/computer use: {state}"), false)
}

/// The home backup: kept as configured, switched off or on by `--backup`, or planned with `gh`.
/// Turned off before it existed, it is remembered as `[setup] backup = false`, so a plain re-run
/// does not offer it again; `--backup on` (or `--backup-repo`) plans it and clears the mark.
fn backup(
    p: &Parsed,
    paths: &Paths,
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
) -> Result<(String, Option<super::home::Home>), Failure> {
    let flag = switch(p, "--backup")?;
    let repo = p.value("--backup-repo");
    let section = format!("jobs.{}", super::home::JOB);
    let job = planned.jobs.get(super::home::JOB);
    match (job, flag, repo) {
        (Some(j), Some(false), _) if j.enabled => {
            text = set_rendered(&text, &section, "enabled", "false");
            items.push(Item::new("backup", "off (job home switched off)", true));
        }
        (None, Some(false), _) if planned.setup.backup => {
            text = set_rendered(&text, "setup", "backup", "false");
            items.push(Item::new("backup", "off (remembered)", true));
        }
        (_, Some(false), _) => items.push(Item::new("backup", "off", false)),
        (Some(j), Some(true), None) if !j.enabled => {
            text = set_rendered(&text, &section, "enabled", "true");
            items.push(Item::new("backup", "on (job home switched on)", true));
        }
        (Some(j), _, None) => items.push(Item::new(
            "backup",
            if j.enabled {
                "on (job home)"
            } else {
                "off (job home is switched off)"
            },
            false,
        )),
        (None, None, None) if !planned.setup.backup => items.push(Item::new(
            "backup",
            "off (you turned it off; `cataly setup --backup on` turns it on)",
            false,
        )),
        (_, asked, repo) => match block_on(super::home::plan(repo, paths)) {
            Ok(h) => {
                if !planned.setup.backup {
                    text = set_rendered(&text, "setup", "backup", "true");
                }
                text = h.config(&text);
                items.push(Item::new("backup", h.summary(), true));
                return Ok((text, Some(h)));
            }
            Err(e) if asked == Some(true) || repo.is_some() => return Err(Failure::Refused(e)),
            Err(e) => items.push(Item::new(
                "backup",
                format!("off: {e}; later `cataly setup --backup on`"),
                false,
            )),
        },
    }
    Ok((text, None))
}

/// The health and pressure jobs, added when no job of that kind exists and the name is free.
fn jobs(planned: &Config, mut text: String, notices: bool, items: &mut Vec<Item>) -> String {
    let mut added = false;
    let mut blocked = false;
    let mut details = Vec::new();
    for kind in JOBS {
        if !planned.jobs.values().any(|j| j.kind() == kind) {
            if let Some(job) = planned.jobs.get(kind) {
                details.push(format!(
                    "{kind} not added: name {kind} is used by a {} job",
                    job.kind()
                ));
                blocked = true;
                continue;
            }
            let section = format!("jobs.{kind}");
            text = set_key(&text, &section, "kind", kind);
            if notices {
                let ops = toml_string(discord::OPS);
                text = set_rendered(&text, &section, "destinations", &format!("[{ops}]"));
            }
            added = true;
        }
        details.push(format!("{kind} with its defaults"));
    }
    items.push(Item::new(
        "jobs",
        if blocked {
            details.join("; ")
        } else {
            format!("{} with their defaults", JOBS.join(", "))
        },
        added,
    ));
    text
}

/// The user service: kept, enabled (with `[omp] path` pinned, since the service's PATH is not the
/// shell's) or, with `--service off`, removed.
fn service(
    p: &Parsed,
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
) -> Result<(String, ServiceStep), Failure> {
    let flag = switch(p, "--service")?;
    let layout = Layout::of_running().map_err(Failure::Refused)?;
    let exists = layout.service_marker().exists();
    let installed = layout.installed();
    let manager = if cfg!(windows) {
        "Windows sign-in startup"
    } else if cfg!(target_os = "macos") {
        "launchd agent"
    } else {
        "systemd user service"
    };
    // An explicit off is remembered, so a plain re-run does not turn the service back on.
    let record = flag.is_some_and(|on| on != planned.setup.service);
    if let Some(on) = flag.filter(|_| record) {
        text = set_rendered(&text, "setup", "service", &on.to_string());
    }
    let step = match (flag, exists, installed) {
        (Some(false), true, _) => {
            items.push(Item::new(
                "service",
                format!("off ({manager} to remove)"),
                true,
            ));
            ServiceStep::Disable(layout)
        }
        (Some(false), false, _) => {
            let value = if record { "off (remembered)" } else { "off" };
            items.push(Item::new("service", value, record));
            ServiceStep::Keep
        }
        (_, true, _) => {
            items.push(Item::new("service", format!("on ({manager})"), record));
            ServiceStep::Keep
        }
        (None, false, _) if cfg!(windows) => {
            items.push(Item::new(
                "service",
                "off: use `cataly hub` to start it now or `cataly setup --service on` \
                 to start it at sign-in",
                false,
            ));
            ServiceStep::Keep
        }
        (None, false, true) if !planned.setup.service => {
            items.push(Item::new(
                "service",
                "off (you turned it off; `cataly setup --service on` turns it on)",
                false,
            ));
            ServiceStep::Keep
        }
        (_, false, true) => {
            if let Some(omp) = crate::omp::resolve(&planned.omp.path)
                && !Path::new(&planned.omp.path).is_absolute()
            {
                text = file::set_omp_path(&text, &omp.display().to_string())
                    .map_err(Failure::Refused)?;
            }
            items.push(Item::new(
                "service",
                format!("{manager}, to enable and start"),
                true,
            ));
            ServiceStep::Enable(layout)
        }
        (Some(true), false, false) => {
            let what = if cfg!(windows) {
                manager
            } else {
                "the service"
            };
            return Err(Failure::Refused(format!(
                "install Cataly first; {what} runs the installed command"
            )));
        }
        (None, false, false) => {
            items.push(Item::new(
                "service",
                "off: this cataly is not an installed release; install it with install.sh, npm or \
                 Bun, then `cataly setup`",
                false,
            ));
            ServiceStep::Keep
        }
    };
    Ok((text, step))
}

/// The one short summary.
fn print_summary(paths: &Paths, items: &[Item], creating: bool, pending: bool) {
    if out::wizard_active() {
        for item in items {
            if matches!(
                item.what,
                "discord" | "channels" | "omp" | "Cataly" | "voice" | "voice cost" | "voice access"
            ) {
                out::line(&item.value);
            }
        }
        out::line(if pending {
            "Continue to save your settings and start Cataly in the background."
        } else {
            "Your settings are up to date."
        });
        return;
    }
    let state = if creating { " (new)" } else { "" };
    out::line(&format!(
        "Cataly setup: {}{state}",
        paths.config_file.display()
    ));
    for i in items {
        let mark = if i.change { "+" } else { " " };
        out::line(&format!("{mark} {:<10} {}", i.what, i.value));
    }
    if pending {
        out::line("+ marks what this run changes.");
    } else {
        out::line("Everything is set; nothing to change.");
    }
    out::line(
        "Change later with cataly setup --model provider/id, --approvals off, --backup off, \
         --service off, --voice on|off, --profile, or by editing the file.",
    );
}

/// Carries out what was decided, then records successful Discord setup and reloads a running hub.
/// Returns the config text written.
fn apply(
    paths: &Paths,
    before: &Snapshot,
    planned: &Config,
    decided: &mut Decided,
    notes: &mut Vec<String>,
) -> Result<String, Failure> {
    let mut text = decided.text.clone();
    if let Some(d) = &mut decided.discord {
        let (lead, ops) = block_on(d.create_missing()).map_err(Failure::Refused)?;
        if let Err(e) = block_on(d.create_work(planned.hub.language)) {
            notes.push(format!(
                "#{} not made ({e}); work sessions open threads on your messages until a later \
                 `cataly setup` makes it",
                discord::WORK
            ));
        }
        text = discord::config_text(planned, text, d, lead, ops);
        if let Some(v) = &decided.voice {
            text = super::setup_voice::apply(v, d, text).map_err(Failure::Refused)?;
        }
        if !decided.profile.is_empty() {
            match block_on(d.set_profile(&paths.state_dir, &decided.profile)) {
                Ok(()) => notes.push(format!("bot {} set", decided.profile.join(" and "))),
                Err(e) => notes.push(format!(
                    "bot profile not set ({e}); `cataly setup --profile` tries again"
                )),
            }
        }
    }
    if let Some(h) = &decided.home {
        block_on(h.apply()).map_err(Failure::Refused)?;
    }
    config::parse(&text).map_err(|e| {
        Failure::Refused(format!(
            "the result would not be a valid config: {}",
            config::describe(&e)
        ))
    })?;
    let changed = before.bytes.as_deref() != Some(text.as_bytes());
    if changed {
        file::publish(&paths.config_file, before, text.as_bytes()).map_err(Failure::Refused)?;
        notes.push(format!("written: {}", paths.config_file.display()));
    }
    match &decided.service {
        ServiceStep::Enable(layout) => {
            let config = config::parse(&text).unwrap_or_default();
            let (file, more) = block_on(super::install::enable_service(layout, paths, &config))
                .map_err(Failure::Refused)?;
            notes.push(format!("service written to {} and started", file.display()));
            notes.extend(more.into_iter().map(|n| format!("  {n}")));
        }
        ServiceStep::Disable(layout) => {
            if let Some(file) = block_on(super::install::disable_service(layout, paths))
                .map_err(Failure::Refused)?
            {
                notes.push(format!("service stopped and {} removed", file.display()));
            }
        }
        ServiceStep::Keep => {}
    }
    if decided.greeting {
        setup_completion::register(&paths.state_dir).map_err(Failure::Refused)?;
    }
    if (changed || decided.greeting)
        && let Ok(mut hub) = super::client::Client::connect(&paths.socket)
    {
        match hub.call(method::CONFIG_RELOAD, json!({}), CALL_TIMEOUT) {
            Ok(_) => notes.push("the running hub applied it".into()),
            Err(e) => notes.push(format!(
                "the running hub did not apply it ({e}); run `cataly config reload`"
            )),
        }
    }
    Ok(text)
}

/// The `--json` report.
fn report(
    paths: &Paths,
    before: &Snapshot,
    written: &[u8],
    applied: bool,
    decided: &Decided,
    notes: &[String],
) -> Value {
    let text = if applied {
        String::from_utf8_lossy(written).into_owned()
    } else {
        decided.text.clone()
    };
    let after = config::sha256_hex(text.as_bytes());
    let action = if before.bytes.is_none() {
        "create"
    } else if after == before.digest() {
        "keep"
    } else {
        "update"
    };
    let hub = super::client::Client::connect(&paths.socket)
        .ok()
        .and_then(|mut c| c.call(method::STATUS, json!({}), CALL_TIMEOUT).ok())
        .and_then(|v| serde_json::from_value::<Status>(v).ok());
    let summary: Vec<Value> = decided
        .items
        .iter()
        .map(|i| json!({ "item": i.what, "value": i.value, "change": i.change }))
        .collect();
    json!({
        "file": paths.config_file.display().to_string(),
        "action": action,
        "applied": applied,
        "before": before.digest(),
        "after": after,
        "valid": config::parse(&text)
            .map_or_else(|e| Value::String(config::describe(&e)), |_| Value::Bool(true)),
        "summary": summary,
        "discord": decided.discord.as_ref().map(|d| d.found.report(None)),
        "backup": decided.home.as_ref().map(super::home::Home::report),
        "sources": sources(paths, &text, hub.as_ref(), &after),
        "notes": notes,
    })
}

/// The snapshot of the config file and its text (a new file's header when there is none).
pub(super) fn load(paths: &Paths) -> Result<(Snapshot, String), Failure> {
    let path = &paths.config_file;
    let before = snapshot(path).map_err(Failure::Refused)?;
    let text = match &before.bytes {
        Some(b) => String::from_utf8(b.clone())
            .map_err(|_| Failure::Refused(format!("{} is not UTF-8", path.display())))?,
        None => NEW_FILE.to_string(),
    };
    Ok((before, text))
}

/// Writes one setting, already rendered as TOML, outside a setup run (`cataly service enable` pins
/// `[omp] path` and sets `[setup] service` back to `true`), under the same snapshot, validity,
/// atomic-write and read-back rules.
pub(super) fn write_one(
    paths: &Paths,
    section: &str,
    key: &str,
    rendered: &str,
) -> Result<(), String> {
    file::edit(&paths.config_file, NEW_FILE, |text| {
        Ok(set_rendered(text, section, key, rendered))
    })
    .map(drop)
}

/// Persists Cataly's configured model with the same validation as `setup --model`.
pub(crate) fn set_model(paths: &Paths, model: &str) -> Result<(), String> {
    file::edit(&paths.config_file, NEW_FILE, |text| {
        set_value(text, ("cataly", "model", "--model"), model).map_err(|f| match f {
            Failure::Usage(m) | Failure::Refused(m) | Failure::Status(_, m) => m,
            Failure::Client(e) => e.to_string(),
        })
    })
    .map(drop)
}

/// Sets the managed settings the flags name (a new file gets the ones OMP and the hub need).
pub(super) fn managed(p: &Parsed, mut text: String, creating: bool) -> Result<String, Failure> {
    for (section, key, flag) in MANAGED {
        let value = match (p.value(flag), creating, section) {
            (Some(v), _, _) => Some(v.to_string()),
            // A new file gets the managed settings OMP and the hub need, with their defaults.
            (None, true, "hub") => Some("info".to_string()),
            (None, true, "omp") => Some("omp".to_string()),
            _ => None,
        };
        if let Some(v) = value {
            text = set_value(&text, (section, key, flag), &v)?;
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_with_a_setting_is_valid() {
        assert!(config::parse(&set_key(NEW_FILE, "hub", "log_level", "info")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn wizard_uses_the_number_shown_in_the_omp_catalog() {
        let mut models: Vec<_> = [
            "gpt-5.6-luna",
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
        ]
        .iter()
        .map(|id| format!("openai-codex/{id}"))
        .collect();
        let pick = |models: &[String], answers: &[&str]| {
            let (send, lines) = mpsc::channel();
            for answer in answers {
                send.send((*answer).to_owned()).unwrap();
            }
            drop(send);
            Terminal { lines }.choose_model(models).ok()
        };
        assert_eq!(
            pick(&models, &["0", "10", "9"]).as_deref(),
            Some("openai-codex/gpt-6.3-astra")
        );
        assert_eq!(pick(&models, &[""]).as_deref(), Some(""));
        assert_eq!(pick(&models, &["other/id"]).as_deref(), Some("other/id"));
        models.extend(["p/ten".into(), "p/eleven".into()]);
        assert_eq!(
            pick(&models, &["11", "n", "11"]).as_deref(),
            Some("p/eleven")
        );
        assert_eq!(pick(&models, &["N", "P", "10"]).as_deref(), Some("p/ten"));
    }

    #[cfg(unix)]
    #[test]
    fn wizard_only_asks_for_a_missing_model_and_validates_the_choice() {
        let choose = |text: &str, answer: Option<&str>| {
            let (send, lines) = mpsc::channel();
            if let Some(answer) = answer {
                send.send(answer.to_string()).unwrap();
            }
            drop(send);
            let planned = config::parse(text).unwrap();
            lead(
                &planned,
                text.into(),
                &mut Vec::new(),
                Some(&Terminal { lines }),
            )
        };
        // An executable with no modelRoles output, independent of the developer's profile.
        let exe = crate::omp::resolve("true").unwrap();
        let text = file::set_omp_path("", exe.to_str().unwrap()).unwrap();
        assert!(matches!(choose(&text, None), Err(Failure::Refused(_))));
        assert!(matches!(
            choose(&text, Some("alias")),
            Err(Failure::Usage(_))
        ));
        assert_eq!(choose(&text, Some("")).ok().as_ref(), Some(&text));
        let chosen = choose(&text, Some("fake/primary")).ok().unwrap();
        assert_eq!(
            config::parse(&chosen).unwrap().lead.unwrap().model,
            "fake/primary"
        );
        assert_eq!(choose(&chosen, None).ok(), Some(chosen));
    }
}
