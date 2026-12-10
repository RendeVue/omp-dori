//! Proof items are read at submission: commands run in the work session's directory, and owner
//! items wait for confirmation.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sys::command::{self, Exit, Output, Spec};
use crate::sys::secrets;
use crate::worker::{Place, WorkspaceIdentity, link};

pub(super) mod storage;

const DEFAULT_TIMEOUT: u64 = 30;
// Use the worker exec ceiling for both placements, so an accepted timeout is never clamped.
const MAX_TIMEOUT: u64 = Duration::from_hours(2).as_secs();
const OUTPUT_CAP: u64 = 2 * 1024 * 1024;
const DETAIL: usize = 120;

/// One proof item accepted at open, or an unavailable item read from a stored record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Signal {
    Command {
        argv: Vec<String>,
        #[serde(default)]
        expected_exit: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
        #[serde(default = "default_timeout")]
        timeout: u64,
    },
    Owner {
        text: String,
    },
    #[serde(skip)]
    Unavailable(Value),
}

const fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT
}

/// One proof result. An owner item has not passed until the owner confirms it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Outcome {
    pub(crate) signal: String,
    pub(crate) pass: bool,
    pub(crate) detail: String,
    #[serde(default)]
    pub(crate) owner: bool,
}

fn retired_kind(value: &Value) -> Option<&str> {
    value
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| ["pr_merged", "issue_closed", "file", "web", "pr_policy"].contains(kind))
}

impl Signal {
    pub(super) fn description(&self) -> String {
        match self {
            Self::Unavailable(value) => value.to_string(),
            Self::Command { .. } | Self::Owner { .. } => {
                serde_json::to_string(self).unwrap_or_default()
            }
        }
    }

    fn from_input(value: &Value) -> Result<Self, String> {
        if let Some(kind) = retired_kind(value) {
            return Err(format!(
                "{kind} is no longer supported; use a command or owner check instead"
            ));
        }
        let signal = Self::deserialize(value).map_err(|e| e.to_string())?;
        match &signal {
            Self::Command {
                argv,
                pattern,
                timeout,
                ..
            } => {
                if argv.first().is_none_or(String::is_empty)
                    || argv.iter().any(|a| a.contains('\0'))
                {
                    return Err("argv needs a program and must not contain NUL bytes".into());
                }
                if !(1..=MAX_TIMEOUT).contains(timeout) {
                    return Err(format!(
                        "timeout must be between 1 and {MAX_TIMEOUT} seconds"
                    ));
                }
                if let Some(pattern) = pattern {
                    regex::Regex::new(pattern).map_err(|e| format!("bad pattern: {e}"))?;
                }
            }
            Self::Owner { text } if text.trim().is_empty() => {
                return Err("owner check text must not be blank".into());
            }
            Self::Owner { .. } => {}
            Self::Unavailable(_) => return Err("stored checks are not accepted as input".into()),
        }
        Ok(signal)
    }
}

/// Parses an open's non-empty proof list and reports every invalid item.
pub(crate) fn parse(value: &Value) -> Result<Vec<Signal>, String> {
    let list = value
        .as_array()
        .ok_or("checks must be a list of proof items")?;
    if list.is_empty() {
        return Err("checks must not be empty".into());
    }
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (i, item) in list.iter().enumerate() {
        match Signal::from_input(item) {
            Ok(signal) => out.push(signal),
            Err(e) => errors.push(format!("signal {}: {}", i + 1, excerpt(&e))),
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors.join("; "))
    }
}

