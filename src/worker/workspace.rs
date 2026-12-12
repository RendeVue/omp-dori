//! A worker-owned empty lane workspace and its durable allocation receipt.

use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::fs::{self, AtFlags, CWD, Mode, OFlags, RenameFlags, XattrFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::WorkspaceIdentity;
use crate::sys::command::PASS_ENV;
use crate::sys::fs as private;

#[path = "workspace_common.rs"]
mod common;
#[path = "workspace_read.rs"]
mod confined_read;

use common::{LANES, RECEIPT, STAGING, TOKEN_LEN, WORK, random_token, valid_token};
pub(super) use common::{Params, open_verified, resolve};
use confined_read::require_empty;

#[cfg(target_os = "macos")]
#[path = "workspace_image.rs"]
mod image;
#[cfg(target_os = "macos")]
pub(super) use image::Image;

#[cfg(target_os = "linux")]
pub(super) struct Image;

// Linux runs its own executable, so this stub needs nothing captured; the methods keep the
// macOS `Image` signatures (`workspace_image.rs`) that the shared callers use.
#[cfg(target_os = "linux")]
#[allow(clippy::unused_self)]
impl Image {
    pub(super) const fn capture() -> Self {
        Self
    }

    pub(super) const fn capture_error(&self) -> Option<&str> {
        None
    }

    pub(super) fn program(&self, _root: &Path) -> impl Future<Output = Result<String, String>> {
        std::future::ready(Ok("/proc/self/exe".into()))
    }
}

/// Internal CLI dispatch for a one-shot command in the verified worker workspace.
pub(crate) const EXEC_ARG: &str = "__worker-workspace-exec";
pub(super) const EXEC_ENV: &str = "CATALY_WORKER_WORKSPACE_EXEC";
pub(super) const CHILD_ENV_PREFIX: &str = "CATALY_WORKER_WORKSPACE_ENV_";
// Two filesystem paths (including JSON escaping), a lane key, and a token.
const EXEC_METADATA_MAX: usize = 64 * 1024;
const FAILURE_ENV: &str = "CATALY_WORKER_WORKSPACE_FAILURE";
const FAILURE_PREFIX: &str = ".workspace-launch-";

// A copied directory can retain its attributes, and a new directory can reuse an inode. Check
// both so either kind of replacement fails while OMP sees an empty directory at allocation.
const TOKEN_ATTR: &str = "user.cataly.workspace";
const ROOT_ATTR: &str = "user.cataly.workspace-root";
#[cfg(target_os = "linux")]
const MISSING_ATTR: Errno = Errno::NODATA;
#[cfg(target_os = "macos")]
const MISSING_ATTR: Errno = Errno::NOATTR;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

pub(super) struct Directory {
    pub(super) cwd: PathBuf,
    work: File,
}

/// Workspace verification data for the one-shot child.
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub(super) root: PathBuf,
    pub(super) identity: WorkspaceIdentity,
    pub(super) cwd: PathBuf,
}

/// A one-shot receipt known to the worker and its verifier. Only the verifier writes it, after
/// setup or exec returns an error. A successful exec inherits neither the path nor the nonce.
pub(super) struct LaunchFailure {
    path: String,
    nonce: String,
}

impl LaunchFailure {
    pub(super) fn new(logs: &Path) -> Result<Self, String> {
        let nonce = random_token().map_err(|_| "generating worker launch nonce")?;
        let path = logs
            .join(format!("{FAILURE_PREFIX}{nonce}"))
            .into_os_string()
            .into_string()
            .map_err(|_| "worker log path is not UTF-8")?;
        Ok(Self { path, nonce })
    }

    pub(super) fn env(&self) -> (String, String) {
        (FAILURE_ENV.into(), self.path.clone())
    }

    /// Read only after reaping the verifier. Missing, unreadable or different bytes prove nothing.
    pub(super) fn confirmed(&self) -> bool {
        matches!(
            private::read_private(Path::new(&self.path), 64),
            Ok(Some(bytes)) if bytes == self.nonce.as_bytes()
        )
    }
}

impl Drop for LaunchFailure {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            crate::log::warn("worker launch receipt not removed", &[("error", &error)]);
        }
    }
}

/// Runs only in the one-shot child. On failure, returns the reason for its stderr.
pub(crate) fn run_child(argv: impl Iterator<Item = OsString>) -> String {
    let Err(error) = exec_child(argv);
    if let Some(path) = std::env::var_os(FAILURE_ENV) {
        let path = Path::new(&path);
        let recorded = path
            .file_name()
            .and_then(|name| {
                name.as_encoded_bytes()
                    .strip_prefix(FAILURE_PREFIX.as_bytes())
            })
            .is_some_and(|nonce| valid_token(nonce) && private::create_atomic(path, nonce).is_ok());
        if !recorded {
            return format!("{error}; could not record worker launch failure");
        }
    }
    error
}

