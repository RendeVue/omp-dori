//! `cataly <verb>`: parse, send one request to the hub, print the answer as text or `--json`.

mod args;
mod client;
mod home;
mod install;
mod lead;
pub(crate) mod out;
pub(crate) mod setup;
pub(crate) mod setup_discord;
mod setup_voice;
#[cfg(windows)]
mod windows_onboarding;
mod worker;

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config;
use crate::jobs::instant_text;
use crate::proto::{self, Events, JobList, Stats, Status, StatusArea, StatusParams, method};
use crate::store::EventRecord;
use crate::sys::paths::Paths;
use args::{Invocation, Parsed};
use client::{Client, ClientError};

/// Exit statuses, distinct per kind of refusal (COORD req. 75).
pub(crate) mod exit {
    pub(crate) const OK: u8 = 0;
    /// The request was refused or failed.
    pub(crate) const FAILED: u8 = 1;
    /// The command line itself was refused.
    pub(crate) const USAGE: u8 = 2;
    /// No hub answers.
    pub(crate) const NO_HUB: u8 = 3;
    /// A hub already runs.
    pub(crate) const ALREADY_RUNNING: u8 = 4;
    /// A message may or may not have arrived: never send it again (COORD req. 25).
    pub(crate) const IN_DOUBT: u8 = 5;
    /// An install operation was held: nothing changed (IR req. 34).
    pub(crate) const HELD: u8 = 6;
    /// An update or rollback was switched back: the system is as before.
    pub(crate) const SWITCHED_BACK: u8 = 7;
    /// The installation differs from both before and after; the message says what to do.
    pub(crate) const NEEDS_ATTENTION: u8 = 8;
    /// Internal failure: supervision gave up, the store writer failed, or the main loop stalled.
    pub(crate) const INTERNAL: u8 = 70;
}

/// Bound for ordinary calls.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound for `job run`: the longest job time limit plus the kill grace and margin.
const RUN_TIMEOUT: Duration = Duration::from_mins(24 * 60 + 2);

/// Entry point of the binary.
pub(crate) fn main() -> ExitCode {
    #[cfg(windows)]
    if let Some(status) = crate::sys::install::dispatch_windows_entrypoint() {
        return status;
    }
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    #[cfg(windows)]
    if let Some(arg) = first.as_deref().and_then(OsStr::to_str)
        && matches!(
            arg,
            crate::sys::service::SUPERVISE_ARG
                | crate::sys::service::STARTUP_ARG
                | crate::sys::service::ADOPT_ARG
        )
    {
        if args.next().is_some() {
            return ExitCode::from(exit::USAGE);
        }
        let result = if arg == crate::sys::service::STARTUP_ARG {
            crate::sys::install::Layout::of_running()
                .and_then(|layout| crate::sys::service::start_registered(&layout))
        } else if arg == crate::sys::service::ADOPT_ARG {
            install::adopt_onboarding_hub()
        } else {
            crate::sys::service::supervise()
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => ExitCode::from(fail(exit::FAILED, &error)),
        };
    }
    #[cfg(windows)]
    if first.as_deref() == Some(OsStr::new(crate::host::tern::CONSOLE_ARG)) {
        return match crate::sys::command::run_in_terminal(args) {
            Ok(status) => ExitCode::from(
                status
                    .code()
                    .and_then(|n| u8::try_from(n).ok())
                    .unwrap_or(1),
            ),
            Err(error) => ExitCode::from(fail(exit::FAILED, &error)),
        };
    }
    #[cfg(windows)]
    if first.as_deref() == Some(OsStr::new("--internal-bridge-pipe")) {
        let path = match args.next().as_deref() {
            Some(path) if Path::new(path).is_absolute() => Path::new(path).to_path_buf(),
            Some(path) if path.is_empty() => match Paths::from_env() {
                Ok(paths) => paths.socket,
                Err(e) => return ExitCode::from(fail(exit::FAILED, &e.to_string())),
            },
            _ => return ExitCode::from(fail(exit::USAGE, "an absolute control path is required")),
        };
        if args.next().is_some() {
            return ExitCode::from(exit::USAGE);
        }
        let run = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .and_then(|rt| {
                let result = rt.block_on(crate::sys::pipe::bridge(&path));
                rt.shutdown_background();
                result
            });
        return match run {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => ExitCode::from(fail(exit::FAILED, &e.to_string())),
        };
    }
    #[cfg(windows)]
    if first.as_deref() == Some(OsStr::new("--internal-windows-onboarding")) {
        return windows_onboarding::entry(args);
    }
    #[cfg(unix)]
    if first.as_deref() == Some(OsStr::new(crate::worker::WORKSPACE_EXEC_ARG)) {
        let error = crate::worker::run_workspace_child(args);
        return ExitCode::from(fail(exit::FAILED, &error));
    }
    run_cli(first.into_iter().chain(args))
}