/// `text` with token shapes masked, cut; thread text masks the known values once it has cleaned it.
fn excerpt(text: &str) -> String {
    let masked = secrets::mask_shapes(text);
    let mut chars = masked.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut out: String = chars.by_ref().take(DETAIL).collect();
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

/// Git and proof commands use the C locale and do not prompt for Git credentials.
pub(crate) const CLEAN_ENV: [(&str, &str); 2] = [("LC_ALL", "C"), ("GIT_TERMINAL_PROMPT", "0")];

async fn command_check(
    place: &Place,
    cwd: &Path,
    workspace: Option<&WorkspaceIdentity>,
    argv: &[String],
    expected_exit: u8,
    pattern: Option<&str>,
    timeout: u64,
) -> (bool, String) {
    let pattern = match pattern.map(regex::Regex::new).transpose() {
        Ok(re) => re,
        Err(e) => return (false, format!("bad pattern: {e}")),
    };
    let spec = Spec {
        argv,
        cwd: Some(cwd),
        env: &CLEAN_ENV,
        timeout: Duration::from_secs(timeout),
        kill_grace: command::KILL_GRACE,
        output_cap: OUTPUT_CAP,
        output: Output::Capture,
    };
    // An empty workspace runs its command in the directory the worker verified for this session.
    let ran = match (place, workspace) {
        (Place::Worker(name), Some(workspace)) => match link::connect(name).await {
            Ok(link) => link.exec_in_workspace(&spec, workspace).await,
            Err(error) => Err(error),
        },
        _ => place.run(&spec).await,
    };
    let done = match ran {
        Ok(done) => done,
        Err(error) => return (false, error),
    };

    let stdout = String::from_utf8_lossy(&done.stdout);
    let complete = !done.pipes_held && u64::try_from(done.stdout.len()) == Ok(done.stdout_bytes);
    let (pass, status, prefer_stderr) = if done.timed_out {
        (false, format!("no answer within {timeout} s"), true)
    } else if done.cancelled {
        (false, "command cancelled".into(), false)
    } else {
        match done.exit {
            Exit::Code(actual) if actual != i32::from(expected_exit) => (
                false,
                format!("exit {actual}, expected {expected_exit}"),
                true,
            ),
            Exit::Code(_) if pattern.is_some() && !complete => (
                false,
                "stdout incomplete; cannot verify pattern".into(),
                false,
            ),
            Exit::Code(_) if pattern.is_some_and(|p| !p.is_match(&stdout)) => {
                (false, "output does not match".into(), false)
            }
            Exit::Code(actual) => (true, format!("exit {actual}"), false),
            Exit::Signal(signal) => (false, format!("ended by signal {signal}"), true),
            Exit::Unknown => (false, "exit status unknown".into(), false),
        }
    };
    // An incomplete stream may end in the middle of a secret that the masker cannot recognize.
    let detail = if !complete {
        status
    } else if !pass
        && !done.truncated
        && !done.stderr.is_empty()
        && (prefer_stderr || stdout.is_empty())
    {
        format!("{status}: {}", String::from_utf8_lossy(&done.stderr))
    } else if !stdout.is_empty() {
        format!("{status}: {stdout}")
    } else {
        status
    };
    (pass, detail)
}

/// How a stored 0.2.10 `file` check is still proved after the update, so a work session open at
/// the update can finish (new opens refuse `file`): a bare path by its existence (`test -e`, where
/// the session runs); one that also named a hash or a JSON field by the owner.
enum StoredFile {
    Exists(String),
    Owner(String),
}

fn stored_file(value: &Value) -> Option<StoredFile> {
    if value.get("kind").and_then(Value::as_str) != Some("file") {
        return None;
    }
    let path = value.get("path").and_then(Value::as_str)?.to_string();
    Some(
        if ["sha256", "field", "value"]
            .iter()
            .any(|k| value.get(k).is_some())
        {
            StoredFile::Owner(format!("Confirm the stored file check: {value}"))
        } else {
            StoredFile::Exists(path)
        },
    )
}

/// A local path as 0.2.10's `file` check read it: `~/` from the hub's home, else from `cwd`.
fn resolve(path: &str, cwd: &Path) -> std::path::PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => {
            std::env::var_os("HOME").map_or_else(|| cwd.join(path), |h| Path::new(&h).join(rest))
        }
        None => cwd.join(path),
    }
}

