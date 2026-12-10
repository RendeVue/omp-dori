//! `update.install` (owner decision 12 as amended, DESIGN 11.3, plan §7): the lead starts
//! `cataly update` when the owner asked for it; nothing installs by itself. The op names the
//! owner's message ([`owner::word`]); a second update while one is under way is refused. The
//! update starts once the lead's reply to that message is posted and the lead is idle, then runs
//! as a process of its own outside the hub, because it stops the hub, switches the binary and
//! starts the hub again, waiting for busy lanes as `cataly update` always does. Its output goes to
//! `<logs>/update.log` after a line naming the owner's message. An update that ends while this hub
//! still runs (held by a busy lane, already the newest, a failure) is told to the owner; one that
//! goes through is announced by the new hub.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::Hub;
use super::owner::{self, CHILD_ENV, Word};
use crate::config::Language;
use crate::sys::command::{self, Exit, KILL_GRACE, Output, PASS_ENV, Spec};
use crate::sys::install::Layout;
use crate::sys::release::RELEASE_KEY_ENV;
use crate::sys::{lock, now_ms};

/// The longest an update is waited for: a download, up to a minute for busy sessions, the switch
/// and the start of the new hub fit well within it.
const UPDATE_WAIT: Duration = Duration::from_mins(30);
/// How much of the log's end is read for its last line.
const LOG_TAIL: u64 = 4096;

/// Accepts the update on the owner's word and starts it once the reply is posted.
pub(crate) async fn install(hub: &Arc<Hub>, input: &Value) -> Result<String, String> {
    let word = owner::word(&hub.store, input).await?;
    let layout = Layout::of_running().ok();
    if layout
        .as_ref()
        .is_some_and(|l| lock::is_held(&l.lock()).unwrap_or(false))
    {
        return Err("an update or install is already running; it runs once".into());
    }
    hub.ending
        .take(format!("an update (asked in {})", word.tag()))?;
    // A Cataly user service stops the hub's own processes with it: the update gets a unit of its
    // own there. The marker, not the environment, says the hub is that service.
    let service =
        cfg!(target_os = "linux") && layout.as_ref().is_some_and(|l| l.service_marker().exists());
    let log = hub.paths.logs_dir.join("update.log");
    owner::record(hub, "update.install", &word, "accepted", false).await;
    let said = format!(
        "update accepted on the owner's message {}. End this turn now: once your reply is posted \
         and you are idle, `cataly update` runs on its own (log: {}). It waits up to a minute for \
         busy lanes, stops the hub, installs the newest release and starts the hub again, which \
         announces the new version; if it does not go through, the owner is told why.",
        word.tag(),
        log.display()
    );
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        let ended = if owner::after_reply(&hub, &word).await {
            run(&word, &log, service).await
        } else {
            Ended::NoReply
        };
        hub.ending.clear();
        let ended = ended.words(hub.config().hub.language);
        owner::record(&hub, "update.install", &word, &ended, true).await;
    });
    Ok(said)
}

/// How an update ended while this hub still ran; the owner is told it in his language. The
/// details are the system's own words.
enum Ended {
    NotStarted(String),
    /// The reply to the owner's message was not posted in time.
    NoReply,
    /// It ended with this status and the hub kept running; the log's last line.
    KeptRunning(i32, String),
    /// It failed with this status; the first line of its errors.
    Failed(i32, String),
    /// It ended without a status, by this (`None`: a signal); the log's last line.
    Stopped(Option<String>, String),
    /// Its end was not seen, for this reason.
    Unseen(String),
    /// No end within [`UPDATE_WAIT`]; the log.
    NoEnd(String),
}