fn run_cli(args: impl Iterator<Item = OsString>) -> ExitCode {
    let Ok(words) = args
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    else {
        return ExitCode::from(fail(exit::USAGE, "command arguments must be UTF-8"));
    };
    let parsed = match args::parse(&words) {
        Ok(Invocation::Run(parsed)) => parsed,
        Ok(Invocation::Help(spec)) => {
            out::text(&help(spec, help_language()));
            return ExitCode::from(exit::OK);
        }
        Err(refusal) => {
            out::error_line(&format!("cataly: {refusal}"));
            return ExitCode::from(exit::USAGE);
        }
    };
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            out::error_line(&format!("cataly: {e}"));
            return ExitCode::from(exit::FAILED);
        }
    };
    if parsed.is(&["hub"]) {
        return crate::hub::run(&paths);
    }
    ExitCode::from(match execute(&parsed, &paths) {
        Ok(()) => exit::OK,
        Err(Failure::Usage(m)) => fail(exit::USAGE, &m),
        Err(Failure::Refused(m)) => fail(exit::FAILED, &m),
        Err(Failure::Status(code, m)) => fail(code, &m),
        Err(Failure::Client(ClientError::NoHub)) => fail(
            exit::NO_HUB,
            &format!(
                "the hub is not running (no answer on {})",
                paths.socket.display()
            ),
        ),
        Err(Failure::Client(e)) => fail(exit::FAILED, &e.to_string()),
    })
}

fn fail(code: u8, message: &str) -> u8 {
    out::error_line(&format!("cataly: {message}"));
    code
}

enum Failure {
    Usage(String),
    Refused(String),
    /// A command-specific exit status and its message.
    Status(u8, String),
    Client(ClientError),
}

impl From<ClientError> for Failure {
    fn from(e: ClientError) -> Self {
        Self::Client(e)
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value).map_err(|e| Failure::Refused(format!("unexpected reply: {e}")))
}

fn execute(p: &Parsed, paths: &Paths) -> Result<(), Failure> {
    let as_json = p.flag("--json");
    if p.is(&["config", "check"]) {
        return config_check(
            p.value("--file").map(Path::new),
            &paths.config_file,
            as_json,
        );
    }
    if p.is(&["setup"]) {
        owner_only(paths)?;
        return setup::run(p, paths, as_json);
    }
    if matches!(
        p.spec.path,
        ["install" | "update" | "rollback" | "uninstall"]
            | ["service", _]
            | ["worker", "add" | "init"]
    ) {
        owner_only(paths)?;
    }
    if let Some(done) = worker::local(p, paths) {
        return done;
    }
    if p.is(&["status"])
        && p.flag("--install")
        && (!p.args.is_empty() || p.flag("--all") || p.value("--dialog").is_some())
    {
        return Err(Failure::Usage(
            "--install cannot be combined with a status area, --all or --dialog".into(),
        ));
    }
    if let Some(done) = install::run(p, paths) {
        return done;
    }
    let mut hub = Client::connect(&paths.socket)?;
    if let Some(done) = owner_verbs(p, &mut hub, as_json) {
        return done;
    }
    if let Some(done) = worker::remote(p, &mut hub, as_json) {
        return done;
    }
    match p.spec.path {
        ["status"] | ["chat", "status"] => status(p, &mut hub, paths, as_json)?,
        ["events"] => events(p, &mut hub, as_json)?,
        ["job", "run"] => {
            let reply = hub.call(
                method::JOB_RUN,
                json!({ "name": p.args.first() }),
                RUN_TIMEOUT,
            )?;
            if as_json {
                out::json(&reply);
            } else {
                let events: Events = decode(reply)?;
                if events.events.is_empty() {
                    out::line("dry run done; no events (nothing changed)");
                }
                for e in &events.events {
                    print_event(e);
                }
            }
        }
        ["config", "reload"] => {
            let reply = hub.call(method::CONFIG_RELOAD, json!({}), CALL_TIMEOUT)?;
            if as_json {
                out::json(&reply);
            } else {
                let r: proto::Reloaded = decode(reply)?;
                out::line(&format!("config applied: {} jobs", r.jobs));
            }
        }
        other => {
            return Err(Failure::Usage(format!(
                "'{}' is not handled here",
                other.join(" ")
            )));
        }
    }
    Ok(())
}