/// Reads each proof item live, preserving its place in the list. `workspace` names a verified
/// empty workspace on a worker, whose commands run in that directory.
pub(super) async fn run_all(
    signals: &[Signal],
    place: &Place,
    cwd: &Path,
    workspace: Option<&WorkspaceIdentity>,
) -> Vec<Outcome> {
    let futures = signals.iter().map(|signal| async move {
        let (label, pass, detail, owner) = match signal {
            Signal::Command {
                argv,
                expected_exit,
                pattern,
                timeout,
            } => {
                let program = argv.first().map_or("", String::as_str);
                let label = match place {
                    Place::Local => format!("command {program}"),
                    Place::Worker(_) => format!("command {program} ({})", place.name()),
                };
                let (pass, detail) = command_check(
                    place,
                    cwd,
                    workspace,
                    argv,
                    *expected_exit,
                    pattern.as_deref(),
                    *timeout,
                )
                .await;
                (label, pass, detail, false)
            }
            Signal::Owner { text } => ("owner confirmation".into(), false, text.clone(), true),
            Signal::Unavailable(value) => match stored_file(value) {
                Some(StoredFile::Exists(path)) => {
                    let target = match place {
                        Place::Local => resolve(&path, cwd).display().to_string(),
                        Place::Worker(_) => path.clone(),
                    };
                    let argv = ["test".to_string(), "-e".into(), target];
                    let (pass, detail) =
                        command_check(place, cwd, workspace, &argv, 0, None, DEFAULT_TIMEOUT)
                            .await;
                    (format!("file {path}"), pass, detail, false)
                }
                Some(StoredFile::Owner(text)) => ("owner confirmation".into(), false, text, true),
                None => (
                    "stored check".into(),
                    false,
                    retired_kind(value).map_or_else(
                        || "stored proof is unavailable; use a command or owner check".into(),
                        |kind| {
                            format!(
                                "{kind} is no longer supported; use a command or owner check instead"
                            )
                        },
                    ),
                    false,
                ),
            },
        };
        Outcome {
            signal: excerpt(&label),
            pass,
            detail: excerpt(&detail),
            owner,
        }
    });
    futures_util::future::join_all(futures).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::sys::fs::tests::scratch;

    /// A known value that starts a link in a check's detail is masked once the thread text has cut
    /// the link's query, so the query does not show either.
    #[test]
    fn a_detail_leaves_known_values_to_the_thread_text() {
        secrets::learn("https://hooks.example.test/T1/B1");
        let detail = excerpt("posted https://hooks.example.test/T1/B1?access_token=qq88");
        let shown = crate::lanes::evidence::thread_text(&detail);
        assert_eq!(shown, "posted [masked]");
    }

    #[test]
    fn input_accepts_only_command_and_owner_proof_with_valid_options() {
        let valid = json!([
            {"kind": "command", "argv": ["true"]},
            {"kind": "command", "argv": ["test", ""], "expected_exit": 7, "pattern": "^ok$", "timeout": 7200},
            {"kind": "owner", "text": "Review the screenshot"}
        ]);
        let signals = parse(&valid).unwrap();
        assert!(matches!(
            signals.first(),
            Some(Signal::Command {
                expected_exit: 0,
                timeout: 30,
                ..
            })
        ));
        for bad in [
            json!({"kind": "command", "argv": []}),
            json!({"kind": "command", "argv": ["true"], "pattern": "["}),
            json!({"kind": "command", "argv": ["true"], "expected_exit": 0.5}),
            json!({"kind": "command", "argv": ["true"], "expected_exit": -1}),
            json!({"kind": "command", "argv": ["true"], "timeout": 0}),
            json!({"kind": "command", "argv": ["true"], "timeout": 7201}),
            json!({"kind": "command", "argv": ["true"], "timeout": 1.5}),
            json!({"kind": "owner", "text": "  "}),
            json!({"kind": "owner", "text": "Look", "argv": ["true"]}),
            json!({"kind": "pr_merged", "repo": "o/r", "number": 3}),
            json!({"kind": "issue_closed", "repo": "o/r", "number": 3}),
            json!({"kind": "file", "path": "a.json"}),
            json!({"kind": "web", "url": "https://example.com"}),
            json!({"kind": "pr_policy", "repo": "o/r", "number": 3}),
        ] {
            let error = parse(&json!([valid[0], bad])).unwrap_err();
            assert!(error.contains("signal 2"), "{bad}: {error}");
        }
        assert!(parse(&json!([])).is_err());
        assert!(parse(&json!("merged")).is_err());
    }

    #[tokio::test]
    async fn commands_prove_the_observed_exit_and_stdout_in_the_lane_directory() {
        let dir = scratch("proof-cwd");
        std::fs::write(dir.join("proof.txt"), "ready").unwrap();
        let signals = parse(&json!([
            {"kind": "command", "argv": ["/bin/sh", "-c", "cat proof.txt; exit 7"], "expected_exit": 7, "pattern": "^ready$"},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf ready; exit 7"], "pattern": "^ready$"},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf ready"], "pattern": "^not ready$"},
            {"kind": "owner", "text": "Review the screenshot"}
        ]))
        .unwrap();
        let out = run_all(&signals, &Place::Local, &dir, None).await;
        assert_eq!(
            out.iter().map(|o| (o.pass, o.owner)).collect::<Vec<_>>(),
            [(true, false), (false, false), (false, false), (false, true)]
        );
        assert!(out[0].detail.contains("ready"));
        assert!(out[1].detail.contains("exit 7, expected 0"));
        assert!(out[2].detail.contains("output does not match"));
        assert_eq!(out[3].detail, "Review the screenshot");
    }

    #[tokio::test]
    async fn command_failures_prefer_stderr_without_changing_stdout_checks() {
        let dir = scratch("proof-stderr");
        let signals = parse(&json!([
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf progress; printf error >&2; exit 7"]},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf progress; printf error >&2; kill -TERM $$"]},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf progress; printf error >&2; exec sleep 10"], "timeout": 1},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf progress; printf warning >&2"], "pattern": "^ready$"},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf progress; printf warning >&2; exit 7"], "expected_exit": 7}
        ]))
        .unwrap();
        let out = run_all(&signals, &Place::Local, &dir, None).await;
        assert_eq!(
            out.iter()
                .map(|o| (o.pass, o.detail.as_str()))
                .collect::<Vec<_>>(),
            [
                (false, "exit 7, expected 0: error"),
                (false, "ended by signal 15: error"),
                (false, "no answer within 1 s: error"),
                (false, "output does not match: progress"),
                (true, "exit 7: progress"),
            ]
        );
    }

    #[tokio::test]
    async fn command_diagnostics_omit_incomplete_streams() {
        let dir = scratch("proof-incomplete");
        let oversized = OUTPUT_CAP + 1;
        let signals = parse(&json!([
            {"kind": "command", "argv": ["/bin/sh", "-c", format!("head -c {oversized} /dev/zero; printf error >&2; exit 7")]},
            {"kind": "command", "argv": ["/bin/sh", "-c", format!("head -c {oversized} /dev/zero; printf warning >&2")], "pattern": "^ready$"},
            {"kind": "command", "argv": ["/bin/sh", "-c", format!("printf progress; head -c {oversized} /dev/zero >&2; exit 7")]},
            {"kind": "command", "argv": ["/bin/sh", "-c", format!("head -c {oversized} /dev/zero >&2; exit 7")]}
        ]))
        .unwrap();
        let out = run_all(&signals, &Place::Local, &dir, None).await;
        assert_eq!(
            out.iter()
                .map(|o| (o.pass, o.detail.as_str()))
                .collect::<Vec<_>>(),
            [
                (false, "exit 7, expected 0"),
                (false, "stdout incomplete; cannot verify pattern"),
                (false, "exit 7, expected 0: progress"),
                (false, "exit 7, expected 0"),
            ]
        );
    }

    #[tokio::test]
    async fn timeouts_and_failed_commands_keep_bounded_masked_diagnostics() {
        let dir = scratch("proof-masking");
        let token = format!("ghp_{}", "x".repeat(100));
        let line = format!("{} {token} {}", "a".repeat(72), "z".repeat(160));
        let signals = parse(&json!([
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf '%s' \"$1\"; exit 1", "sh", line]},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf '%s' \"$1\" >&2; exit 1", "sh", line]},
            {"kind": "command", "argv": ["/bin/sh", "-c", "printf waiting; exec sleep 10"], "timeout": 1},
            {"kind": "command", "argv": [dir.join(token)]}
        ]))
        .unwrap();
        let out = run_all(&signals, &Place::Local, &dir, None).await;
        for item in [&out[0], &out[1]] {
            assert!(!item.pass);
            assert!(item.detail.contains("[masked] z"), "{item:?}");
            assert_eq!(item.detail.chars().count(), DETAIL);
        }
        assert!(!out[2].pass && out[2].detail.contains("within 1 s: waiting"));
        assert!(!out[3].pass && !out[3].detail.contains("ghp_"));
    }
}