impl Ended {
    fn words(&self, language: Language) -> String {
        let minutes = UPDATE_WAIT.as_secs() / 60;
        match language {
            Language::Korean => match self {
                Self::NotStarted(e) => format!("시작하지 않았습니다: {e}"),
                Self::NoReply => format!("시작하지 않았습니다: {}", owner::no_reply(language)),
                Self::KeptRunning(code, last) => {
                    format!("업데이트가 끝났지만(상태 {code}) 허브는 그대로 실행 중입니다: {last}")
                }
                Self::Failed(code, line) => format!("업데이트가 실패했습니다(상태 {code}): {line}"),
                Self::Stopped(None, last) => format!("업데이트가 신호로 끝났습니다: {last}"),
                Self::Stopped(Some(how), last) => {
                    format!("업데이트가 {how}(으)로 끝났습니다: {last}")
                }
                Self::Unseen(e) => format!("업데이트가 끝났는지 보지 못했습니다: {e}"),
                Self::NoEnd(log) => format!(
                    "{minutes}분 안에 끝나지 않았습니다. 아직 실행 중일 수 있습니다(기록: {log})"
                ),
            },
            Language::English => match self {
                Self::NotStarted(e) => format!("not started: {e}"),
                Self::NoReply => format!("not started: {}", owner::no_reply(language)),
                Self::KeptRunning(code, last) => {
                    format!("the update ended (status {code}) and the hub kept running: {last}")
                }
                Self::Failed(code, line) => format!("the update failed (status {code}): {line}"),
                Self::Stopped(None, last) => format!("the update ended by a signal: {last}"),
                Self::Stopped(Some(how), last) => format!("the update ended by {how}: {last}"),
                Self::Unseen(e) => format!("the update's end was not seen: {e}"),
                Self::NoEnd(log) => {
                    format!("no end seen within {minutes} minutes; it may still run (log: {log})")
                }
            },
        }
    }
}

/// Runs the update to its end and says how it ended; reached only while this hub still runs.
async fn run(word: &Word, log: &Path, service: bool) -> Ended {
    let exe = match crate::sys::install::running_exe() {
        Ok(exe) => exe,
        Err(e) => return Ended::NotStarted(e),
    };
    let head = format!(
        "update started on the owner's message {}: {}\n",
        word.tag(),
        word.text
    );
    if let Err(e) = crate::sys::fs::write_atomic(log, head.as_bytes()) {
        return Ended::NotStarted(e.to_string());
    }
    let env = update_env(|k| std::env::var_os(k));
    let ended = if service {
        systemd(&exe, log, &env).await
    } else {
        plain(&exe, log, &env).await
    };
    match ended {
        Ok(code) => Ended::KeptRunning(code, last_line(log)),
        Err(e) => e,
    }
}

/// The environment the update runs with, read through `var`: the hub's pass-through lists, and
/// the release key a build without one compiled in verifies the download with
/// ([`crate::sys::release::release_key`]). Only the update gets the key; other children do not.
fn update_env(var: impl Fn(&str) -> Option<OsString>) -> Vec<(&'static str, OsString)> {
    PASS_ENV
        .iter()
        .chain(&CHILD_ENV)
        .chain(&[RELEASE_KEY_ENV])
        .filter_map(|k| var(k).map(|v| (*k, v)))
        .collect()
}

/// `systemd-run` for a unit of its own that appends to the log; `--wait` ends with its status.
fn systemd_argv(exe: &Path, log: &Path, at_ms: i64, env: &[(&str, OsString)]) -> Vec<String> {
    let mut argv: Vec<String> = ["systemd-run", "--user", "--wait", "--collect", "--quiet"]
        .map(String::from)
        .into();
    argv.push(format!("--unit=cataly-update-{at_ms}"));
    argv.push(format!(
        "--property=StandardOutput=append:{}",
        log.display()
    ));
    argv.push("--property=StandardError=inherit".into());
    for (name, value) in env {
        argv.push(format!("--setenv={name}={}", value.to_string_lossy()));
    }
    argv.push(exe.display().to_string());
    argv.push("update".into());
    argv
}

/// The update as a transient user unit. Stopping the hub ends this `systemd-run`, not the unit.
async fn systemd(exe: &Path, log: &Path, env: &[(&str, OsString)]) -> Result<i32, Ended> {
    let argv = systemd_argv(exe, log, now_ms(), env);
    let values: Vec<(&str, String)> = env
        .iter()
        .filter(|(name, _)| CHILD_ENV.contains(name))
        .map(|(name, value)| (*name, value.to_string_lossy().into_owned()))
        .collect();
    let own: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let done = command::run(&Spec {
        argv: &argv,
        cwd: None,
        env: &own,
        timeout: UPDATE_WAIT,
        kill_grace: KILL_GRACE,
        output_cap: 16 * 1024,
        output: Output::Capture,
    })
    .await
    .map_err(|e| Ended::NotStarted(e.to_string()))?;
    if done.timed_out {
        return Err(no_end(log));
    }
    match done.exit {
        Exit::Code(code) if code == 0 || done.stderr.is_empty() => Ok(code),
        Exit::Code(code) => Err(Ended::Failed(
            code,
            String::from_utf8_lossy(&done.stderr)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
        )),
        other => Err(Ended::Stopped(Some(format!("{other:?}")), last_line(log))),
    }
}

