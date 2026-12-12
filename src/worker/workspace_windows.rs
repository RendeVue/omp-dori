//! NTFS workspace allocation and launch. The worker owns the child directly; the verified
//! directory chain stays open without delete sharing until the owned process has been reaped.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use super::WorkspaceIdentity;
use crate::sys::fs::{self as private, pin_workspace_dir};

#[path = "workspace_common.rs"]
mod common;

use common::{LANES, RECEIPT, STAGING, TOKEN_LEN, WORK, random_token, valid_token};
pub(super) use common::{Params, open_verified, resolve};

const ROOT_RECEIPT: &str = ".workspace-root";

pub(super) struct Directory {
    pub(super) cwd: PathBuf,
    _pins: Vec<File>,
    launch: Option<File>,
}

pub(super) fn check_support(root: &Path) -> Result<(), String> {
    let disk = root
        .ancestors()
        .last()
        .and_then(Path::to_str)
        .ok_or("worker root has no local drive")?;
    let mut name = String::new();
    winsafe::GetVolumeInformation(
        Some(disk.strip_prefix(r"\\?\").unwrap_or(disk)),
        None,
        None,
        None,
        None,
        Some(&mut name),
    )
    .map_err(|e| format!("checking worker volume: {e}"))?;
    // ReFS uses 128-bit file IDs; a truncated BY_HANDLE_FILE_INFORMATION ID is insufficient.
    if !name.eq_ignore_ascii_case("NTFS") {
        return Err("empty workspaces need NTFS directory streams and stable file IDs".into());
    }
    pin_root(root).map(drop).map_err(|e| e.to_string())
}

fn pin_root(root: &Path) -> io::Result<(Vec<File>, String)> {
    let (_, mut pins) = private::windows_transcript_path(root)?;
    let handle = pin_workspace_dir(root, true)?;
    let id = file_id(&handle)?;
    pins.push(handle);
    Ok((pins, id))
}

fn file_id(handle: &File) -> io::Result<String> {
    let info = winapi_util::file::information(handle)?;
    let created = info
        .creation_time()
        .filter(|_| info.file_index() != 0)
        .ok_or_else(|| io::Error::other("workspace needs a stable NTFS file identity"))?;
    Ok(format!(
        "{}:{}:{created}",
        info.volume_serial_number(),
        info.file_index()
    ))
}

/// Only the identity query may initialize the root. Bind its random identity to this directory
/// so neither copying the marker nor recycling a file ID can revive an old reservation.
pub(super) fn root_id(root: &Path) -> io::Result<String> {
    let (_pins, id) = pin_root(root)?;
    let path = root.join(ROOT_RECEIPT);
    match read_root(&path, &id) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let token = random_token()
                .map_err(|_| io::Error::other("generating worker workspace root identity"))?;
            match private::create_atomic(&path, format!("{token} {id}\n").as_bytes()) {
                Ok(()) => Ok(token),
                Err(private::FsError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists =>
                {
                    read_root(&path, &id)
                }
                Err(e) => Err(io::Error::other(e)),
            }
        }
        result => result,
    }
}

fn read_root(path: &Path, id: &str) -> io::Result<String> {
    let mut text = String::new();
    let marker = private::open_workspace_file(path)?;
    private::check_private_handle(&marker)?;
    marker.take(128).read_to_string(&mut text)?;
    text.strip_suffix(&format!(" {id}\n"))
        .filter(|token| valid_token(token.as_bytes()))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("worker workspace root identity changed"))
}

fn resolve_workspace(
    root: &Path,
    identity: &WorkspaceIdentity,
    expected: Option<&str>,
) -> io::Result<Directory> {
    let (mut pins, id) = pin_root(root)?;
    let root_id = read_root(&root.join(ROOT_RECEIPT), &id)
        .map_err(|e| io::Error::other(format!("worker workspace root identity changed: {e}")))?;
    if expected.is_some_and(|saved| saved != root_id) {
        return Err(io::Error::other("worker workspace root identity changed"));
    }
    let lanes = root.join(LANES);
    // Reject device names and trailing dots before creating even the staging directory.
    let lane = private::windows_local_path(&lanes.join(&identity.key))?;
    if expected.is_some() {
        private::ensure_private_dir(&lanes).map_err(io::Error::other)?;
    }
    pins.push(pin_workspace_dir(&lanes, true)?);
    let lane_handle = match pin_workspace_dir(&lane, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && expected.is_some() => {
            // If another request published first, it too must pass full verification.
            match publish(root, &lane, identity, &root_id) {
                Ok(()) => pin_workspace_dir(&lane, false)?,
                Err(error) => pin_workspace_dir(&lane, false).map_err(|_| error)?,
            }
        }
        result => result?,
    };
    let work = verify(&lane, &lane_handle, identity, &root_id)
        .map_err(|e| io::Error::other(format!("worker workspace ownership mismatch: {e}")))?;
    let cwd = lane.join(WORK);
    pins.extend([lane_handle, pin_workspace_dir(&cwd, true)?]);
    Ok(Directory {
        cwd,
        _pins: pins,
        launch: Some(work),
    })
}

