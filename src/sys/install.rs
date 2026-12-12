//! The program folder (DESIGN 11.2, 11.3; IR req. 13-31, 35): versions side by side, one `current`
//! link, a record per version, a lock and a staging folder; the command link and OMP's extension
//! link both point through `current`, so one rename activates a version.
//!
//! ```text
//! <root>/versions/<v>/{cataly, cataly.ts}   read-only after verification
//! <root>/current -> versions/<v>
//! <root>/runtime/cataly                    the runtime: a verified copy of current's binary
//! <root>/records/<v>.json                    version, commit, target, hashes, source, time, role
//! <root>/lock, <root>/staging/, <root>/silenced, <root>/service
//! ```
//!
//! The hub runs from the runtime, a regular file at one path for every version: a link through
//! `current` would have the kernel run `versions/<v>/cataly`, a path of its own per version, and
//! macOS keys a command-line tool's privacy grants (TCC) to the path it runs from as well as to its
//! code signature. A switch renames a new copy over the runtime, never writes into it, so a hub
//! running the old copy keeps its file. The copy has the asset's bytes (hash-checked against the
//! record), so whatever code signature the release carries is kept; a grant outlives an upgrade
//! only when that signature's designated requirement does too, which an ad-hoc or linker signature
//! (a hash of these very bytes) does not. On macOS, a hub started through the command link
//! re-executes the runtime before it starts serving.
//!
//! A Cataly installed by npm or Bun has no version folders; the package manager owns its files
//! (`sys::package`), and its binary's path already stays the same across versions. The root then
//! holds only the lock, the silenced version and the service marker.
//!
//! On Windows a stable `bin/cataly.exe` facade dispatches the active version's own executable.
//! The Windows module publishes the private version pointer atomically and recovers its OMP
//! extension after an interrupted switch, without symlink privileges or replacing a live image.

#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[cfg(unix)]
use super::fs::sync_dir;
use super::fs::write_atomic;
use super::package::Package;
use super::release::{
    self, BINARY_MAX, EXTENSION_MAX, SIGNATURE, SIGNATURE_MAX, SUMS, SUMS_MAX, Sums, TARGET,
};
use super::tree::make_writable_and_remove;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_path;
#[cfg(windows)]
pub(crate) use windows::{dispatch_windows_entrypoint, ensure_windows_runtime_active, restart_exe};
#[cfg(windows)]
pub(crate) use windows_path::register_user_path;

/// The two files of a version folder.
#[cfg(unix)]
pub(crate) const BINARY: &str = "cataly";
#[cfg(windows)]
pub(crate) const BINARY: &str = "cataly.exe";
pub(crate) const EXTENSION: &str = "cataly.ts";

/// The folder of the runtime, under the program folder.
#[cfg(unix)]
const RUNTIME_DIR: &str = "runtime";
/// How Linux names the executable of a process whose file was replaced or removed.
#[cfg(unix)]
const REPLACED: &str = " (deleted)";

/// Where everything lives.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub(crate) root: PathBuf,
    /// `~/.local/bin/cataly`.
    pub(crate) command: PathBuf,
    /// `<OMP agent dir>/extensions/cataly.ts`.
    pub(crate) extension: PathBuf,
    /// The npm or Bun package the running binary came from, if it did.
    pub(crate) package: Option<Package>,
}

/// The `cataly` another program runs for this user: the installed command link (or the package's
/// binary), which an update keeps; else this binary. A worker's forced command runs it, and
/// `cataly worker update` runs its `update`.
pub(crate) fn command_path() -> Result<PathBuf, String> {
    if let Ok(layout) = Layout::of_running() {
        let command = layout.installed_command();
        if command.exists() {
            return Ok(command);
        }
    }
    std::env::current_exe().map_err(|e| format!("this binary's path: {e}"))
}

/// This binary's path, to run it again. Linux names the file of a running process
/// `<path> (deleted)` once something is renamed over it; when `<path>` is a runtime, a switch put
/// the active version there, and that path is given.
pub(crate) fn running_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("this binary's path: {e}"))?;
    #[cfg(unix)]
    let exe = live(exe);
    Ok(exe)
}

#[cfg(unix)]
fn live(exe: PathBuf) -> PathBuf {
    if exe.exists() {
        return exe;
    }
    match exe
        .to_str()
        .and_then(|s| s.strip_suffix(REPLACED))
        .map(Path::new)
    {
        Some(path) if runtime_root(path).is_some() => path.to_path_buf(),
        _ => exe,
    }
}

/// The program folder of `exe` when it is that folder's runtime (`<root>/runtime/cataly` beside a
/// `current` link into `versions`).
#[cfg(unix)]
fn runtime_root(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    if exe.file_name()? != BINARY || dir.file_name()? != RUNTIME_DIR {
        return None;
    }
    let root = dir.parent()?;
    fs::read_link(root.join("current"))
        .ok()?
        .starts_with("versions")
        .then(|| root.to_path_buf())
}

#[cfg(unix)]
fn versions_root(exe: &Path) -> Option<&Path> {
    let versions = exe.parent()?.parent()?;
    if versions.file_name()? == "versions" {
        versions.parent()
    } else {
        None
    }
}

