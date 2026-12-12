//! A global package remains the source of truth. Windows permits a mapped image to
//! move on its volume, but not to be overwritten or deleted by npm or Bun.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use super::{Manager, Package};
use crate::sys::command::{KILL_GRACE, Output, Spec, run};
use crate::sys::fs::{
    check_private_dir, check_transcript_handle, create_private, ensure_private_dir,
    windows_no_reparse, windows_transcript_path,
};
use crate::sys::release::{BINARY_MAX, EXTENSION_MAX, REPORT_TIMEOUT};

/// A project's `node_modules` must never authorize a global install. Keep the ordinary
/// drive-letter spelling for Node and Bun, after comparing canonical identities.
pub(super) fn manager(prefix: &Path) -> Option<Manager> {
    let folder = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    for home in [
        folder("BUN_INSTALL"),
        folder("USERPROFILE").map(|p| p.join(".bun")),
    ]
    .into_iter()
    .flatten()
    {
        if home.join("install/global").canonicalize().ok().as_deref() == Some(prefix) {
            return Some(Manager::Bun { home });
        }
    }
    [
        folder("NPM_CONFIG_PREFIX"),
        folder("APPDATA").map(|p| p.join("npm")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.canonicalize().ok().as_deref() == Some(prefix))
    .map(|prefix| Manager::Npm { prefix })
}

/// Node ships `npm.cmd`, not `npm.exe`. Run its JS entry point directly so even a prefix
/// with spaces or shell metacharacters remains a single argument.
pub(super) fn npm_command(prefix: &Path) -> Vec<String> {
    if let Some(exe) = crate::omp::resolve("npm") {
        return vec![exe.display().to_string()];
    }
    let node = crate::omp::resolve("node").unwrap_or_else(|| prefix.join("node.exe"));
    let script = "node_modules/npm/bin/npm-cli.js";
    let mut cli = prefix.join(script);
    if !cli.is_file()
        && let Some(dir) = node.parent()
    {
        cli = dir.join(script);
    }
    vec![node.display().to_string(), cli.display().to_string()]
}

impl Manager {
    fn images(&self) -> PathBuf {
        match self {
            Self::Npm { prefix } => prefix,
            Self::Bun { home } => home,
        }
        .join(".cataly-images")
    }

    /// An earlier invocation (or an old hub under --no-restart) can keep its mapping
    /// until exit. Reap only our retired names, never a package tree or its cache links.
    pub(super) fn clean_images(&self) {
        let dir = self.images();
        if check_private_dir(&dir).is_err() {
            return;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".retired")) else {
                    continue;
                };
                if id.split('-').count() == 3
                    && id.split('-').all(|s| s.parse::<u64>().is_ok())
                    && entry.file_type().is_ok_and(|ty| ty.is_file())
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let _ = fs::remove_dir(dir);
    }
}

impl Package {
    /// Bun may hard-link an image from its cache. Never write through that link or
    /// change its ACL; require the opened file to belong to the current user.
    pub(crate) fn check_image(&self) -> Result<File, String> {
        let path = self.binary();
        let open = || {
            windows_no_reparse(&path)?;
            let file = File::open(&path)?;
            check_transcript_handle(&file)?;
            Ok::<_, io::Error>(file)
        };
        open().map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Leave an identical, unmapped image at the package path before invoking the
    /// manager. A registry error can then leave the original version in place, and a
    /// running --no-restart hub continues executing its old image. Neither rename
    /// replaces an existing file. Both are on the global installation's volume.
    pub(crate) fn release_image(&self, manager: &Manager) -> Result<(), String> {
        let image = self.check_image()?;
        let (path, _pins) = windows_transcript_path(&self.binary()).map_err(|e| e.to_string())?;
        manager.clean_images();
        let dir = manager.images();
        ensure_private_dir(&dir).map_err(|e| e.to_string())?;
        let id = format!("{}-{}", std::process::id(), crate::sys::unique_stem());
        let copy = dir.join(format!("{id}.part"));
        let retired = dir.join(format!("{id}.retired"));
        let mut output = create_private(&copy).map_err(|e| e.to_string())?;
        let detach = || {
            let len = io::copy(&mut image.take(BINARY_MAX + 1), &mut output)?;
            if len > BINARY_MAX {
                return Err(io::Error::other("package image exceeds its size limit"));
            }
            output.sync_all()?;
            drop(output);
            atomicwrites::move_atomic(&path, &retired)?;
            if let Err(error) = atomicwrites::move_atomic(&copy, &path) {
                atomicwrites::move_atomic(&retired, &path)?;
                return Err(error);
            }
            Ok(())
        };
        detach().map_err(|e| {
            let _ = fs::remove_file(&copy);
            format!("cannot release the running image {}: {e}", path.display())
        })
    }

    /// The updater still embeds the old bridge. Use the installed executable's own
    /// bytes, just as its hub would, including when no hub is being started now.
    pub(crate) async fn refresh_extension(&self) -> Result<(), String> {
        let argv = [self.binary().display().to_string(), "extension".to_string()];
        let done = run(&Spec {
            argv: &argv,
            cwd: None,
            env: &[],
            timeout: REPORT_TIMEOUT,
            kill_grace: KILL_GRACE,
            output_cap: EXTENSION_MAX,
            output: Output::Capture,
        })
        .await
        .map_err(|e| e.to_string())?;
        if !done.success() || done.truncated || done.stdout.is_empty() {
            return Err("the installed package gave no usable extension".into());
        }
        super::windows_extension(self, Some(&done.stdout), true)
    }
}