fn receipt(
    identity: &WorkspaceIdentity,
    root_id: &str,
    lane: &File,
    work: &File,
) -> io::Result<String> {
    Ok(format!(
        "{root_id} {} {} {} {}\n",
        identity.key,
        identity.token,
        file_id(lane)?,
        file_id(work)?
    ))
}

fn verify(
    lane: &Path,
    handle: &File,
    identity: &WorkspaceIdentity,
    root_id: &str,
) -> io::Result<File> {
    let path = lane.join(WORK);
    let work = pin_workspace_dir(&path, false)?;
    let expected = receipt(identity, root_id, handle, &work)?;
    let proof = private::open_workspace_file(&lane.join(RECEIPT))?;
    private::check_private_handle(&proof)?;
    let mut saved = Vec::new();
    proof.take(256).read_to_end(&mut saved)?;
    let mut token = Vec::new();
    private::workspace_stream(&path, false)?
        .take(TOKEN_LEN as u64 + 1)
        .read_to_end(&mut token)?;
    if saved != expected.as_bytes() || token != identity.token.as_bytes() {
        return Err(io::Error::other("no matching allocation receipt"));
    }
    Ok(work)
}

fn require_empty(path: &Path) -> io::Result<()> {
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        return Err(io::Error::other("workspace staging directory is not empty"));
    }
    Ok(())
}

fn publish(
    root: &Path,
    destination: &Path,
    identity: &WorkspaceIdentity,
    root_id: &str,
) -> io::Result<()> {
    let staging = root.join(STAGING);
    private::ensure_private_dir(&staging).map_err(io::Error::other)?;
    let _parent = pin_workspace_dir(&staging, true)?;
    let stage = staging.join(&identity.token);
    let path = stage.join(WORK);
    match pin_workspace_dir(&stage, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            private::create_private_dir(&stage).map_err(io::Error::other)?;
            let handle = pin_workspace_dir(&stage, true)?;
            require_empty(&stage)?;
            private::create_private_dir(&path).map_err(io::Error::other)?;
            let work = pin_workspace_dir(&path, true)?;
            require_empty(&path)?;
            // The stream vanishes with this directory but leaves its visible contents empty.
            let mut stream = private::workspace_stream(&path, true)?;
            stream.write_all(identity.token.as_bytes())?;
            stream.sync_all()?;
            let text = receipt(identity, root_id, &handle, &work)?;
            private::create_atomic(&stage.join(RECEIPT), text.as_bytes())
                .map_err(io::Error::other)?;
        }
        Ok(handle) => {
            let _work = verify(&stage, &handle, identity, root_id)?;
            require_empty(&path)?;
            for entry in fs::read_dir(&stage)? {
                let name = entry?.file_name();
                if name != WORK && name != RECEIPT {
                    return Err(io::Error::other("unexpected workspace staging entry"));
                }
            }
        }
        Err(e) => return Err(e),
    }
    // MoveFileExW with WRITE_THROUGH and without REPLACE_EXISTING. Release the stage handles
    // for the rename; never use the result until the final name and both file IDs are verified.
    atomicwrites::move_atomic(&stage, destination)?;
    #[cfg(debug_assertions)]
    crate::sys::fault::point("worker_after_empty_workspace");
    Ok(())
}

impl Directory {
    /// The strict handle excludes writers during verification and `CreateProcess`. NTFS needs
    /// write sharing on the destination directory for the child's own atomic file renames.
    /// The overlapping no-delete handle and all ancestor pins stay live until reap.
    pub(super) fn launched(&mut self) {
        drop(self.launch.take());
    }

    pub(super) fn open_file(&self, path: &Path) -> io::Result<(File, u64)> {
        let outside = || io::Error::other("file path must stay inside the worker workspace");
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.cwd).map_err(|_| outside())?
        } else {
            path
        };
        let spelling = relative.to_str().ok_or_else(outside)?;
        if spelling
            .split(['/', '\\'])
            .any(|part| matches!(part, "" | "." | ".."))
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(outside());
        }
        let file = private::open_workspace_file(&self.cwd.join(relative))?;
        let size = file.metadata()?.len();
        Ok((file, size))
    }
}

#[cfg(test)]
#[path = "workspace_windows_tests.rs"]
mod tests;