impl Layout {
    /// The layout for this user; an absolute `prefix` replaces the program folder (IR req. 13).
    #[cfg(unix)]
    pub(crate) fn from_env(prefix: Option<&Path>) -> Result<Self, String> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .ok_or("HOME is not set to an absolute path")?;
        let root = match prefix {
            Some(p) if p.is_absolute() => p.to_path_buf(),
            Some(p) => return Err(format!("{} is not an absolute path", p.display())),
            None => std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|d| d.is_absolute())
                .unwrap_or_else(|| home.join(".local/share"))
                .join("cataly"),
        };
        Ok(Self {
            root,
            command: home.join(".local/bin").join(BINARY),
            extension: crate::omp::extension::link()?,
            package: None,
        })
    }

    #[cfg(windows)]
    pub(crate) fn from_env(prefix: Option<&Path>) -> Result<Self, String> {
        windows::layout(prefix)
    }

    /// The layout of the running binary when it runs from a version folder or a runtime (so an
    /// installed binary acts on its own program folder whatever the environment says), else the
    /// default, with the package the binary runs from when an npm or Bun install put it there.
    /// The binary's folder is found through its real path; when that is the default folder under
    /// another spelling (on macOS `/tmp` and `/var/folders` sit behind a symlink into `/private`),
    /// the default spelling is kept, since the links were written with it.
    pub(crate) fn of_running() -> Result<Self, String> {
        #[cfg(unix)]
        let exe = running_exe()
            .ok()
            .and_then(|exe| fs::canonicalize(exe).ok())
            .and_then(|exe| {
                versions_root(&exe)
                    .map(Path::to_path_buf)
                    .or_else(|| runtime_root(&exe))
            });
        #[cfg(windows)]
        let exe = windows::running_root();
        let default = Self::from_env(None)?;
        match exe {
            Some(root) if fs::canonicalize(&default.root).ok().as_ref() != Some(&root) => {
                Self::from_env(Some(&root))
            }
            Some(_) => Ok(default),
            None => {
                let package = Package::of_running();
                // A package's lock and service marker must not claim a native installation.
                #[cfg(windows)]
                if let Some(package) = package {
                    return Ok(Self {
                        root: default.root.with_file_name("CatalyData").join("package"),
                        command: package.binary(),
                        package: Some(package),
                        ..default
                    });
                }
                Ok(Self { package, ..default })
            }
        }
    }

    /// Whether there is an installed Cataly to run: a current version, or a package install.
    pub(crate) fn installed(&self) -> bool {
        self.package.is_some() || self.current_version().is_some()
    }

    /// What another program runs as `cataly`: the command link, or the package's binary, whose
    /// path an upgrade through the package manager keeps.
    pub(crate) fn installed_command(&self) -> PathBuf {
        self.package
            .as_ref()
            .map_or_else(|| self.command.clone(), Package::binary)
    }

    /// What runs the hub (the user service, a detached start): the runtime, or the package's
    /// binary. Either keeps its path across versions.
    pub(crate) fn hub_command(&self) -> PathBuf {
        self.package
            .as_ref()
            .map_or_else(|| self.runtime(), Package::binary)
    }

    /// The binary of `version`, which answers for that version (its report, its service
    /// definition).
    pub(crate) fn binary_of(&self, version: &str) -> PathBuf {
        self.package
            .as_ref()
            .map_or_else(|| self.version_dir(version).join(BINARY), Package::binary)
    }

    /// The copy of the active version's binary the hub runs from.
    pub(crate) fn runtime(&self) -> PathBuf {
        #[cfg(unix)]
        {
            self.root.join(RUNTIME_DIR).join(BINARY)
        }
        #[cfg(windows)]
        {
            self.current_version().map_or_else(
                || self.command.clone(),
                |v| self.version_dir(&v).join(BINARY),
            )
        }
    }
    #[cfg(unix)]
    fn runtime_dir(&self) -> PathBuf {
        self.root.join(RUNTIME_DIR)
    }

    pub(crate) fn versions(&self) -> PathBuf {
        self.root.join("versions")
    }
    pub(crate) fn version_dir(&self, version: &str) -> PathBuf {
        self.versions().join(version)
    }
    pub(crate) fn current(&self) -> PathBuf {
        self.root.join("current")
    }
    fn records(&self) -> PathBuf {
        self.root.join("records")
    }
    fn record_file(&self, version: &str) -> PathBuf {
        self.records().join(format!("{version}.json"))
    }
    pub(crate) fn lock(&self) -> PathBuf {
        self.root.join("lock")
    }
    pub(crate) fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }
    /// The version the owner rolled back from: never announced again (IR req. 37).
    pub(crate) fn silenced(&self) -> PathBuf {
        self.root.join("silenced")
    }
    /// Present when `cataly service enable` created the user service (so uninstall removes only its own).
    pub(crate) fn service_marker(&self) -> PathBuf {
        self.root.join("service")
    }
    /// Where the command link must point.
    #[cfg(unix)]
    pub(crate) fn command_target(&self) -> PathBuf {
        self.current().join(BINARY)
    }
    #[cfg(unix)]
    pub(crate) fn extension_target(&self) -> PathBuf {
        self.current().join(EXTENSION)
    }

    /// The version the `current` link names, if it names one.
    pub(crate) fn current_version(&self) -> Option<String> {
        #[cfg(unix)]
        {
            let target = fs::read_link(self.current()).ok()?;
            let name = target.file_name()?.to_str()?.to_string();
            (target == Path::new("versions").join(&name)).then_some(name)
        }
        #[cfg(windows)]
        {
            windows::current(self).ok().flatten()
        }
    }

    /// Every record, by version.
    pub(crate) fn read_records(&self) -> Vec<Record> {
        let Ok(dir) = fs::read_dir(self.records()) else {
            return Vec::new();
        };
        dir.filter_map(Result::ok)
            .filter_map(|e| {
                let bytes = super::fs::read_private(&e.path(), 64 * 1024).ok()??;
                let record = serde_json::from_slice::<Record>(&bytes).ok()?;
                #[cfg(windows)]
                if release::Version::parse(&record.version).is_none()
                    || e.path() != self.record_file(&record.version)
                {
                    return None;
                }
                Some(record)
            })
            .collect()
    }

    pub(crate) fn record(&self, version: &str) -> Option<Record> {
        self.read_records()
            .into_iter()
            .find(|r| r.version == version)
    }

    pub(crate) fn write_record(&self, record: &Record) -> Result<(), String> {
        ensure_dir(&self.records(), 0o700)?;
        let bytes = serde_json::to_vec_pretty(record).map_err(|e| e.to_string())?;
        write_atomic(&self.record_file(&record.version), &bytes).map_err(|e| e.to_string())
    }
}

/// What is known of one installed version (IR req. 18). It holds no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) version: String,
    pub(crate) commit: String,
    pub(crate) target: String,
    pub(crate) binary_sha256: String,
    pub(crate) extension_sha256: String,
    /// The release URL or the local folder.
    pub(crate) source: String,
    pub(crate) installed_ms: i64,
    /// `current`, `previous` or `kept` (about to be removed).
    pub(crate) role: String,
}

/// Creates `dir` (and missing parents) with `mode` on the last component when absent.
#[cfg(unix)]
fn ensure_dir(dir: &Path, mode: u32) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    match DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

#[cfg(windows)]
fn ensure_dir(dir: &Path, _mode: u32) -> Result<(), String> {
    super::fs::ensure_private_dir(dir).map_err(|e| e.to_string())
}