fn exec_child(mut argv: impl Iterator<Item = OsString>) -> Result<Infallible, String> {
    if argv.next().as_deref() != Some(OsStr::new("--")) {
        return Err("worker workspace launch needs -- before the command".into());
    }
    let payload = match std::env::var(EXEC_ENV) {
        Ok(payload) if payload.len() <= EXEC_METADATA_MAX => payload,
        Ok(_) => return Err("worker workspace launch data is too large".into()),
        Err(_) => return Err("missing worker workspace launch data".into()),
    };
    let launch = serde_json::from_str::<Launch>(&payload)
        .map_err(|_| "invalid worker workspace launch data")?;
    launch
        .exec(argv)
        .map_err(|error| format!("{}{error}", super::WORKSPACE_EXEC_ERROR))
}

impl Launch {
    pub(super) fn encode(&self) -> Result<String, String> {
        let payload = serde_json::to_string(self).map_err(|e| format!("workspace launch: {e}"))?;
        if payload.len() > EXEC_METADATA_MAX {
            return Err("worker workspace launch data is too large".into());
        }
        Ok(payload)
    }

    fn exec(self, mut argv: impl Iterator<Item = OsString>) -> Result<Infallible, String> {
        let directory = open_verified(&self.root, &self.identity, &self.cwd)?;
        let program = argv.next().ok_or("workspace launch needs a program")?;
        rustix::process::fchdir(&directory.work)
            .map_err(|e| format!("entering worker workspace: {e}"))?;
        let cwd =
            std::env::current_dir().map_err(|e| format!("reading worker workspace cwd: {e}"))?;
        if cwd.as_os_str() != self.cwd.as_os_str() {
            return Err("verified worker workspace path changed before command launch".into());
        }
        let inherited = PASS_ENV
            .into_iter()
            .filter_map(|key| std::env::var_os(key).map(|value| (key, value)));
        let caller = std::env::vars_os().filter_map(|(key, value)| {
            let name = key.to_str()?.strip_prefix(CHILD_ENV_PREFIX)?;
            Some((name.to_owned(), value))
        });
        // Rebuild the target environment after verification; the metadata stays in the wrapper.
        // The verified descriptor is close-on-exec. The worker keeps supervising this PID.
        let error = Command::new(&program)
            .args(argv)
            .env_clear()
            .envs(inherited)
            .envs(caller)
            .exec();
        Err(format!("starting {}: {error}", program.to_string_lossy()))
    }
}

/// Returns the root's stable identity after syncing its create-only attribute.
pub(super) fn root_id(path: &Path) -> io::Result<String> {
    let root = open_dir(CWD, path)?;
    let id = if let Some(id) = read_root_id(&root)? {
        id
    } else {
        let id = random_token()
            .map_err(|_| io::Error::other("generating worker workspace root identity"))?;
        match fs::fsetxattr(&root, ROOT_ATTR, id.as_bytes(), XattrFlags::CREATE) {
            Ok(()) => id,
            Err(Errno::EXIST) => read_root_id(&root)?
                .ok_or_else(|| io::Error::other("worker workspace root identity disappeared"))?,
            Err(error) => return Err(xattr_error(error)),
        }
    };
    root.sync_all()?;
    Ok(id)
}

/// An attribute write error; a filesystem without user extended attributes is named as such.
fn xattr_error(error: Errno) -> io::Error {
    if error == Errno::NOTSUP || error == Errno::OPNOTSUPP {
        io::Error::other(format!(
            "the worker's state filesystem does not support user extended attributes, which empty \
             workspaces need ({error})"
        ))
    } else {
        error.into()
    }
}