/// Commands that act locally with the owner's authority first ask the hub who calls (DESIGN 8):
/// inside a session they are refused. With no hub to ask, a caller that carries a session's launch
/// token is refused too (fail closed); anyone else is the owner.
fn owner_only(paths: &Paths) -> Result<(), Failure> {
    let role = match Client::connect(&paths.socket) {
        Ok(mut hub) => hub
            .call(method::WHOAMI, json!({}), CALL_TIMEOUT)
            .ok()
            .and_then(|v| v.get("role").and_then(Value::as_str).map(str::to_string)),
        Err(ClientError::Unsafe(e)) => return Err(Failure::Refused(e)),
        Err(_) => None,
    };
    match role.as_deref() {
        Some("owner") => Ok(()),
        None if client::launch_token().is_none() => Ok(()),
        Some(other) => Err(Failure::Refused(format!(
            "only the owner may run this; it runs inside a Cataly session ({other})"
        ))),
        None => Err(Failure::Refused(
            "only the owner may run this; it runs inside a Cataly session and no hub confirms \
             otherwise"
                .into(),
        )),
    }
}

fn events(p: &Parsed, hub: &mut Client, as_json: bool) -> Result<(), Failure> {
    if let Some(id) = p.value("--body") {
        return event_body(p, hub, id);
    }
    let mut params = proto::EventsParams::default();
    if let Some(after) = p.value("--after") {
        params.after = Some(
            after
                .parse()
                .map_err(|_| Failure::Usage(format!("--after: '{after}' is not an event id")))?,
        );
    }
    if let Some(since) = p.value("--since") {
        params.since_ms = Some(since_ms(since).ok_or_else(|| {
            Failure::Usage(format!("--since: '{since}' is neither a duration like 10m nor an instant like 2026-11-25T08:00:00Z"))
        })?);
    }
    if let Some(limit) = p.value("--limit") {
        params.limit = Some(
            limit
                .parse()
                .map_err(|_| Failure::Usage(format!("--limit: '{limit}' is not a number")))?,
        );
    }
    if p.flag("--follow") {
        return follow_events(hub, params, as_json, &mut std::io::stdout().lock());
    }
    let print = |value: Value| {
        if as_json {
            out::json(&value);
        } else if let Ok(e) = serde_json::from_value::<EventRecord>(value) {
            print_event(&e);
        }
    };
    let reply = hub.call(
        method::EVENTS_SINCE,
        serde_json::to_value(&params).unwrap_or_default(),
        CALL_TIMEOUT,
    )?;
    let events: Events = decode(reply)?;
    if let Some(after) = events.more {
        out::error_line(&format!(
            "event list cut to fit the reply limit; read omitted events with `cataly events --after {after}`"
        ));
    }
    events
        .events
        .into_iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .for_each(print);
    Ok(())
}

fn follow_events(
    hub: &mut Client,
    mut params: proto::EventsParams,
    as_json: bool,
    output: &mut impl std::io::Write,
) -> Result<(), Failure> {
    let mut print = |value: Value| {
        let written = if as_json {
            out::write_json(output, &value)
        } else if let Ok(e) = serde_json::from_value::<EventRecord>(value) {
            write_event(output, &e)
        } else {
            Ok(())
        };
        match written {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
            Err(e) => Err(Failure::Refused(format!("stdout: {e}"))),
        }
    };
    let history = if params.after.is_none()
        && let Some(since) = params.since_ms
    {
        // Fix the end of history before querying the time range. Anything committed
        // after that ID must come through the follow cursor, even if its timestamp
        // does not match `since`.
        let latest: Events = decode(
            hub.call(
                method::EVENTS_SINCE,
                serde_json::to_value(proto::EventsParams {
                    limit: Some(1),
                    ..Default::default()
                })
                .unwrap_or_default(),
                CALL_TIMEOUT,
            )?,
        )?;
        let through = latest.events.last().map_or_else(
            // A byte-limited latest page with limit=1 can omit its only event.
            || latest.more.map_or(0, |after| after.saturating_add(1)),
            |e| e.id,
        );
        // Following has no total limit. Find just the first matching ID and let the
        // stream print the whole range, including anything committed during these calls.
        params.limit = Some(1);
        let past: Events = decode(hub.call(
            method::EVENTS_SINCE,
            serde_json::to_value(&params).unwrap_or_default(),
            CALL_TIMEOUT,
        )?)?;
        params.after = Some(
            past.events
                .first()
                .map_or(through, |e| (e.id - 1).min(through)),
        );
        Some((through, since))
    } else {
        None
    };
    let follow = proto::EventsParams {
        after: params.after,
        since_ms: None,
        limit: None,
    };
    hub.follow(
        method::EVENTS_FOLLOW,
        serde_json::to_value(&follow).unwrap_or_default(),
        |value| {
            if let Some((through, since)) = history
                && value
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id <= through)
                && value
                    .get("at_ms")
                    .and_then(Value::as_i64)
                    .is_some_and(|at| at < since)
            {
                return Ok(true);
            }
            print(value)
        },
    )
}