/// Creates the program folder (0700) when absent and checks it is a real folder owned by the user
/// and not group- or world-writable (IR req. 15).
pub(crate) fn prepare_root(layout: &Layout) -> Result<(), String> {
    ensure_dir(&layout.root, 0o700)?;
    #[cfg(unix)]
    check_root(&layout.root)?;
    Ok(())
}

#[cfg(unix)]
fn check_root(root: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !meta.is_dir() || meta.uid() != super::own_uid() || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be a folder owned by you and not writable by group or others (chmod 700)",
            root.display()
        ));
    }
    Ok(())
}

/// Reads at most `cap` bytes of a small file; larger is an error naming it.
fn read_small(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let name = path.display();
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| format!("{name}: {e}"))?
        .take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{name}: {e}"))?;
    if bytes.len() as u64 > cap {
        return Err(format!("{name} is larger than {cap} bytes"));
    }
    Ok(bytes)
}

/// Copies `src` into a new owner-only file `dst`, at most `cap` bytes, returning its SHA-256
/// (IR req. 24: hashed while writing).
fn copy_hashed(src: &Path, dst: &Path, cap: u64) -> Result<String, String> {
    let mut input = fs::File::open(src)
        .map_err(|e| format!("{}: {e}", src.display()))?
        .take(cap + 1);
    #[cfg(unix)]
    let out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)
        .map_err(|e| format!("{}: {e}", dst.display()));
    #[cfg(windows)]
    let out = super::fs::create_private(dst).map_err(|e| e.to_string());
    let mut out = out?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > cap {
            return Err(format!("{} is larger than {cap} bytes", src.display()));
        }
        let chunk = buf.get(..n).unwrap_or_default();
        ctx.update(chunk);
        out.write_all(chunk)
            .map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    out.sync_all()
        .map_err(|e| format!("{}: {e}", dst.display()))?;
    Ok(super::hex(ctx.finish().as_ref()))
}

/// A verified candidate in its staging folder.
#[derive(Debug)]
pub(crate) struct Staged {
    pub(crate) dir: PathBuf,
    pub(crate) record: Record,
}

impl Staged {
    pub(crate) fn binary(&self) -> PathBuf {
        self.dir.join(BINARY)
    }

    /// Drops the staged files.
    pub(crate) fn discard(self) {
        let _ = make_writable_and_remove(&self.dir);
    }
}

/// Deletes leftover staging folders; call while holding the lock (IR req. 24).
pub(crate) fn clear_staging(layout: &Layout) -> Result<(), String> {
    #[cfg(windows)]
    windows::claim_native_root(layout)?;
    let staging = layout.staging();
    if staging.exists() {
        make_writable_and_remove(&staging)?;
    }
    ensure_dir(&staging, 0o700)
}

