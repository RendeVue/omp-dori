//! Remote workers (docs/design/workers.md): another machine, or another OS user, that runs lanes for
//! this hub over OpenSSH. The hub keeps the relays, the lead, the store and every job; a worker runs
//! the same binary in worker mode (`cataly worker serve`), started by its sshd's forced command for
//! each hub connection.
//!
//! - [`mux`]: frames, channels, credit and heartbeat over the one SSH stream.
//! - [`serve`]: the worker side: the forced-command entry and the worker protocol's methods.
//! - [`link`]: the hub side: the `ssh` child, the channel-0 client, and the hub's worker table.
//! - [`attempt`]: the attempt token of each remote OMP start, its record on the worker, its exit
//!   acknowledgement and its reconciliation after a reconnect.
//! - [`workspace`]: allocation and verification of a worker-owned lane directory.
//! - [`enrol`]: keys, the `authorized_keys` line, host-key pins and `tailscale ip`.

pub(crate) mod attempt;
pub(crate) mod enrol;
pub(crate) mod link;
pub(crate) mod mux;
pub(crate) mod serve;
#[cfg_attr(windows, path = "workspace_windows.rs")]
mod workspace;

#[cfg(all(test, unix))]
mod attempt_tests;

use serde::{Deserialize, Serialize};

#[cfg(unix)]
pub(crate) use workspace::{EXEC_ARG as WORKSPACE_EXEC_ARG, run_child as run_workspace_child};

/// Proof of a worker-owned lane workspace allocation.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WorkspaceIdentity {
    /// The lane's key on the worker.
    pub(crate) key: String,
    /// The token in both the allocation receipt and the work directory's attribute.
    pub(crate) token: String,
}

impl std::fmt::Debug for WorkspaceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceIdentity")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Worker protocol major (design 2.2, 2.8): fields are only added within a major. 2: `spawn`
/// requires an attempt token, a spawned channel ends with an `exit` frame, and `attempts`
/// reconciles tokens after a reconnect.
pub(crate) const PROTOCOL: u32 = 2;
/// The command the hub asks for. It does not exist: a server that applies the forced command
/// ignores it, one that runs it instead fails with "not found" (design 2.2).
pub(crate) const MARKER: &str = "cataly-worker-v1";
/// Prefix of a Unix worker's descriptor-verified command launch error.
const WORKSPACE_EXEC_ERROR: &str = "worker workspace launch: ";
/// Longest channel-0 line: up to 8 MiB as base64, plus the managed package licence when uploading.
pub(crate) const LINE_MAX: usize = 12 * 1024 * 1024;
/// Largest file `read` returns and `write` accepts.
pub(crate) const FILE_MAX: u64 = 8 * 1024 * 1024;
/// Remote lanes one worker runs at once, at most.
pub(crate) const LANES_MAX: u32 = 8;

/// Worker protocol methods (design 2.2).
pub(crate) mod method {
    pub(crate) const HELLO: &str = "hello";
    pub(crate) const STATUS: &str = "status";
    pub(crate) const EXEC: &str = "exec";
    pub(crate) const SPAWN: &str = "spawn";
    pub(crate) const SIGNAL: &str = "signal";
    pub(crate) const READ: &str = "read";
    pub(crate) const STAT: &str = "stat";
    pub(crate) const WRITE: &str = "write";
    /// Create a private session directory on a Windows worker.
    pub(crate) const MKDIR_SESSION: &str = "mkdir_session";
    pub(crate) const WORKSPACE: &str = "workspace";
    pub(crate) const SUPERKIT_PREPARE: &str = "superkit_prepare";
    pub(crate) const FORGET: &str = "forget";
    /// A delivery marker in a session file, searched by the same parser on the worker: the hub
    /// confirms every delivery this way, and moving an 8 MiB tail each time would not be light.
    pub(crate) const FIND: &str = "find";
    /// The resume check of a saved session file, by the same parser on the worker.
    pub(crate) const VERIFY: &str = "verify";
    /// The state of attempt tokens after a reconnect: running, reaped or unknown (protocol 2).
    pub(crate) const ATTEMPTS: &str = "attempts";
    /// Hub acknowledgement that these reaped tokens are no longer referenced.
    pub(crate) const FORGET_ATTEMPTS: &str = "forget_attempts";
}

/// Where per-machine work runs (design 2.1): here, or on a worker over its stream. Parsers stay
/// where their callers are; the place only runs bounded commands and moves bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    Local,
    Worker(String),
}

impl Place {
    pub(crate) fn of(worker: Option<&str>) -> Self {
        worker.map_or(Self::Local, |w| Self::Worker(w.to_string()))
    }

    /// `hub`, or the worker's name: where a check ran.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Local => "hub",
            Self::Worker(w) => w,
        }
    }

    /// One bounded command with captured output, as [`crate::sys::command::run`] runs it here.
    pub(crate) async fn run(
        &self,
        spec: &crate::sys::command::Spec<'_>,
    ) -> Result<crate::sys::command::Finished, String> {
        match self {
            Self::Local => crate::sys::command::run(spec)
                .await
                .map_err(|e| e.to_string()),
            Self::Worker(name) => {
                let link = link::connect(name).await?;
                let cwd = spec.cwd.map(|c| c.display().to_string());
                link.exec(spec.argv, cwd.as_deref(), spec.env, spec.timeout)
                    .await
            }
        }
    }
}

/// The prefix of a path on a worker as the hub records it: `worker:<name>:<absolute path>`.
const REMOTE: &str = "worker:";