fn event_body(p: &Parsed, hub: &mut Client, id: &str) -> Result<(), Failure> {
    if p.flag("--json")
        || p.flag("--follow")
        || ["--after", "--since", "--limit"]
            .iter()
            .any(|flag| p.value(flag).is_some())
    {
        return Err(Failure::Usage(
            "--body cannot be combined with listing or following flags".into(),
        ));
    }
    let id = id
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| Failure::Usage(format!("--body: '{id}' is not an event id")))?;
    out::text(&read_text(hub, method::EVENTS_BODY, |offset, revision| {
        json!(proto::EventBodyParams {
            id,
            offset,
            revision: revision.map(str::to_string)
        })
    })?);
    Ok(())
}

fn read_text(
    hub: &mut Client,
    method: &str,
    params: impl Fn(usize, Option<&str>) -> Value,
) -> Result<String, Failure> {
    let mut body = String::new();
    let mut offset = 0;
    let mut revision: Option<String> = None;
    loop {
        let response: proto::TextPage =
            decode(hub.call(method, params(offset, revision.as_deref()), CALL_TIMEOUT)?)?;
        if let Some(expected) = &revision {
            if response.revision != *expected {
                return Err(Failure::Refused(
                    "text changed during the read; start again".into(),
                ));
            }
        } else {
            revision = Some(response.revision);
        }
        body.push_str(&response.text);
        match response.next {
            Some(next) if next > offset && next == body.len() => offset = next,
            Some(_) => return Err(Failure::Refused("unexpected text page offset".into())),
            None => return Ok(body),
        }
    }
}