/// A fresh private folder under staging.
pub(crate) fn fresh_staging(layout: &Layout, tag: &str) -> Result<PathBuf, String> {
    ensure_dir(&layout.staging(), 0o700)?;
    let dir = layout
        .staging()
        .join(format!("{tag}-{}-{}", std::process::id(), super::now_ms()));
    #[cfg(unix)]
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(windows)]
    super::fs::create_private_dir(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Verifies the assets in `from` (signature, both hashes, executable format, the candidate's own
/// version report) and stages the two files (IR req. 23-24). Nothing outside staging changes.
pub(crate) async fn stage(layout: &Layout, from: &Path, source: &str) -> Result<Staged, String> {
    let sums_bytes = read_small(&from.join(SUMS), SUMS_MAX)?;
    let signature = read_small(&from.join(SIGNATURE), SIGNATURE_MAX)?;
    let key = release::release_key()?;
    release::verify_signature(&sums_bytes, &String::from_utf8_lossy(&signature), &key)?;
    let sums = Sums::parse(
        std::str::from_utf8(&sums_bytes).map_err(|_| format!("{SUMS} is not UTF-8 text"))?,
    )?;
    let version = sums.version()?;
    let (bin_name, ext_name) = (
        release::binary_asset(&version),
        release::extension_asset(&version),
    );
    let bin_hash = sums.one(&bin_name)?.to_string();
    let ext_hash = sums.one(&ext_name)?.to_string();
    let dir = fresh_staging(layout, "stage")?;
    let staged = async {
        let got = copy_hashed(&from.join(&bin_name), &dir.join(BINARY), BINARY_MAX)?;
        if got != bin_hash {
            return Err(format!("{bin_name} does not match its line in {SUMS}"));
        }
        let got = copy_hashed(&from.join(&ext_name), &dir.join(EXTENSION), EXTENSION_MAX)?;
        if got != ext_hash {
            return Err(format!("{ext_name} does not match its line in {SUMS}"));
        }
        let head = read_head(&dir.join(BINARY))?;
        release::check_format(&head)?;
        #[cfg(unix)]
        fs::set_permissions(dir.join(BINARY), fs::Permissions::from_mode(0o500))
            .map_err(|e| e.to_string())?;
        let report = release::candidate_report(&dir.join(BINARY)).await?;
        if report.version != version || report.target != TARGET {
            return Err(format!(
                "the candidate reports {} for {}, expected {version} for {TARGET}",
                report.version, report.target
            ));
        }
        Ok(Record {
            version: version.clone(),
            commit: report.commit,
            target: report.target,
            binary_sha256: bin_hash.clone(),
            extension_sha256: ext_hash.clone(),
            source: source.to_string(),
            installed_ms: super::now_ms(),
            role: "kept".into(),
        })
    }
    .await;
    match staged {
        Ok(record) => Ok(Staged { dir, record }),
        Err(e) => {
            let _ = make_writable_and_remove(&dir);
            Err(e)
        }
    }
}

fn read_head(path: &Path) -> Result<Vec<u8>, String> {
    let cap = release::FORMAT_HEAD_MAX;
    let mut head = Vec::with_capacity(cap);
    fs::File::open(path)
        .and_then(|f| f.take(cap as u64).read_to_end(&mut head))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(head)
}

/// Re-hashes a version's two files against its record (IR req. 15, 30).
pub(crate) fn verify_files(layout: &Layout, record: &Record) -> Result<(), String> {
    let dir = layout.version_dir(&record.version);
    for (name, want, cap) in [
        (BINARY, &record.binary_sha256, BINARY_MAX),
        (EXTENSION, &record.extension_sha256, EXTENSION_MAX),
    ] {
        let path = dir.join(name);
        #[cfg(unix)]
        let got = release::sha256_file(&path, cap)?;
        #[cfg(windows)]
        let got = windows::hash_if_present(&path, cap)?
            .ok_or_else(|| format!("{} is missing", path.display()))?;
        if &got != want {
            return Err(format!("{} does not match its record", path.display()));
        }
    }
    Ok(())
}

/// The command and extension links are absent or already point into this program folder
/// (IR req. 21). Checked before anything changes.
#[cfg(unix)]
pub(crate) fn check_links(layout: &Layout) -> Result<(), String> {
    for (link, target) in [
        (&layout.command, layout.command_target()),
        (&layout.extension, layout.extension_target()),
    ] {
        match fs::symlink_metadata(link) {
            Err(_) => {}
            Ok(meta)
                if meta.file_type().is_symlink()
                    && fs::read_link(link).ok() == Some(target.clone()) => {}
            Ok(_) => {
                return Err(format!(
                    "{} exists and is not Cataly's link; move it away first",
                    link.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) use windows::{
    check_links, create_links, preflight_extension, remove_all, sync_runtime,
};

/// Creates the links that are missing (first install). The extension folder is created 0700 when
/// absent, and nothing else of OMP's (IR req. 16-17).
#[cfg(unix)]
pub(crate) fn create_links(layout: &Layout) -> Result<(), String> {
    check_links(layout)?;
    for (link, target, mode) in [
        (&layout.command, layout.command_target(), 0o755),
        (&layout.extension, layout.extension_target(), 0o700),
    ] {
        if fs::symlink_metadata(link).is_ok() {
            continue;
        }
        let dir = link.parent().ok_or("a link has no folder")?;
        ensure_dir(dir, mode)?;
        std::os::unix::fs::symlink(&target, link)
            .map_err(|e| format!("{}: {e}", link.display()))?;
    }
    Ok(())
}

/// Moves a staged candidate into its version folder and makes it read-only (folder 0555, binary
/// 0555, extension 0444). An existing folder of the same version is reused when its record matches.
pub(crate) fn place(layout: &Layout, staged: Staged) -> Result<Record, String> {
    let dest = layout.version_dir(&staged.record.version);
    let record = staged.record.clone();
    if dest.exists() {
        match layout.record(&record.version) {
            Some(r)
                if r.binary_sha256 == record.binary_sha256
                    && r.extension_sha256 == record.extension_sha256 =>
            {
                verify_files(layout, &r)?;
                staged.discard();
                return Ok(r);
            }
            _ if layout.current_version().as_deref() == Some(record.version.as_str()) => {
                staged.discard();
                return Err(format!(
                    "version {} is installed with other files; nothing changed",
                    record.version
                ));
            }
            _ => make_writable_and_remove(&dest)?,
        }
    }
    ensure_dir(&layout.versions(), 0o700)?;
    #[cfg(unix)]
    {
        fs::set_permissions(staged.dir.join(BINARY), fs::Permissions::from_mode(0o555))
            .and_then(|()| {
                fs::set_permissions(
                    staged.dir.join(EXTENSION),
                    fs::Permissions::from_mode(0o444),
                )
            })
            .map_err(|e| e.to_string())?;
        fs::rename(&staged.dir, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o555)).map_err(|e| e.to_string())?;
        sync_dir(&layout.versions()).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    atomicwrites::move_atomic(&staged.dir, &dest)
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    layout.write_record(&record)?;
    Ok(record)
}

/// The activation (IR req. 27): a new link with a temporary name renamed over `current`, then the
/// program folder flushed, then the runtime replaced by the version's binary. That copy is made and
/// checked against the record before the link moves, so a version that cannot become the runtime
/// is refused with nothing changed; once the link has moved, the runtime follows it even when the
/// flush fails. A crash between the two renames leaves the runtime behind `current`: a hub started
/// from it catches up first ([`runtime_behind`]), and `status --install` repairs it.
#[cfg(unix)]
pub(crate) fn switch(layout: &Layout, version: &str) -> Result<(), String> {
    let runtime = stage_runtime(layout, version)?;
    let drop_runtime = || {
        if let Some(folder) = &runtime {
            let _ = make_writable_and_remove(folder);
        }
    };
    let tmp = layout
        .root
        .join(format!("current.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(Path::new("versions").join(version), &tmp).map_err(|e| {
        drop_runtime();
        format!("{}: {e}", tmp.display())
    })?;
    fs::rename(&tmp, layout.current()).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        drop_runtime();
        format!("{}: {e}", layout.current().display())
    })?;
    let flushed = sync_dir(&layout.root).map_err(|e| e.to_string());
    let placed = runtime.map_or(Ok(()), |folder| place_runtime(layout, &folder));
    flushed.and(placed)
}

#[cfg(windows)]
pub(crate) use windows::{runtime_behind, switch};

/// Set on the hub a stale runtime handed over to, naming the version it was brought to.
pub(crate) const RUNTIME_SYNCED: &str = "CATALY_RUNTIME_SYNCED";

/// What a hub started from a runtime that is behind `current` runs instead.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Behind {
    /// The verified executable at the stable runtime path.
    pub(crate) run: PathBuf,
    pub(crate) version: String,
}

/// Checked where the hub starts: when the runtime is behind `current` after an interrupted
/// switch, or an installed macOS binary started directly from a version folder, return the
/// verified runtime to run in its place. A failed hand-over must not start an inconsistent hub
/// or a hub at a new path for each version.
#[cfg(unix)]
pub(crate) fn runtime_behind() -> Result<Option<Behind>, String> {
    let Some(exe) = running_exe().ok().and_then(|e| fs::canonicalize(e).ok()) else {
        return Ok(None);
    };
    let from_version_folder = cfg!(target_os = "macos")
        && exe.file_name().is_some_and(|name| name == BINARY)
        && versions_root(&exe).is_some();
    if !from_version_folder && runtime_root(&exe).is_none() {
        return Ok(None);
    }
    let layout = Layout::of_running()?;
    behind(
        &layout,
        release::VERSION,
        from_version_folder,
        std::env::var_os(RUNTIME_SYNCED).as_deref(),
    )
}

/// [`runtime_behind`] for an installed executable of `layout` running version `own`.
#[cfg(unix)]
fn behind(
    layout: &Layout,
    own: &str,
    from_version_folder: bool,
    synced: Option<&OsStr>,
) -> Result<Option<Behind>, String> {
    let Some(version) = layout.current_version() else {
        return Ok(None);
    };
    if version == own && !from_version_folder {
        return Ok(None);
    }
    // Starting the current runtime does not need this lock: the updater can hold it
    // while waiting for the new hub to answer. Starting outside the runtime or repairing it does.
    let _installing = match super::lock::acquire(&layout.lock()).map_err(|e| e.to_string())? {
        super::lock::LockOutcome::Acquired(lock) => lock,
        super::lock::LockOutcome::Held { .. } => {
            return Err("an install or update is switching the hub executable".into());
        }
    };
    let version = layout.current_version().ok_or("no version is active")?;
    if version == own && !from_version_folder {
        return Ok(None);
    }
    if synced == Some(OsStr::new(&version)) {
        return Err(format!(
            "the runtime was brought to {version} and still runs {own}; see `cataly status --install`"
        ));
    }
    sync_runtime(layout).map_err(|error| {
        format!("the runtime stays behind {version} ({error}); see `cataly status --install`")
    })?;
    Ok(Some(Behind {
        run: layout.runtime(),
        version,
    }))
}

/// Makes the runtime the active version's binary when it is not (a switch made by a Cataly from
/// before the runtime, a damaged copy). Returns whether it changed. A package install has none.
#[cfg(unix)]
pub(crate) fn sync_runtime(layout: &Layout) -> Result<bool, String> {
    if layout.package.is_some() {
        return Ok(false);
    }
    let version = layout.current_version().ok_or("no version is active")?;
    match stage_runtime(layout, &version)? {
        Some(folder) => place_runtime(layout, &folder).map(|()| true),
        None => Ok(false),
    }
}

/// A staging folder holding a read-only copy of `version`'s binary, checked against its record
/// while written; `None` when the runtime already holds that binary. A copy a crash left behind
/// goes with the staging folder.
#[cfg(unix)]
fn stage_runtime(layout: &Layout, version: &str) -> Result<Option<PathBuf>, String> {
    let record = layout
        .record(version)
        .ok_or_else(|| format!("version {version} has no record"))?;
    let runtime = layout.runtime();
    // A link would have the kernel run its target's path, not the runtime's.
    if fs::symlink_metadata(&runtime).is_ok_and(|m| m.is_file())
        && release::sha256_file(&runtime, BINARY_MAX).is_ok_and(|h| h == record.binary_sha256)
    {
        return Ok(None);
    }
    let dir = layout.runtime_dir();
    ensure_dir(&dir, 0o700)?;
    check_root(&dir)?;
    let folder = fresh_staging(layout, "runtime")?;
    let copy = folder.join(BINARY);
    let source = layout.version_dir(version).join(BINARY);
    let made = copy_hashed(&source, &copy, BINARY_MAX).and_then(|got| {
        if got != record.binary_sha256 {
            return Err(format!("{} does not match its record", source.display()));
        }
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o555))
            .map_err(|e| format!("{}: {e}", copy.display()))
    });
    match made {
        Ok(()) => Ok(Some(folder)),
        Err(e) => {
            let _ = make_writable_and_remove(&folder);
            Err(e)
        }
    }
}

/// Renames the staged copy over the runtime: a process running the old file keeps it.
#[cfg(unix)]
fn place_runtime(layout: &Layout, folder: &Path) -> Result<(), String> {
    let dir = layout.runtime_dir();
    let runtime = layout.runtime();
    let placed = fs::rename(folder.join(BINARY), &runtime)
        .map_err(|e| format!("{}: {e}", runtime.display()));
    let _ = make_writable_and_remove(folder);
    placed?;
    sync_dir(&dir).map_err(|e| e.to_string())
}

/// Sets the roles from the `current` link, the single source of truth (IR req. 28): the link's
/// version is current; `was` (the current before a switch, if any) becomes previous; a record
/// marked current that the link no longer names becomes previous too (an interrupted switch).
/// Returns what changed.
pub(crate) fn settle_records(layout: &Layout, was: Option<&str>) -> Result<Vec<String>, String> {
    let current = layout.current_version();
    let records = layout.read_records();
    let previous = was
        .filter(|w| Some(*w) != current.as_deref())
        .map(str::to_string)
        .or_else(|| {
            records
                .iter()
                .find(|r| r.role == "current" && Some(&r.version) != current.as_ref())
                .map(|r| r.version.clone())
        })
        .or_else(|| {
            records
                .iter()
                .find(|r| r.role == "previous" && Some(&r.version) != current.as_ref())
                .map(|r| r.version.clone())
        });
    let mut changed = Vec::new();
    for mut r in records {
        let role = if Some(&r.version) == current.as_ref() {
            "current"
        } else if Some(&r.version) == previous.as_ref() {
            "previous"
        } else {
            "kept"
        };
        if r.role != role {
            changed.push(format!("{} {} -> {role}", r.version, r.role));
            r.role = role.into();
            layout.write_record(&r)?;
        }
    }
    Ok(changed)
}

/// Deletes version folders and records that are neither current nor previous (IR req. 29).
pub(crate) fn retain(layout: &Layout) -> Result<(), String> {
    for r in layout.read_records() {
        if r.role == "kept" {
            let dir = layout.version_dir(&r.version);
            if dir.exists() {
                #[cfg(windows)]
                if !windows::remove_kept(&dir)? {
                    continue;
                }
                #[cfg(unix)]
                make_writable_and_remove(&dir)?;
            }
            let _ = fs::remove_file(layout.record_file(&r.version));
        }
    }
    if let Ok(dir) = fs::read_dir(layout.versions()) {
        let known: Vec<String> = layout
            .read_records()
            .into_iter()
            .map(|r| r.version)
            .collect();
        for entry in dir.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !known.contains(&name) {
                make_writable_and_remove(&entry.path())?;
            }
        }
    }
    Ok(())
}

/// The record roles a status line needs.
pub(crate) fn role(layout: &Layout, role: &str) -> Option<Record> {
    layout.read_records().into_iter().find(|r| r.role == role)
}

/// One finding of `status --install` with its repair command (IR req. 31).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Problem {
    pub(crate) path: String,
    pub(crate) what: String,
    pub(crate) repair: String,
}