/// A worker's path as the hub records it.
pub(crate) fn remote_path(worker: &str, path: &str) -> String {
    format!("{REMOTE}{worker}:{path}")
}

/// The worker and its path, when `path` is a worker's.
pub(crate) fn split_remote(path: &std::path::Path) -> Option<(&str, &str)> {
    let text = path.to_str()?.strip_prefix(REMOTE)?;
    let (worker, rest) = text.split_once(':')?;
    (rest.starts_with('/') || windows_absolute(rest)).then_some((worker, rest))
}

fn windows_absolute(path: &str) -> bool {
    let (path, verbatim) = path
        .strip_prefix(r"\\?\")
        .map_or((path, false), |path| (path, true));
    let mut bytes = path.bytes();
    let drive = bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.next() == Some(b':')
        && matches!(bytes.next(), Some(b'\\' | b'/'));
    let unc = if verbatim {
        path.strip_prefix(r"UNC\")
    } else {
        path.strip_prefix(r"\\")
    };
    drive
        || unc.is_some_and(|unc| {
            let mut parts = unc.split('\\');
            parts
                .next()
                .is_some_and(|server| !server.is_empty() && !matches!(server, "." | "?" | ".."))
                && parts.next().is_some_and(|share| !share.is_empty())
        })
}

fn worker_absolute(path: &str, os: &str) -> bool {
    if os == "windows" {
        windows_absolute(path)
    } else {
        path.starts_with('/')
    }
}

/// A stored remote session's parent, using the remote path dialect, not the hub's.
pub(crate) fn remote_parent(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let (worker, file) = split_remote(path)?;
    let slash = if file.starts_with('/') {
        file.rfind('/')
    } else {
        file.rfind(['/', '\\'])
    }?;
    let parent = file.get(..slash)?;
    // Preserve the separator of a filesystem root (`/`, `C:\`, or `\\?\C:\`).
    let end = if parent.is_empty() || parent.ends_with(':') {
        slash + 1
    } else {
        slash
    };
    Some(remote_path(worker, file.get(..end)?).into())
}

#[cfg(test)]
mod remote_path_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn remote_records_use_the_workers_path_dialect() {
        for (file, parent) in [
            ("/var/sessions/live.jsonl", "/var/sessions"),
            (r"/var/sessions/a\b.jsonl", "/var/sessions"),
            (r"\\?\C:\data\sessions\live.jsonl", r"\\?\C:\data\sessions"),
            (r"C:\live.jsonl", r"C:\"),
        ] {
            let recorded = remote_path("box", file);
            assert_eq!(split_remote(Path::new(&recorded)), Some(("box", file)));
            assert_eq!(
                remote_parent(Path::new(&recorded)),
                Some(remote_path("box", parent).into())
            );
        }
        assert_eq!(split_remote(Path::new("worker:box:C:relative")), None);
    }
}

/// The `hello` answer: what the worker is and whether it can run lanes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Hello {
    /// Worker protocol major.
    pub(crate) protocol: u32,
    /// The bridge protocol of the worker's own `cataly`.
    pub(crate) bridge: u64,
    /// The worker's product version.
    pub(crate) version: String,
    pub(crate) os: String,
    pub(crate) arch: String,
    /// `<state>/worker/<hub id>` on the worker.
    pub(crate) root: String,
    /// The worker supports creating and verifying empty lane workspaces.
    pub(crate) empty_workspace: bool,
    /// The worker can prepare and verify the hub's managed Superkit package.
    pub(crate) managed_superkit: bool,
    /// `omp --version`'s first line, or why it failed.
    pub(crate) omp: Probed,
    /// `git --version`'s first line, or why it failed.
    pub(crate) git: Probed,
    /// Why OMP would not load the worker's bridge, if it would not.
    pub(crate) bridge_link: Option<String>,
    /// The bridge socket `CATALY_SOCKET` names for the worker's sessions.
    pub(crate) socket: String,
    /// The absolute path of the worker's own `cataly`, which `cataly worker update` runs; earlier
    /// workers do not report it.
    pub(crate) command: Option<String>,
    /// `HOME`, the XDG base directories and OMP's agent folder as worker mode has them, which
    /// `cataly worker update` hands to the worker's `cataly update`: only those that are set.
    pub(crate) env: std::collections::BTreeMap<String, String>,
}

/// A tool's version line, or why it could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Probed {
    pub(crate) version: Option<String>,
    pub(crate) error: Option<String>,
}

impl Probed {
    /// The version, or the failure as text.
    pub(crate) fn text(&self) -> String {
        match (&self.version, &self.error) {
            (Some(v), _) => v.clone(),
            (None, Some(e)) => format!("unavailable: {e}"),
            (None, None) => "not reported".into(),
        }
    }
}

impl Hello {
    /// Why this worker cannot work with this hub; `None` when it is compatible (design 2.8).
    pub(crate) fn incompatible(&self, name: &str) -> Option<String> {
        if self.protocol != PROTOCOL {
            return Some(format!(
                "incompatible: the cataly on {name} speaks worker protocol {} where this hub speaks \
                 {PROTOCOL}; run cataly update on {name}",
                self.protocol
            ));
        }
        if self.bridge != crate::hub::bridge::PROTOCOL {
            return Some(format!(
                "incompatible: the cataly on {name} speaks bridge protocol {} where this hub speaks \
                 {}; run cataly update on {name}",
                self.bridge,
                crate::hub::bridge::PROTOCOL
            ));
        }
        None
    }
}
