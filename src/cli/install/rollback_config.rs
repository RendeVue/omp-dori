//! Validate the config with the installed rollback candidate's own parser.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::{exit, out};
use crate::config::file;
use crate::sys::command::{self, Exit, KILL_GRACE, Output, Spec};
use crate::sys::fs;
use crate::sys::install::{self, Layout};

/// A private copy is checked by the candidate's own parser, never by starting its hub.
struct ConfigCheck(PathBuf);

impl Drop for ConfigCheck {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            out::error_line(&format!("could not remove {}: {e}", self.0.display()));
        }
    }
}

impl ConfigCheck {
    async fn refusal(&self, binary: &Path, bytes: Option<&[u8]>) -> Result<Option<String>, String> {
        let home = self.0.to_str().ok_or("config staging path is not UTF-8")?;
        let mut argv = vec![
            binary
                .to_str()
                .ok_or("candidate binary path is not UTF-8")?
                .into(),
            "config".into(),
            "check".into(),
        ];
        if let Some(bytes) = bytes {
            let path = self.0.join("config.toml");
            fs::write_atomic(&path, bytes).map_err(|e| e.to_string())?;
            argv.push("--file".into());
            argv.push(
                path.to_str()
                    .ok_or("config check path is not UTF-8")?
                    .into(),
            );
        }
        argv.push("--json".into());
        // With no original file, the candidate checks its implicit defaults in this private root.
        let done = command::run(&Spec {
            argv: &argv,
            cwd: Some(&self.0),
            env: &[
                ("HOME", home),
                ("XDG_CONFIG_HOME", home),
                ("XDG_RUNTIME_DIR", home),
            ],
            timeout: Duration::from_secs(5),
            kill_grace: KILL_GRACE,
            output_cap: 64 * 1024,
            output: Output::Capture,
        })
        .await
        .map_err(|e| format!("the candidate's config check did not run: {e}"))?;
        if done.timed_out || done.pipes_held {
            return Err("the candidate did not produce a usable config check".into());
        }
        // The verdict is the exit code; the report only names what was refused, and a valid file
        // can carry more warnings than the bounded capture keeps.
        if done.success() {
            return match serde_json::from_slice::<CheckReport>(&done.stdout) {
                Ok(report) if !report.valid => {
                    Err("the candidate's config check contradicts its exit status".into())
                }
                Ok(_) => Ok(None),
                Err(_) if done.truncated => Ok(None),
                Err(_) => Err("the candidate did not produce a usable config check".into()),
            };
        }
        if done.exit != Exit::Code(i32::from(exit::FAILED)) {
            return Err("the candidate did not produce a usable config check".into());
        }
        match serde_json::from_slice::<CheckReport>(&done.stdout) {
            // Name unsupported settings, not the file contents that parser errors can quote.
            Ok(report) if !report.valid => Ok(Some(
                report
                    .errors
                    .iter()
                    .map(|error| format!("{:?}", error.path))
                    .collect::<Vec<_>>()
                    .join(", "),
            )),
            Err(_) if done.truncated => Ok(Some("(too many to list)".into())),
            _ => Err("the candidate did not produce a usable config check".into()),
        }
    }
}

#[derive(serde::Deserialize)]
struct CheckReport {
    valid: bool,
    #[serde(default)]
    errors: Vec<CheckError>,
}

#[derive(serde::Deserialize)]
struct CheckError {
    path: String,
}

pub(super) struct RollbackConfig {
    original: file::Snapshot,
}

impl RollbackConfig {
    pub(super) async fn prepare(l: &Layout, path: &Path, binary: &Path) -> Result<Self, String> {
        let original = file::snapshot(path)?;
        fs::ensure_private_dir(&l.staging()).map_err(|e| e.to_string())?;
        let probe = ConfigCheck(install::fresh_staging(l, "config-check")?);
        match probe.refusal(binary, original.bytes.as_deref()).await? {
            None => Ok(Self { original }),
            Some(rejected) => {
                let names = if rejected.is_empty() {
                    "(file)"
                } else {
                    &rejected
                };
                Err(format!(
                    "the candidate cannot read {} (rejected: {names})",
                    path.display()
                ))
            }
        }
    }

    /// The file is still the one the candidate accepted.
    pub(super) fn verify(&self, path: &Path) -> Result<(), String> {
        file::check_unchanged(path, &self.original)
    }
}