/// Checks the links and the current version's files; only the records and the runtime (a copy of
/// the current binary, made once that binary checks) are repaired.
pub(crate) fn inspect(layout: &Layout) -> (Vec<String>, Vec<Problem>) {
    let mut problems = Vec::new();
    let mut repaired = Vec::new();
    let Some(current) = layout.current_version() else {
        problems.push(Problem {
            path: layout.current().display().to_string(),
            what: "no version is active".into(),
            repair: if cfg!(windows) {
                "install with install.ps1 or `cataly install --from <folder>`"
            } else {
                "install with install.sh or `cataly install --from <folder>`"
            }
            .into(),
        });
        return (repaired, problems);
    };
    match settle_records(layout, None) {
        Ok(changed) => repaired.extend(changed),
        Err(e) => problems.push(Problem {
            path: layout.root.join("records").display().to_string(),
            what: e,
            repair: "check the folder's permissions".into(),
        }),
    }
    match layout.record(&current) {
        None => problems.push(Problem {
            path: layout.record_file(&current).display().to_string(),
            what: format!("version {current} has no record"),
            repair: if cfg!(windows) {
                "reinstall through install.ps1"
            } else {
                "reinstall through install.sh"
            }
            .into(),
        }),
        Some(r) => match verify_files(layout, &r) {
            Err(e) => {
                let repair = if role(layout, "previous").is_some() {
                    "`cataly rollback`, then `cataly update`"
                } else if cfg!(windows) {
                    "reinstall through install.ps1"
                } else {
                    "reinstall through install.sh"
                };
                problems.push(Problem {
                    path: layout.version_dir(&current).display().to_string(),
                    what: e,
                    repair: repair.into(),
                });
            }
            Ok(()) => match sync_runtime(layout) {
                Ok(true) => {
                    #[cfg(windows)]
                    repaired.push(format!("entrypoints restored for {current}"));
                    #[cfg(unix)]
                    repaired.push(format!("{} -> {current}", layout.runtime().display()));
                }
                Ok(false) => {}
                Err(e) => problems.push(Problem {
                    path: layout.runtime().display().to_string(),
                    what: e,
                    repair: "check the folder's permissions".into(),
                }),
            },
        },
    }
    #[cfg(unix)]
    for (link, target) in [
        (&layout.command, layout.command_target()),
        (&layout.extension, layout.extension_target()),
    ] {
        if fs::read_link(link).ok() != Some(target.clone()) {
            problems.push(Problem {
                path: link.display().to_string(),
                what: "does not link the active version".into(),
                repair: format!("ln -sfn {} {}", target.display(), link.display()),
            });
        }
    }
    #[cfg(windows)]
    if let Err(e) = check_links(layout) {
        problems.push(Problem {
            path: layout.root.display().to_string(),
            what: e,
            repair: "check startup and OMP extension paths before reinstalling".into(),
        });
    }
    (repaired, problems)
}