/// The update in a process group of its own, so the hub's end does not end it.
async fn plain(exe: &Path, log: &Path, env: &[(&str, OsString)]) -> Result<i32, Ended> {
    let open = || {
        std::fs::OpenOptions::new()
            .append(true)
            .open(log)
            .map_err(|e| Ended::NotStarted(format!("{}: {e}", log.display())))
    };
    let mut c = tokio::process::Command::new(exe);
    c.arg("update")
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(open()?)
        .stderr(open()?)
        .process_group(0)
        .kill_on_drop(false);
    let mut child = c.spawn().map_err(|e| Ended::NotStarted(e.to_string()))?;
    match tokio::time::timeout(UPDATE_WAIT, child.wait()).await {
        Ok(Ok(status)) => status
            .code()
            .ok_or_else(|| Ended::Stopped(None, last_line(log))),
        Ok(Err(e)) => Err(Ended::Unseen(e.to_string())),
        Err(_) => Err(no_end(log)),
    }
}

fn no_end(log: &Path) -> Ended {
    Ended::NoEnd(log.display().to_string())
}

/// The log's last non-empty line, from its end only.
fn last_line(log: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let tail = std::fs::File::open(log).and_then(|mut f| {
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL)))?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    });
    match tail {
        Ok(text) => text
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("the log is empty")
            .into(),
        Err(error) => format!("could not read {}: {error}", log.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_the_service_the_update_is_a_waited_unit_with_the_hubs_paths() {
        let env = [("PATH", OsString::from("/bin:/usr/bin"))];
        let argv = systemd_argv(
            Path::new("/opt/cataly"),
            Path::new("/s/logs/update.log"),
            7,
            &env,
        );
        assert_eq!(
            argv,
            [
                "systemd-run",
                "--user",
                "--wait",
                "--collect",
                "--quiet",
                "--unit=cataly-update-7",
                "--property=StandardOutput=append:/s/logs/update.log",
                "--property=StandardError=inherit",
                "--setenv=PATH=/bin:/usr/bin",
                "/opt/cataly",
                "update",
            ]
        );
    }

    #[test]
    fn the_update_gets_the_hubs_release_key_and_nothing_else_new() {
        fn with<'a>(set: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
            move |k| {
                set.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| OsString::from(v))
            }
        }
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let env = update_env(with(&[
            ("PATH", "/bin"),
            ("XDG_STATE_HOME", "/s"),
            ("OPENAI_API_KEY", "sk-unrelated"),
            (RELEASE_KEY_ENV, key),
        ]));
        let names: Vec<&str> = env.iter().map(|(k, _)| *k).collect();
        assert_eq!(names, ["PATH", "XDG_STATE_HOME", RELEASE_KEY_ENV]);
        assert_eq!(env[2].1, key);
        let argv = systemd_argv(Path::new("/opt/cataly"), Path::new("/s/u.log"), 7, &env);
        let setenv = format!("--setenv={RELEASE_KEY_ENV}={key}");
        assert_eq!(argv.iter().filter(|a| **a == setenv).count(), 1);
        assert!(!argv.iter().any(|a| a.contains("OPENAI_API_KEY")));

        let env = update_env(with(&[("PATH", "/bin")]));
        assert_eq!(env, [("PATH", OsString::from("/bin"))]);
        let argv = systemd_argv(Path::new("/opt/cataly"), Path::new("/s/u.log"), 7, &env);
        assert!(!argv.iter().any(|a| a.contains(RELEASE_KEY_ENV)));
    }

    #[test]
    fn the_last_log_line_is_reported() {
        let dir = crate::sys::fs::tests::scratch("update-log");
        let log = dir.join("update.log");
        assert!(last_line(&log).starts_with(&format!("could not read {}:", log.display())));
        std::fs::write(&log, "\n \n").unwrap();
        assert_eq!(last_line(&log), "the log is empty");
        std::fs::write(&log, "started\nheld: lane a is working\n\n").unwrap();
        assert_eq!(last_line(&log), "held: lane a is working");
    }
}