/// `10m`-style durations count back from now; anything else must be an instant with an offset.
fn since_ms(text: &str) -> Option<i64> {
    if let Some(d) = config::parse_duration(text) {
        return Some(crate::sys::now_ms().saturating_sub(crate::jobs::duration_ms(d)));
    }
    text.parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

fn config_check(file: Option<&Path>, default_file: &Path, as_json: bool) -> Result<(), Failure> {
    let (path, result) = match file {
        Some(path) => (path, config::load_required(path)),
        None => (default_file, config::load(default_file)),
    };
    match result {
        Ok(c) => {
            let mut soon: Vec<String> = c
                .jobs
                .values()
                .filter_map(|j| match &j.trigger {
                    config::Trigger::Once { at } => {
                        let left = at.as_millisecond() - crate::sys::now_ms();
                        (left > 0 && left < 120_000)
                            .then(|| format!("jobs.{}.at is less than two minutes away", j.name))
                    }
                    _ => None,
                })
                .collect();
            // Only reported: `config check` never writes the file.
            soon.extend(c.obsolete_hold().iter().map(|p| config::obsolete_notice(p)));
            soon.extend(c.retired.iter().map(|p| config::retired_notice(p)));
            let cataly_threads = c.lead_takes_lane_threads();
            soon.extend(c.lanes.quiet_posts.iter().map(|p| {
                if cataly_threads {
                    format!(
                        "{p} is ignored and can be deleted: with work_threads = \"cataly\" the hub \
                         posts no work session text in its thread; Cataly hears it and decides"
                    )
                } else {
                    format!(
                        "{p} no longer keeps lane text out of its thread: reports and last words \
                         now post there at once; it is ignored and can be deleted"
                    )
                }
            }));
            if c.fallback.is_some() {
                soon.push(
                    "fallback still reaches OMP in this version only: move it to OMP's \
                     retry.modelFallback, retry.fallbackOn, retry.fallbackChains and \
                     retry.fallbackRevertPolicy, then delete [fallback]"
                        .to_string(),
                );
            }
            soon.extend(c.alias_warnings);
            soon.extend(c.sessions.limit_warning());
            // A panel image the hub cannot use falls back to the embedded one; the file is still
            // valid configuration.
            soon.extend(crate::jobs::ops::media::warnings(&c.ops));
            if let config::voice::VoiceConfig::Refused(errors) = &c.voice {
                soon.push(format!("voice stays off: {}", config::describe(errors)));
            }
            if as_json {
                out::json(&json!({
                    "valid": true, "file": path.display().to_string(), "jobs": c.jobs.len(),
                    "destinations": c.destinations.len(), "warnings": soon,
                }));
            } else {
                out::line(&format!(
                    "config valid: {} ({} jobs, {} destinations)",
                    path.display(),
                    c.jobs.len(),
                    c.destinations.len()
                ));
                for w in &soon {
                    out::line(&format!("warning: {w}"));
                }
            }
            Ok(())
        }
        Err(errors) => {
            if as_json {
                let list: Vec<Value> = errors
                    .iter()
                    .map(|e| json!({"path": e.path, "message": e.message}))
                    .collect();
                out::json(
                    &json!({ "valid": false, "file": path.display().to_string(), "errors": list }),
                );
            } else {
                for e in &errors {
                    out::error_line(&format!("{e}"));
                }
            }
            Err(Failure::Refused(format!(
                "config invalid: {} error(s) in {}",
                errors.len(),
                path.display()
            )))
        }
    }
}

fn duration_text(seconds: i64) -> String {
    let (d, h, m) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    match (d, h, m) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h{m}m"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

/// The owner's language from the config file; the default when it is absent or invalid.
pub(super) fn owner_language(paths: &Paths) -> config::Language {
    config::load(&paths.config_file)
        .map_or(config::Config::default().hub.language, |c| c.hub.language)
}

/// The language of `--help`: the config file's `[hub] language` when one is readable, English
/// otherwise.
fn help_language() -> config::Language {
    Paths::from_env()
        .ok()
        .filter(|p| p.config_file.exists())
        .and_then(|p| config::load(&p.config_file).ok())
        .map_or(config::Language::English, |c| c.hub.language)
}

/// Usage for one command, or for all, in `language` where that command has its own text.
fn help(spec: Option<&args::Spec>, language: config::Language) -> String {
    spec.and_then(|s| install::help_summary(language, s.path).map(|t| args::usage_saying(s, t)))
        .unwrap_or_else(|| args::usage(spec))
}

fn status(p: &Parsed, hub: &mut Client, paths: &Paths, as_json: bool) -> Result<(), Failure> {
    let typed = if p.is(&["chat", "status"]) {
        "chat"
    } else {
        p.args.first().map_or("hub", String::as_str)
    };
    // `lead` and `lanes` name the chat and work areas on the wire only.
    let area = Some(typed)
        .filter(|t| !matches!(*t, "lead" | "lanes"))
        .and_then(|t| serde_json::from_value::<StatusArea>(json!(t)).ok())
        .ok_or_else(|| {
            Failure::Usage(format!(
                "unknown status area '{typed}'; see cataly status --help"
            ))
        })?;
    let key = p.args.get(1).cloned();
    let all = p.flag("--all");
    let dialog = p.value("--dialog").map(str::to_string);
    if (key.is_some() || all || dialog.is_some()) && area != StatusArea::Lanes {
        return Err(Failure::Usage(
            "only status work takes a key, --all or --dialog".into(),
        ));
    }
    if p.value("--prefix").is_some() {
        return Err(Failure::Usage("--prefix requires status --install".into()));
    }
    if dialog.is_some() && (key.is_none() || all) {
        return Err(Failure::Usage(
            "--dialog requires one work session key, without --all".into(),
        ));
    }
    let params = StatusParams {
        area,
        key,
        all,
        summary: area == StatusArea::Hub && !as_json,
        dialog,
        offset: 0,
        revision: None,
    };
    if params.dialog.is_some() {
        out::line(&read_text(hub, method::STATUS, |offset, revision| {
            json!(StatusParams {
                offset,
                revision: revision.map(str::to_string),
                ..params.clone()
            })
        })?);
        return Ok(());
    }
    let reply = hub.call(method::STATUS, json!(params), CALL_TIMEOUT)?;
    match area {
        StatusArea::Hub => show(reply, as_json, |s: Status| {
            print_status(&s, owner_language(paths));
        }),
        StatusArea::Lead => show(reply, as_json, |v: Value| lead::print_view(&v)),
        StatusArea::Lanes => show(reply, as_json, |rows: Vec<Value>| print_lanes(&rows)),
        StatusArea::Discord | StatusArea::Telegram | StatusArea::Slack => {
            show(reply, as_json, |v: Value| lead::print_relay(typed, &v))
        }
        StatusArea::Voice => show(reply, as_json, |v: Value| print_voice(&v)),
        StatusArea::Workers => show(reply, as_json, |list: proto::WorkerList| {
            if list.workers.is_empty() {
                out::line("no workers configured");
            }
            for w in &list.workers {
                out::line(&worker::describe(w));
            }
        }),
        StatusArea::Jobs => show(reply, as_json, |list: JobList| print_jobs(&list)),
        StatusArea::Stats => show(reply, as_json, |s: Stats| print_stats(&s)),
    }
}

fn print_status(s: &Status, language: config::Language) {
    out::line(&format!(
        "hub {} running, pid {}, up {}",
        s.version,
        s.pid,
        duration_text(s.uptime_s)
    ));
    out::line(&format!("socket   {}", s.socket));
    out::line(&format!("state    {}", s.state_dir));
    match &s.config_error {
        None => out::line(&format!("config   {}", s.config_file)),
        Some(e) => out::line(&format!(
            "config   {} NOT APPLIED (previous config in force): {e}",
            s.config_file
        )),
    }
    out::line(&format!(
        "jobs     {} configured, {} running",
        s.jobs, s.jobs_running
    ));
    out::line(&format!("events   last id {}", s.last_event_id));
    match &s.omp {
        Some(r) => out::line(&format!("omp      {}", r.summary())),
        None => out::line("omp      not probed yet"),
    }
    if let Some(why) = &s.sessions_refused {
        out::line(&format!("sessions refused: {why}"));
    }
    if let Some(summary) = &s.summary {
        out::line(summary);
    } else if let Some(lead) = &s.lead {
        out::line(&format!("Cataly   {lead}"));
    }
    if s.lead.is_none() {
        out::line(
            "Cataly   no chat model configured: messages wait; set one with cataly setup --model provider/id",
        );
    }
    for report in &s.tools {
        lead::print_tools(report);
    }
    if s.task_restarts > 0 || s.panics > 0 {
        out::line(&format!(
            "tasks    {} restarts, {} panics",
            s.task_restarts, s.panics
        ));
    }
    for w in &s.workers {
        out::line(&format!("worker   {}", worker::describe(w)));
    }
    for w in &s.workers {
        if let Some((_, note)) = w.standing_note(&s.version, language) {
            out::line(&note);
        }
    }
}

fn print_lanes(rows: &[Value]) {
    let now = crate::sys::now_ms();
    let suffix = if rows.len() == 1 { "" } else { "s" };
    out::line(&format!("{} work session{suffix}", rows.len()));
    for row in rows {
        let field = |key| lead::text(row, key);
        let key = field("key");
        if row["state"] == "damaged" {
            out::line(&format!("{key}  unknown (record damaged)"));
            continue;
        }
        let report = if let Some(error) = row["report_error"].as_str() {
            format!("report read failed: {error}")
        } else {
            let report = &row["last_report"];
            report["at_ms"].as_i64().map_or_else(
                || "no report".into(),
                |at| format!("{}: {}", instant_text(at), lead::text(report, "text")),
            )
        };
        let minutes = row["opened_ms"]
            .as_i64()
            .map_or(0, |at| (now - at) / 60_000);
        let progress = lead::progress_text(&row["progress"])
            .map_or_else(String::new, |progress| format!(" | {progress}"));
        out::line(&format!(
            "{key} [{}] {} | {minutes}m | agent {} | goal {} | approvals {}{progress} | {report}",
            field("thread"),
            field("summary"),
            field("agent"),
            field("goal"),
            field("approvals"),
        ));
        for detail in ["status", "delivery_doubt"] {
            if let Some(text) = row[detail].as_str() {
                out::line(&format!("  {text}"));
            }
        }
        if let Some(dialogs) = row["dialogs"].as_array() {
            for dialog in dialogs {
                out::line(&format!("  dialog {dialog}"));
            }
        }
    }
}

/// Work-session controls for when the owner cannot reach Cataly or use a question card.
fn lane_recovery(hub: &mut Client, p: &Parsed, op: &str, as_json: bool) -> Result<(), Failure> {
    let key = p.args.first();
    let params = if op == "interrupt" {
        json!({ "op": op, "key": key, "revision": p.value("--revision") })
    } else {
        let text = p
            .args
            .get(2)
            .ok_or_else(|| Failure::Usage("missing answer".into()))?;
        let answer: Value = serde_json::from_str(text)
            .map_err(|e| Failure::Usage(format!("the answer is not JSON: {e}")))?;
        json!({ "op": op, "key": key, "dialog": p.args.get(1), "answer": answer })
    };
    let value = hub.call(method::LANE, params, Duration::from_secs(240))?;
    show(value, as_json, |text: String| out::line(&text))
}

fn work_subagents(hub: &mut Client, p: &Parsed, as_json: bool) -> Result<(), Failure> {
    let reply = hub.call(
        method::LANE,
        json!({ "op": "subagents", "key": p.args.first() }),
        CALL_TIMEOUT,
    )?;
    show(reply, as_json, |roster: Vec<proto::WorkSubagent>| {
        if roster.is_empty() {
            out::line("no active subagents");
        }
        for subagent in roster {
            out::line(&crate::jobs::event::one_line(
                &format!("{}  {}  {}", subagent.id, subagent.agent, subagent.status),
                240,
            ));
        }
    })
}

fn voice_reply(hub: &mut Client, p: &Parsed, as_json: bool) -> Result<(), Failure> {
    let reply = hub.call(
        method::VOICE_REPLY,
        json!({
            "request": p.args.first(),
            "reply": p.args.get(1),
            "subject": p.value("--subject"),
        }),
        CALL_TIMEOUT,
    )?;
    show(reply, as_json, |v: Value| {
        let action = if v.get("posted").and_then(Value::as_bool) == Some(true) {
            "posted"
        } else {
            "queued"
        };
        out::line(&format!("reply {action} for {}", lead::text(&v, "request")));
    })
}

fn print_voice(v: &Value) {
    let field = |k| lead::text(v, k);
    let activity = if v.get("activity").is_some_and(Value::is_string) {
        "activity"
    } else {
        "state"
    };
    out::line(&format!("voice    {}", field(activity)));
    if v.get("reason").is_some_and(|r| !r.is_null()) {
        out::line(&format!("reason   {}", field("reason")));
    }
    for k in [
        "provider",
        "transport",
        "held",
        "call",
        "present",
        "replies_waiting",
    ] {
        if v.get(k).is_some() {
            out::line(&format!("{k:<8} {}", field(k)));
        }
    }
    if let Some(t) = v.get("today").filter(|t| t.is_object()) {
        out::line(&format!(
            "today    {} s speech, {} sessions, {:.2} USD",
            t["speech_seconds"].as_f64().unwrap_or(0.0).round(),
            t["sessions"],
            t["spend_usd"].as_f64().unwrap_or(0.0)
        ));
    }
}

/// Recovery and specialised owner verbs; `None` for anything else.
fn owner_verbs(p: &Parsed, hub: &mut Client, as_json: bool) -> Option<Result<(), Failure>> {
    if let Some(done) = lead::verbs(p, hub, as_json) {
        return Some(done);
    }
    if let Some(done) = lead::relay_verbs(p, hub, as_json) {
        return Some(done);
    }
    let result = match p.spec.path {
        ["health"] => health(hub, as_json),
        ["work", op @ ("interrupt" | "answer")] => lane_recovery(hub, p, op, as_json),
        ["work", "subagents"] => work_subagents(hub, p, as_json),
        ["voice", "reply"] => voice_reply(hub, p, as_json),
        ["pr", "list"] => hub
            .call(method::PR_LIST, json!({}), CALL_TIMEOUT)
            .map_err(Failure::from)
            .and_then(|v| {
                show(v, as_json, |l: proto::PrList| {
                    if l.prs.is_empty() {
                        out::line("no pull requests followed");
                    }
                    for pr in &l.prs {
                        let error = pr
                            .error
                            .as_deref()
                            .map_or_else(String::new, |e| format!("  error: {e}"));
                        let lane = pr.lane.as_deref().map_or_else(String::new, |l| {
                            let thread = pr.thread.as_deref().unwrap_or("its own");
                            format!("  work session {l}, thread {thread}")
                        });
                        out::line(&format!(
                            "{:<32} {:<12} {:<8} since {}{lane}{error}",
                            pr.pr,
                            pr.job,
                            pr.state,
                            instant_text(pr.since_ms)
                        ));
                    }
                })
            }),
        _ => return None,
    };
    Some(result)
}

/// Prints a reply as JSON, or decodes it and prints it as text.
fn show<T: serde::de::DeserializeOwned>(
    value: Value,
    as_json: bool,
    print: impl FnOnce(T),
) -> Result<(), Failure> {
    if as_json {
        out::json(&value);
        return Ok(());
    }
    print(decode(value)?);
    Ok(())
}

fn health(hub: &mut Client, as_json: bool) -> Result<(), Failure> {
    let reply = hub.call(method::HEALTH, json!({}), CALL_TIMEOUT)?;
    let report: proto::Health = decode(reply.clone())?;
    if as_json {
        out::json(&reply);
    } else {
        for c in &report.checks {
            let ignored = if report.ignored.contains(&c.name) {
                " (ignored)"
            } else {
                ""
            };
            let next = c
                .next
                .as_deref()
                .map_or_else(String::new, |n| format!("; next: {n}"));
            let name = if c.name == "lead" { "Cataly" } else { &c.name };
            out::line(&format!(
                "{:<5} {:<24} {}{next}{ignored}",
                c.level.to_uppercase(),
                name,
                c.detail
            ));
        }
    }
    if report.warn {
        return Err(Failure::Refused("health: warnings remain".into()));
    }
    Ok(())
}

fn mib(bytes: u64) -> String {
    format!(
        "{}.{} MiB",
        bytes / 1_048_576,
        bytes % 1_048_576 * 10 / 1_048_576
    )
}

fn print_stats(s: &Stats) {
    let mut memory = s.rss_bytes.map_or_else(|| "unavailable".into(), mib);
    if let Some(anon) = s.anon_bytes {
        let _ = write!(memory, ", {} of it its own data", mib(anon));
    }
    if let Some(private) = s.private_commit_bytes {
        let _ = write!(memory, " working set, {} private commit", mib(private));
    }
    out::line(&format!("hub memory      {memory}"));
    if let Some(m) = &s.host_memory {
        let mut line = format!(
            "host memory     {} available of {}",
            mib(m.available),
            mib(m.total)
        );
        if let Some(limit) = m.cgroup_limit {
            let _ = write!(line, ", cgroup limit {}", mib(limit));
        }
        out::line(&line);
    }
    if let Some(l) = &s.host_load {
        out::line(&format!(
            "host load       {:.2} {:.2} {:.2} on {} cores",
            l.one, l.five, l.fifteen, l.cores
        ));
    }
    if let Some(percent) = s.host_cpu_busy_percent {
        out::line(&format!("host CPU        {percent:.1}% busy"));
    }
    if let Some(d) = &s.state_disk {
        out::line(&format!(
            "state disk      {} free of {}",
            mib(d.available),
            mib(d.total)
        ));
    }
    for (name, lat) in [
        ("control request", &s.control_latency),
        ("store commit", &s.store_commit_latency),
    ] {
        match lat {
            Some(l) => out::line(&format!(
                "{name:<15} p50 {} us, p99 {} us, max {} us over {} samples",
                l.p50_us, l.p99_us, l.max_us, l.count
            )),
            None => out::line(&format!("{name:<15} no samples yet")),
        }
    }
}

fn print_jobs(list: &JobList) {
    if list.jobs.is_empty() {
        out::line("no jobs configured");
        return;
    }
    for j in &list.jobs {
        let due = j.next_due_ms.map_or_else(|| "-".into(), instant_text);
        let outcome = j
            .last_run
            .as_ref()
            .and_then(|r| r.outcome.clone())
            .unwrap_or_else(|| "-".into());
        let mut line = format!(
            "{:<20} {:<6} {:<20} next {due}  last {outcome}",
            j.name, j.kind, j.state
        );
        if j.dry_run {
            line.push_str("  [dry run]");
        }
        if j.needs_ack {
            line.push_str("  [needs --ack]");
        }
        if j.skipped > 0 {
            let _ = write!(line, "  skipped {}", j.skipped);
        }
        if j.error_streak > 0 {
            let _ = write!(line, "  errors {}", j.error_streak);
        }
        out::line(&line);
    }
}

fn print_event(e: &EventRecord) {
    let _ = write_event(&mut std::io::stdout().lock(), e);
}

fn write_event(output: &mut impl std::io::Write, e: &EventRecord) -> std::io::Result<()> {
    let mut marks = String::new();
    if e.urgent {
        marks.push_str(" urgent");
    }
    if e.dry {
        marks.push_str(" dry");
    }
    out::write_line(
        output,
        &format!(
            "#{} {} {:<9}{marks} {}",
            e.id,
            instant_text(e.at_ms),
            e.severity,
            e.text
        ),
    )?;
    if e.body.is_some() || crate::jobs::event::submitted_proof(e).is_some() {
        out::write_line(output, &format!("    body: cataly events --body {}", e.id))?;
    } else if let Some(path) = &e.body_path {
        out::write_line(output, &format!("    body: {path}"))?;
    }
    Ok(())
}