/// The lowest store schema a binary must know to open the store at `db`, read as the hub reads it
/// (`meta.min_reader`, else the schema version) through a read-only connection that changes
/// nothing; `None` when there is no store.
pub(crate) fn store_floor(db: &Path) -> Result<Option<i64>, String> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    match fs::symlink_metadata(db) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", db.display())),
    }
    let fail = |e: rusqlite::Error| format!("the store {} could not be read: {e}", db.display());
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(fail)?;
    conn.busy_timeout(std::time::Duration::from_millis(250))
        .map_err(fail)?;
    conn.execute_batch("PRAGMA query_only=ON;").map_err(fail)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(fail)?;
    let has_meta: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
            [],
            |r| r.get(0),
        )
        .map_err(fail)?;
    if has_meta == 0 {
        return Ok(Some(version));
    }
    let min_reader = conn
        .query_row("SELECT value FROM meta WHERE key = 'min_reader'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .map_err(fail)?;
    Ok(Some(
        min_reader.and_then(|v| v.parse().ok()).unwrap_or(version),
    ))
}

/// The store copies the hub made before migrating (`<backup>/cataly-v<N>.db`), newest schema first.
pub(crate) fn store_copies(backup_dir: &Path) -> Vec<(i64, PathBuf)> {
    let Ok(dir) = fs::read_dir(backup_dir) else {
        return Vec::new();
    };
    let mut copies: Vec<(i64, PathBuf)> = dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let schema = name
                .to_str()?
                .strip_prefix("cataly-v")?
                .strip_suffix(".db")?
                .parse()
                .ok()?;
            Some((schema, e.path()))
        })
        .collect();
    copies.sort_by_key(|c| std::cmp::Reverse(c.0));
    copies
}

/// Removes the command link and the extension link when they are Cataly's, then the program folder
/// (IR req. 35). Configuration, state, sessions and OMP are never touched.
#[cfg(unix)]
pub(crate) fn remove_all(layout: &Layout) -> Result<(), String> {
    for (link, target) in [
        (&layout.command, layout.command_target()),
        (&layout.extension, layout.extension_target()),
    ] {
        if fs::read_link(link).ok() == Some(target) {
            fs::remove_file(link).map_err(|e| format!("{}: {e}", link.display()))?;
        }
    }
    make_writable_and_remove(&layout.root)
}