fn read_root_id(root: &File) -> io::Result<Option<String>> {
    let mut id = [0; TOKEN_LEN];
    match fs::fgetxattr(root, ROOT_ATTR, &mut id[..]) {
        Ok(TOKEN_LEN) if valid_token(&id) => Ok(Some(id.into_iter().map(char::from).collect())),
        Ok(_) => Err(io::Error::other("invalid worker workspace root identity")),
        Err(MISSING_ATTR) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn resolve_workspace(
    root_path: &Path,
    workspace: &WorkspaceIdentity,
    root_id: Option<&str>,
) -> io::Result<Directory> {
    let canonical_root = root_path.canonicalize()?;
    let root = open_dir(CWD, root_path)?;
    let create = root_id.is_some();
    if let Some(expected) = root_id
        && read_root_id(&root)?.as_deref() != Some(expected)
    {
        return Err(io::Error::other("worker workspace root identity changed"));
    }
    let lanes = if create {
        ensure_dir(&root, LANES)?
    } else {
        open_dir(&root, LANES)?
    };

    let key = workspace.key.as_str();
    let (lane, published) = match open_dir(&lanes, key) {
        Err(Errno::NOENT) if create => match publish(&root, &lanes, workspace) {
            Ok(published) => (open_dir(&lanes, key)?, published),
            // A concurrent allocation can move the stage first. Check the resulting receipt.
            Err(error) => (open_dir(&lanes, key).map_err(|_| error)?, false),
        },
        result => (result?, false),
    };
    let (work, _, identity) = verify(&lane, workspace, OFlags::RDONLY)
        .map_err(|e| io::Error::other(format!("worker workspace ownership mismatch: {e}")))?;

    // The staged subtree was synced before the rename. Either the publishing request or a
    // concurrent verifier can now make the parent entries durable before answering.
    if create {
        lanes.sync_all()?;
        root.sync_all()?;
    }
    let cwd = canonical_root.join(LANES).join(&workspace.key).join(WORK);
    let current = cwd.symlink_metadata()?;
    if !current.is_dir()
        || current.dev() != identity.dev()
        || current.ino() != identity.ino()
        || cwd.canonicalize()? != cwd
    {
        return Err(io::Error::other(
            "working directory changed during verification",
        ));
    }
    // This runs after the first durable publication, even if the hub disconnects before reply.
    #[cfg(debug_assertions)]
    if published {
        crate::sys::fault::point("worker_after_empty_workspace");
    }
    #[cfg(not(debug_assertions))]
    let _ = published;
    Ok(Directory { cwd, work })
}

fn verify(
    lane: &File,
    workspace: &WorkspaceIdentity,
    receipt_flags: OFlags,
) -> io::Result<(File, File, Metadata)> {
    let work = open_dir(lane, WORK)?;
    let receipt = open_receipt(lane, receipt_flags)?;
    crate::sys::fs::check_private_file(Path::new(RECEIPT), &receipt.metadata()?)
        .map_err(io::Error::other)?;
    let mut saved = Vec::new();
    // A valid receipt uses at most 137 bytes, including the longest key and two u64 values.
    (&receipt).take(138).read_to_end(&mut saved)?;
    let identity = work.metadata()?;
    let mut token = [0; TOKEN_LEN];
    if saved != receipt_text(workspace, &identity).as_bytes()
        || fs::fgetxattr(&work, TOKEN_ATTR, &mut token[..])? != TOKEN_LEN
        || token.as_slice() != workspace.token.as_bytes()
    {
        return Err(io::Error::other("no matching allocation receipt"));
    }
    Ok((work, receipt, identity))
}

fn receipt_text(workspace: &WorkspaceIdentity, identity: &Metadata) -> String {
    format!(
        "{} {} {} {}\n",
        workspace.key,
        workspace.token,
        identity.dev(),
        identity.ino()
    )
}

fn open_dir(parent: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<File> {
    fs::openat(parent, name, DIR_FLAGS, Mode::empty()).map(File::from)
}

fn open_receipt(lane: &File, flags: OFlags) -> rustix::io::Result<File> {
    fs::openat(lane, RECEIPT, FILE_FLAGS | flags, FILE_MODE).map(File::from)
}

fn ensure_dir(parent: &File, name: &str) -> rustix::io::Result<File> {
    match open_dir(parent, name) {
        Err(Errno::NOENT) => {
            match fs::mkdirat(parent, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error),
            }
            open_dir(parent, name)
        }
        result => result,
    }
}

fn publish(root: &File, lanes: &File, workspace: &WorkspaceIdentity) -> io::Result<bool> {
    let staging = ensure_dir(root, STAGING)?;
    let permissions = staging.metadata()?;
    if permissions.uid() != crate::sys::own_uid() || permissions.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "workspace staging directory must be private to the worker user",
        ));
    }
    // The worker's OS user can modify this namespace, forge its receipts, and race renames.
    // Cooperating allocators share only the stage named by their reservation's random token.
    // Reuse takes a complete receipt. Unverified entries are left untouched.
    let name = workspace.token.as_str();
    let created = match fs::mkdirat(&staging, name, Mode::RWXU) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error.into()),
    };
    let stage = open_dir(&staging, name)?;
    if created {
        require_empty(&stage)?;
        prepare_stage(&stage, workspace)?;
    } else {
        let (work, receipt, _) = verify(&stage, workspace, OFlags::RDWR)?;
        require_empty(&work)?;
        work.sync_all()?;
        receipt.sync_all()?;
    }
    stage.sync_all()?;
    let original = fs::fstat(&stage)?;
    let entry = fs::statat(&staging, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if entry.st_dev != original.st_dev || entry.st_ino != original.st_ino {
        return Err(io::Error::other("staging entry was replaced"));
    }
    // Linux implements NOREPLACE with renameat2 and macOS with renameatx_np(RENAME_EXCL).
    match fs::renameat_with(
        &staging,
        name,
        lanes,
        workspace.key.as_str(),
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {
            staging.sync_all()?;
            Ok(true)
        }
        Err(Errno::EXIST) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn prepare_stage(stage: &File, workspace: &WorkspaceIdentity) -> io::Result<()> {
    fs::mkdirat(stage, WORK, Mode::RWXU)?;
    let work = open_dir(stage, WORK)?;
    require_empty(&work)?;
    fs::fsetxattr(
        &work,
        TOKEN_ATTR,
        workspace.token.as_bytes(),
        XattrFlags::CREATE,
    )
    .map_err(xattr_error)?;
    work.sync_all()?;
    let mut receipt = open_receipt(stage, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
    receipt.write_all(receipt_text(workspace, &work.metadata()?).as_bytes())?;
    receipt.sync_all()
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