#[cfg(test)]
#[path = "install_floor_tests.rs"]
mod floor_tests;

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::fs::Permissions;

    use super::*;
    use crate::sys::fs::tests::scratch;

    fn layout(dir: &Path) -> Layout {
        Layout {
            root: dir.join("data/cataly"),
            command: dir.join("home/.local/bin/cataly"),
            extension: dir.join("home/.omp/agent/extensions/cataly.ts"),
            package: None,
        }
    }

    fn fake_version(l: &Layout, v: &str) {
        let dir = l.version_dir(v);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(BINARY), format!("bin {v}")).unwrap();
        fs::write(dir.join(EXTENSION), format!("ext {v}")).unwrap();
        l.write_record(&Record {
            version: v.into(),
            commit: "c".into(),
            target: TARGET.into(),
            binary_sha256: release::sha256(format!("bin {v}").as_bytes()),
            extension_sha256: release::sha256(format!("ext {v}").as_bytes()),
            source: "test".into(),
            installed_ms: 0,
            role: "kept".into(),
        })
        .unwrap();
    }

    #[test]
    fn a_prefix_over_the_command_parent_keeps_the_command_link_and_old_runtime() {
        let dir = scratch("runtime-prefix");
        let mut l = layout(&dir);
        l.root = dir.join("home/.local");
        prepare_root(&l).unwrap();
        fake_version(&l, "1.0.0");
        switch(&l, "1.0.0").unwrap();
        create_links(&l).unwrap();
        assert_eq!(fs::read_link(&l.command).unwrap(), l.command_target());
        assert_eq!(fs::read_to_string(l.runtime()).unwrap(), "bin 1.0.0");

        fake_version(&l, "2.0.0");
        fs::write(l.version_dir("2.0.0").join(BINARY), "different bytes").unwrap();
        assert!(switch(&l, "2.0.0").unwrap_err().contains("does not match"));
        assert_eq!(l.current_version().as_deref(), Some("1.0.0"));
        assert_eq!(fs::read_to_string(l.runtime()).unwrap(), "bin 1.0.0");
        assert_eq!(fs::read_link(&l.command).unwrap(), l.command_target());
    }

    #[test]
    fn switch_settle_retain_and_repair() {
        let dir = scratch("install-layout");
        let l = layout(&dir);
        prepare_root(&l).unwrap();
        for v in ["1.0.0", "1.1.0", "1.2.0"] {
            fake_version(&l, v);
        }
        let orphan = l.version_dir("0.2.12");
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join(BINARY), "no install record").unwrap();
        switch(&l, "1.0.0").unwrap();
        settle_records(&l, None).unwrap();
        create_links(&l).unwrap();
        assert_eq!(fs::read(&l.command).unwrap(), b"bin 1.0.0");
        switch(&l, "1.1.0").unwrap();
        settle_records(&l, Some("1.0.0")).unwrap();
        retain(&l).unwrap();
        assert_eq!(role(&l, "previous").unwrap().version, "1.0.0");
        assert!(
            !l.version_dir("1.2.0").exists(),
            "neither current nor previous"
        );
        assert!(l.record("1.2.0").is_none());
        assert!(
            !orphan.exists(),
            "a leftover folder without a record is removed"
        );
        assert_eq!(fs::read(&l.extension).unwrap(), b"ext 1.1.0");
        let (fixed, problems) = inspect(&l);
        assert!(fixed.is_empty() && problems.is_empty(), "{problems:?}");

        // Killed between rename and record: the link moved, the records did not.
        switch(&l, "1.0.0").unwrap();
        let (fixed, problems) = inspect(&l);
        assert_eq!(fixed.len(), 2, "{fixed:?}");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(role(&l, "current").unwrap().version, "1.0.0");
        assert_eq!(role(&l, "previous").unwrap().version, "1.1.0");

        // The runtime followed every switch, and a link put there is replaced by a copy again.
        assert_eq!(fs::read(l.runtime()).unwrap(), b"bin 1.0.0");
        fs::remove_file(l.runtime()).unwrap();
        std::os::unix::fs::symlink(l.version_dir("1.0.0").join(BINARY), l.runtime()).unwrap();
        let (fixed, problems) = inspect(&l);
        assert_eq!(
            fixed,
            [format!("{} -> 1.0.0", l.runtime().display())],
            "{problems:?}"
        );
        assert!(fs::symlink_metadata(l.runtime()).unwrap().is_file());
        // A version whose binary no longer matches its record never becomes current or runtime.
        fs::write(l.version_dir("1.1.0").join(BINARY), "evil").unwrap();
        assert!(switch(&l, "1.1.0").unwrap_err().contains("does not match"));
        assert_eq!(l.current_version().as_deref(), Some("1.0.0"));
        assert_eq!(fs::read(l.runtime()).unwrap(), b"bin 1.0.0");
        assert_eq!(
            fs::read_dir(l.runtime_dir()).unwrap().count(),
            1,
            "no copy left"
        );

        // Tampered file and a foreign link are reported with a repair command.
        fs::write(l.version_dir("1.0.0").join(BINARY), "evil").unwrap();
        fs::remove_file(&l.command).unwrap();
        let (_, problems) = inspect(&l);
        assert_eq!(problems.len(), 2, "{problems:?}");
        fs::write(&l.command, "mine").unwrap();
        assert!(check_links(&l).unwrap_err().contains("move it away"));
        remove_all(&l).unwrap();
        assert!(!l.root.exists());
        assert!(l.command.exists(), "a file Cataly did not create stays");
    }

    /// A small program of its own, built with the toolchain running the tests: it holds on until
    /// its stdin closes, and `tag` makes the two builds differ in bytes. A system program does not
    /// do for a copy run from another path and name: Ubuntu 26.04's `sleep` is one multi-call
    /// `coreutils` that refuses to run as `cataly`, and a copy of a macOS system binary is killed
    /// for its signature. A Rust binary is neither (its signature, where there is one, is the
    /// linker's own and travels with the copy), and is far under the size limit of a binary (the
    /// test executable itself is not).
    fn holder(dir: &Path, tag: &str) -> PathBuf {
        let source = dir.join(format!("holder-{tag}.rs"));
        let program = dir.join(format!("holder-{tag}"));
        fs::write(
            &source,
            format!(
                "fn main() {{ if std::env::args().count() > 99 {{ println!(\"{tag}\"); }} \
                 let mut input = std::io::stdin(); let mut buf = [0u8; 64]; \
                 while std::io::Read::read(&mut input, &mut buf).is_ok_and(|n| n > 0) {{}} }}"
            ),
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let built = std::process::Command::new(rustc)
            .args(["--edition", "2021", "-C", "debuginfo=0", "-o"])
            .arg(&program)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "rustc could not build the test program: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        program
    }

    /// A version whose binary is a copy of `program`.
    fn real_version(l: &Layout, v: &str, program: &Path) {
        let bytes = fs::read(program).unwrap();
        let dir = l.version_dir(v);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(BINARY), &bytes).unwrap();
        fs::set_permissions(dir.join(BINARY), Permissions::from_mode(0o555)).unwrap();
        fs::write(dir.join(EXTENSION), "ext").unwrap();
        l.write_record(&Record {
            version: v.into(),
            commit: "c".into(),
            target: TARGET.into(),
            binary_sha256: release::sha256(&bytes),
            extension_sha256: release::sha256(b"ext"),
            source: "test".into(),
            installed_ms: 0,
            role: "kept".into(),
        })
        .unwrap();
    }

    /// Starts `program` with stdin held open; a file another test's fork briefly holds open for
    /// writing is tried again.
    fn start(program: &Path, args: &[&str]) -> std::process::Child {
        for _ in 0..100 {
            match std::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
            {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                started => return started.unwrap(),
            }
        }
        panic!("{} stayed busy", program.display());
    }

    /// The file the kernel runs for `pid`, as the OS reports it (on macOS, the path privacy
    /// grants are checked against).
    fn image(pid: u32) -> PathBuf {
        if cfg!(target_os = "linux") {
            return fs::read_link(format!("/proc/{pid}/exe")).unwrap();
        }
        let out = std::process::Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "txt", "-Fn"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(text.lines().find_map(|l| l.strip_prefix('n')).unwrap())
    }

    /// Update and rollback with real executables: every start runs the one runtime path, a running
    /// process keeps its file through each switch, and the runtime holds the version's exact bytes
    /// (so its code signature, whatever it is).
    #[test]
    fn the_hub_runs_from_one_path_across_update_and_rollback() {
        let dir = scratch("install-runtime");
        let l = layout(&dir);
        prepare_root(&l).unwrap();
        real_version(&l, "1.0.0", &holder(&dir, "old"));
        real_version(&l, "1.1.0", &holder(&dir, "new"));
        let bytes = |v: &str| fs::read(l.version_dir(v).join(BINARY)).unwrap();
        switch(&l, "1.0.0").unwrap();
        settle_records(&l, None).unwrap();
        let runtime = l.runtime();
        assert!(fs::symlink_metadata(&runtime).unwrap().is_file());
        assert_eq!(fs::metadata(&runtime).unwrap().mode() & 0o7777, 0o555);
        assert_eq!(fs::read(&runtime).unwrap(), bytes("1.0.0"));
        assert_eq!(runtime_root(&runtime), Some(l.root.clone()));
        assert_eq!(runtime_root(&l.version_dir("1.0.0").join(BINARY)), None);
        let real = fs::canonicalize(&runtime).unwrap();
        let mut first = start(&runtime, &["60"]);
        assert_eq!(image(first.id()), real);

        // Update: the running process keeps its file; the next start runs 1.1.0 at the same path.
        switch(&l, "1.1.0").unwrap();
        settle_records(&l, Some("1.0.0")).unwrap();
        assert!(
            first.try_wait().unwrap().is_none(),
            "the old process still runs"
        );
        assert_eq!(fs::read(&runtime).unwrap(), bytes("1.1.0"));
        if cfg!(target_os = "linux") {
            let replaced = image(first.id());
            assert_eq!(
                replaced,
                PathBuf::from(format!("{}{REPLACED}", real.display()))
            );
            assert_eq!(live(replaced), real, "a restart in place runs the runtime");
        }
        let mut second = start(&runtime, &[]);
        assert_eq!(image(second.id()), real);

        // Rollback: the same path again, with 1.0.0's bytes; nothing running was touched.
        switch(&l, "1.0.0").unwrap();
        settle_records(&l, Some("1.1.0")).unwrap();
        assert_eq!(fs::read(&runtime).unwrap(), bytes("1.0.0"));
        let mut third = start(&runtime, &["60"]);
        assert_eq!(image(third.id()), real);
        for child in [&mut first, &mut second] {
            assert!(child.try_wait().unwrap().is_none());
        }
        for child in [&mut first, &mut second, &mut third] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(
            fs::read_dir(l.runtime_dir()).unwrap().count(),
            1,
            "no copy left"
        );
    }

    /// After an interrupted switch the old image yields to the verified stable executable.
    /// A concurrent install or a failed repair must not start the old image or use a different path.
    #[test]
    fn a_runtime_behind_current_hands_the_hub_over() {
        let dir = scratch("install-behind");
        let l = layout(&dir);
        prepare_root(&l).unwrap();
        for v in ["1.0.0", "1.1.0"] {
            fake_version(&l, v);
        }
        switch(&l, "1.0.0").unwrap();
        let interrupted = l.root.join("current.tmp");
        std::os::unix::fs::symlink("versions/1.1.0", &interrupted).unwrap();
        fs::rename(&interrupted, l.current()).unwrap();

        assert_eq!(
            behind(&l, "1.1.0", false, None),
            Ok(None),
            "the current version runs"
        );
        let super::super::lock::LockOutcome::Acquired(owner) =
            super::super::lock::acquire(&l.lock()).unwrap()
        else {
            panic!("fixture should hold install lock");
        };
        assert!(
            behind(&l, "1.0.0", false, None)
                .unwrap_err()
                .contains("is switching")
        );
        assert_eq!(fs::read(l.runtime()).unwrap(), b"bin 1.0.0");
        drop(owner);
        assert_eq!(
            behind(&l, "1.0.0", false, None),
            Ok(Some(Behind {
                run: l.runtime(),
                version: "1.1.0".into(),
            }))
        );
        assert_eq!(fs::read(l.runtime()).unwrap(), b"bin 1.1.0");
        assert!(
            behind(&l, "1.0.0", false, Some(OsStr::new("1.1.0")))
                .unwrap_err()
                .contains("still runs 1.0.0")
        );

        // The runtime is behind again and cannot be replaced. Do not run from another path.
        let back = l.root.join("current.tmp");
        std::os::unix::fs::symlink("versions/1.0.0", &back).unwrap();
        fs::rename(&back, l.current()).unwrap();
        fs::remove_file(l.runtime()).unwrap();
        fs::create_dir(l.runtime()).unwrap();
        assert!(
            behind(&l, "1.1.0", false, None)
                .unwrap_err()
                .contains("runtime stays behind")
        );
        fs::write(l.version_dir("1.0.0").join(BINARY), "evil").unwrap();
        assert!(
            behind(&l, "1.1.0", false, None)
                .unwrap_err()
                .contains("does not match")
        );
    }

    #[test]
    fn a_direct_macos_hub_start_moves_to_the_stable_runtime_even_if_current() {
        let dir = scratch("install-direct");
        let l = layout(&dir);
        prepare_root(&l).unwrap();
        fake_version(&l, "1.0.0");
        switch(&l, "1.0.0").unwrap();
        fs::remove_file(l.runtime()).unwrap();

        assert_eq!(
            behind(&l, "1.0.0", true, None),
            Ok(Some(Behind {
                run: l.runtime(),
                version: "1.0.0".into(),
            })),
        );
        assert_eq!(fs::read(l.runtime()).unwrap(), b"bin 1.0.0");
        assert_eq!(behind(&l, "1.0.0", false, None), Ok(None));
    }

    #[test]
    fn root_must_be_private() {
        let dir = scratch("install-root");
        let l = layout(&dir);
        prepare_root(&l).unwrap();
        fs::set_permissions(&l.root, Permissions::from_mode(0o777)).unwrap();
        assert!(prepare_root(&l).unwrap_err().contains("chmod 700"));
    }
}
