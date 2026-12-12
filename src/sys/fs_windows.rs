//! Windows access checks use the process token and opened handles, not environment usernames or
//! filesystem attributes that merely look like Unix permission bits.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use cigar_windows_ipc::PrivateStorageDirectory;
use win_security_identifier::{GetCurrentSid, SecurityIdentifier};
use windows_permissions::constants::{SeObjectType, SecurityInformation};
use windows_permissions::wrappers::{
    ConvertSecurityDescriptorToStringSecurityDescriptor, ConvertSidToStringSid, GetAce,
    GetSecurityInfo, SetSecurityInfo,
};
use windows_permissions::{LocalBox, SecurityDescriptor, Sid};

use super::FsError;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const FILE_SHARE_READ: u32 = 0x0001;
const FILE_SHARE_WRITE: u32 = 0x0002;
const ADMINISTRATORS: &str = "S-1-5-32-544";

const FILE_OBJECT: SeObjectType = SeObjectType::SE_FILE_OBJECT;

#[derive(Debug)]
struct PolicyError(&'static str);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PolicyError {}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, PolicyError(reason))
}

fn private_result<T>(path: &Path, result: io::Result<T>) -> Result<T, FsError> {
    result.map_err(|e| {
        // Our policy refusals have static explanations; keep OS access/sharing errors as I/O.
        if let Some(error) = e
            .get_ref()
            .and_then(|error| error.downcast_ref::<PolicyError>())
        {
            return FsError::NotPrivate {
                path: path.to_path_buf(),
                reason: error.0,
            };
        }
        FsError::io(path, e)
    })
}

/// The numeric SID of the process token's user, not its default owner or an environment value.
pub(crate) fn owner_sid() -> io::Result<&'static str> {
    static OWNER: OnceLock<String> = OnceLock::new();
    if let Some(owner) = OWNER.get() {
        return Ok(owner);
    }
    let sid = SecurityIdentifier::get_current_user_sid().map_err(io::Error::other)?;
    Ok(OWNER.get_or_init(|| sid.to_string()))
}

fn descriptor_owner(descriptor: &SecurityDescriptor) -> io::Result<OsString> {
    let owner = descriptor
        .owner()
        .ok_or_else(|| refused("security descriptor has no owner"))?;
    ConvertSidToStringSid(owner)
}

fn require_owner(descriptor: &SecurityDescriptor) -> io::Result<()> {
    if descriptor_owner(descriptor)?.to_str() != Some(owner_sid()?) {
        return Err(refused("owned by another Windows user"));
    }
    Ok(())
}

/// Verifies ownership of the connected pipe itself (or another file object), without a name lookup.
pub(crate) fn check_owner_handle(handle: &impl AsRawHandle) -> io::Result<()> {
    let descriptor = GetSecurityInfo(handle, FILE_OBJECT, SecurityInformation::Owner)?;
    require_owner(&descriptor)
}

fn trusted_trustee(sid: &str, owner: &str) -> bool {
    // SYSTEM and administrators are privileged independently of this discretionary ACL. Owner
    // Rights represents the verified object's owner, not a group that includes other users.
    matches!(sid, "S-1-5-18" | ADMINISTRATORS | "S-1-3-4") || sid == owner
}

fn read_only_rights(rights: &str) -> bool {
    if let Some(hex) = rights.strip_prefix("0x") {
        // GENERIC_READ, GENERIC_EXECUTE, SYNCHRONIZE, READ_CONTROL, FILE_READ_DATA,
        // FILE_READ_EA, FILE_EXECUTE, FILE_READ_ATTRIBUTES. No create/delete/write/ACL changes.
        return u32::from_str_radix(hex, 16).is_ok_and(|mask| mask & !0xa012_00a9 == 0);
    }
    let allowed = [b"FR", b"FX", b"GR", b"GX", b"RC"];
    let (tokens, rest) = rights.as_bytes().as_chunks::<2>();
    rest.is_empty() && tokens.iter().all(|token| allowed.contains(&token))
}

#[derive(Clone, Copy)]
enum Access {
    Private,
    ReadOnlyForOthers,
    StorageDirectory,
    StorageSidecar,
}

fn check_access(descriptor: &SecurityDescriptor, access: Access) -> io::Result<()> {
    let owner = owner_sid()?;
    let actual = descriptor_owner(descriptor)?;
    if actual.to_str() != Some(owner) {
        // SQLite uses the default token owner for its own files. An elevated administrator can
        // get Administrators rather than TokenUser there; accept only an enabled membership and a
        // DACL still scoped to this user and the privileged principals. This never permits a
        // group-owned pipe, credential, transcript, or state directory.
        if !matches!(access, Access::StorageSidecar) || actual.to_str() != Some(ADMINISTRATORS) {
            return Err(refused("owned by another Windows user"));
        }
        let admin: SecurityIdentifier = ADMINISTRATORS.parse().map_err(io::Error::other)?;
        if !SecurityIdentifier::is_current_user_member_of(admin.as_sid())
            .map_err(io::Error::other)?
        {
            return Err(refused("owned by another Windows user"));
        }
    }
    let dacl = descriptor
        .dacl()
        .ok_or_else(|| refused("security descriptor has no restrictive DACL"))?;
    // Let Windows render the live ACL to SDDL. Avoid interpreting raw variable-length ACEs or
    // granting access based on an unrecognized conditional, object-specific or callback ACE.
    let text =
        ConvertSecurityDescriptorToStringSecurityDescriptor(descriptor, SecurityInformation::Dacl)?;
    let text = text.to_str().ok_or_else(|| refused("unrecognized DACL"))?;
    let list = text
        .strip_prefix("D:")
        .ok_or_else(|| refused("unrecognized DACL"))?;
    let (control, entries) = list.split_once('(').unwrap_or((list, ""));
    let mut control = control;
    while !control.is_empty() {
        control = control
            .strip_prefix("AR")
            .or_else(|| control.strip_prefix("AI"))
            .or_else(|| control.strip_prefix('P'))
            .ok_or_else(|| refused("unrecognized DACL control flags"))?;
    }
    let mut inherits_owner_access = false;
    if !entries.is_empty() {
        let entries = entries
            .strip_suffix(')')
            .ok_or_else(|| refused("unrecognized DACL"))?;
        for (index, ace) in (0u32..).zip(entries.split(")(")) {
            let fields: Vec<_> = ace.split(';').collect();
            let [kind, flags, rights, "", "", _] = fields.as_slice() else {
                return Err(refused("unrecognized DACL entry"));
            };
            if *kind == "D" {
                continue;
            }
            if *kind != "A" {
                return Err(refused("unrecognized DACL entry type"));
            }
            // SDDL may spell the current token SID as a well-known alias (for example LA
            // for a local Administrator). Compare the numeric trustee from this exact ACL.
            let entry = GetAce(dacl, index)?;
            let sid = entry
                .sid()
                .ok_or_else(|| refused("DACL entry has no trustee"))?;
            let numeric = ConvertSidToStringSid(sid)?;
            let sid = numeric
                .to_str()
                .ok_or_else(|| refused("invalid trustee SID"))?;
            let readable = matches!(access, Access::ReadOnlyForOthers) && read_only_rights(rights);
            if !(trusted_trustee(sid, owner) || readable) {
                return Err(refused(
                    "other Windows users are granted access by the DACL",
                ));
            }
            if sid == owner && flags.contains("OI") && matches!(*rights, "FA" | "0x1f01ff") {
                inherits_owner_access = true;
            }
        }
    }
    if matches!(access, Access::StorageDirectory) && !inherits_owner_access {
        return Err(refused(
            "database sidecars would not inherit an owner-only DACL",
        ));
    }
    Ok(())
}

fn check_access_handle(handle: &impl AsRawHandle, access: Access) -> io::Result<()> {
    let descriptor = GetSecurityInfo(
        handle,
        FILE_OBJECT,
        SecurityInformation::Owner | SecurityInformation::Dacl,
    )?;
    check_access(&descriptor, access)
}

/// Authenticate a live Windows object against the owner-private DACL policy (including pipes).
pub(crate) fn check_private_handle(handle: &impl AsRawHandle) -> io::Result<()> {
    check_access_handle(handle, Access::Private)
}

/// A transcript or containing directory may be readable, but not writable, by other users.
pub(crate) fn check_transcript_handle(handle: &impl AsRawHandle) -> io::Result<()> {
    check_access_handle(handle, Access::ReadOnlyForOthers)
}

fn replace_dacl(file: &mut File, inheritance: &str) -> io::Result<()> {
    set_dacl(file, &format!("D:P(A;{inheritance};FA;;;{})", owner_sid()?))
}

fn set_dacl(file: &mut File, sddl: &str) -> io::Result<()> {
    let descriptor: LocalBox<SecurityDescriptor> = sddl.parse()?;
    let dacl = descriptor
        .dacl()
        .ok_or_else(|| refused("missing owner DACL"))?;
    SetSecurityInfo(
        file,
        FILE_OBJECT,
        SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
        None,
        None,
        Some(dacl),
        None,
    )
}

fn reserved_name(name: &str) -> bool {
    let stem = name
        .split_once('.')
        .map_or(name, |(stem, _)| stem)
        .trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn unambiguous_components(path: &Path) -> bool {
    path.components().all(|component| match component {
        Component::Prefix(prefix) => {
            path.is_absolute() && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        Component::RootDir => path.is_absolute(),
        Component::ParentDir => false,
        Component::Normal(name) => name.to_str().is_some_and(|name| {
            !name.ends_with(['.', ' '])
                && !name
                    .chars()
                    .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
                && !reserved_name(name)
        }),
        Component::CurDir => true,
    })
}

/// Make a local disk path absolute without accepting ambiguous Win32 path namespaces.
pub(crate) fn local_path(path: &Path) -> io::Result<PathBuf> {
    let invalid =
        || refused("requires a local Windows path without aliases or alternate data streams");
    if !unambiguous_components(path) {
        return Err(invalid());
    }
    let absolute = std::path::absolute(path)?;
    if absolute.is_absolute() && unambiguous_components(&absolute) {
        Ok(absolute)
    } else {
        Err(invalid())
    }
}

fn directory(path: &Path, access: u32, sharing: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused("is or traverses a Windows reparse point"));
    }
    if !meta.is_dir() {
        return Err(refused("not a directory"));
    }
    Ok(file)
}

fn pin_directories(path: &Path, create: bool) -> io::Result<Vec<File>> {
    let mut ancestors: Vec<_> = path.ancestors().collect();
    ancestors.reverse();
    let mut pinned = Vec::with_capacity(ancestors.len());
    for dir in ancestors {
        let open = || pin_directory(dir);
        let file = match open() {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                // Supply the protected inheritable DACL at CreateDirectoryW, not after a window
                // in which an inherited public DACL could admit someone else's write handles.
                PrivateStorageDirectory::open(dir, true)?;
                open()?
            }
            result => result?,
        };
        pinned.push(file);
    }
    Ok(pinned)
}

fn pin_directory(path: &Path) -> io::Result<File> {
    // NTFS opens the destination directory with FILE_WRITE_DATA when MoveFileEx publishes a
    // sibling. A no-write-sharing pin therefore blocks our own atomic writes. Share writes only
    // on directories whose live DACL prevents other users from writing, and never share DELETE.
    // Keep the original no-write pin on untrusted ancestors, which a caller might be traversing.
    let access = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES;
    let file = directory(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
    let acl = directory(path, READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ);
    if acl.is_ok_and(|acl| check_access_handle(&acl, Access::ReadOnlyForOthers).is_ok()) {
        return Ok(file);
    }
    directory(path, access, FILE_SHARE_READ)
}

fn parent_path(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| refused("has no parent directory"))
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    options
}

fn check_regular_file(file: &File) -> io::Result<()> {
    let info = winapi_util::file::information(file)?;
    if info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(refused("is a Windows reparse point"));
    }
    if !file.metadata()?.is_file() || !winapi_util::file::typ(file)?.is_disk() {
        return Err(refused("not a regular file"));
    }
    if info.number_of_links() != 1 {
        return Err(refused("has more than one link"));
    }
    Ok(())
}

fn check_file(file: &File) -> io::Result<()> {
    check_regular_file(file)?;
    check_private_handle(file)
}

/// Reject reparse points in the entire path, including the leaf. The caller still validates the
/// opened file itself; path checks and subsequent independent opens are not interchangeable.
pub(crate) fn windows_no_reparse(path: &Path) -> io::Result<()> {
    let path = local_path(path)?;
    let _parents = path
        .parent()
        .map(|parent| pin_directories(parent, false))
        .transpose()?;
    let file = file_options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused("is a Windows reparse point"));
    }
    Ok(())
}

/// Prepares an ordinary local path with its parents pinned until the caller opens the leaf.
pub(crate) fn windows_transcript_path(path: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    let path = local_path(path)?;
    let parents = path
        .parent()
        .map(|parent| pin_directories(parent, false))
        .transpose()?;
    Ok((path, parents.unwrap_or_default()))
}

fn pinned_private_dir(path: &Path, create: bool, access: Access) -> io::Result<Vec<File>> {
    let pins = pin_directories(path, create)?;
    // Access to security descriptor information is not inherent in the preceding list access.
    let file = directory(path, READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ)?;
    check_access_handle(&file, access)?;
    Ok(pins)
}

/// Pin one private component beneath an already pinned parent. Publishers need write sharing
/// on the destination parent; no component permits removal or renaming while it is in use.
pub(crate) fn pin_workspace_dir(path: &Path, publish_into: bool) -> io::Result<File> {
    let sharing = if publish_into {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    } else {
        FILE_SHARE_READ
    };
    let file = directory(
        &local_path(path)?,
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL,
        sharing,
    )?;
    check_private_handle(&file)?;
    if path.canonicalize()?.as_os_str() != path.as_os_str() {
        return Err(refused("workspace directory uses a Windows path alias"));
    }
    Ok(file)
}

/// Only this fixed stream on a pinned workspace directory is internal metadata. Validate the
/// entire directory name before appending it; ordinary caller paths never allow stream syntax.
pub(crate) fn workspace_stream(path: &Path, create: bool) -> io::Result<File> {
    let mut name = local_path(path)?.into_os_string();
    name.push(":cataly.workspace");
    let stream = file_options()
        .read(true)
        .write(create)
        .create_new(create)
        .share_mode(FILE_SHARE_READ)
        .open(name)?;
    check_private_handle(&stream)?;
    Ok(stream)
}

/// Open a single-link disk file without following intermediate links or accepting aliases.
pub(crate) fn open_workspace_file(path: &Path) -> io::Result<File> {
    let path = local_path(path)?;
    let _parents = pin_directories(parent_path(&path)?, false)?;
    let file = file_options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)?;
    check_regular_file(&file)?;
    if path.canonicalize()?.as_os_str() != path.as_os_str() {
        return Err(refused("workspace file uses a Windows path alias"));
    }
    Ok(file)
}

/// Keeps a checked database directory and its ancestors pinned while SQLite uses path-based I/O.
pub(crate) fn pin_private_storage(path: &Path) -> Result<Vec<File>, FsError> {
    private_result(
        path,
        local_path(path)
            .and_then(|path| pinned_private_dir(&path, false, Access::StorageDirectory)),
    )
}

/// Checks a real directory's handle and owner-only DACL (including inherited entries).
pub(crate) fn check_private_dir(path: &Path) -> Result<(), FsError> {
    private_result(
        path,
        local_path(path)
            .and_then(|path| pinned_private_dir(&path, false, Access::Private).map(drop)),
    )
}

/// Canonicalizes a private directory while its checked components are pinned.
pub(crate) fn canonical_private_directory(path: &Path) -> io::Result<PathBuf> {
    let path = local_path(path)?;
    let _pins = pinned_private_dir(&path, false, Access::Private)?;
    path.canonicalize()
}

/// Creates missing directories with a protected owner-only ACL and checks the destination.
pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), FsError> {
    private_result(
        path,
        local_path(path)
            .and_then(|path| pinned_private_dir(&path, true, Access::Private).map(drop)),
    )
}

/// Atomically claims a new staging directory inside a checked private parent, without replacing.
pub(crate) fn create_private_dir(path: &Path) -> Result<(), FsError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let create = || {
        let path = local_path(path)?;
        let parent = parent_path(&path)?;
        let _pins = pinned_private_dir(parent, false, Access::Private)?;
        let temporary = parent.join(format!(
            ".cataly-{}-{}.mkdir",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::symlink_metadata(&temporary) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        }
        PrivateStorageDirectory::open(&temporary, true)?;
        if let Err(e) = atomicwrites::move_atomic(&temporary, &path) {
            let _ = fs::remove_dir(&temporary);
            return Err(e);
        }
        Ok(())
    };
    private_result(path, create())
}

/// Tightens only an existing real directory already owned by the token user.
pub(crate) fn claim_private_dir(path: &Path) -> Result<bool, FsError> {
    let claim = || {
        let path = local_path(path)?;
        let mut pins = pin_directories(&path, true)?;
        let file = directory(&path, READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ)?;
        let descriptor = GetSecurityInfo(
            &file,
            FILE_OBJECT,
            SecurityInformation::Owner | SecurityInformation::Dacl,
        )?;
        require_owner(&descriptor)?;
        if check_access(&descriptor, Access::Private).is_ok() {
            return Ok(false);
        }
        drop(file);
        drop(pins.pop());
        // SetSecurityInfo does not propagate ACEs to existing children for a handle opened with
        // MAXIMUM_ALLOWED. Do not rewrite descendants (which may include untrusted junctions).
        // Recheck the owner on the very handle being changed after releasing the original pin.
        let mut file = directory(&path, MAXIMUM_ALLOWED, 0)?;
        check_owner_handle(&file)?;
        replace_dacl(&mut file, "OICI")?;
        check_access_handle(&file, Access::Private)?;
        Ok(true)
    };
    private_result(path, claim())
}

pub(crate) fn open_checked_private(path: &Path) -> Result<Option<File>, FsError> {
    open_checked(path, Access::Private)
}

/// Inspect a sidecar without reading bytes or accepting an untrusted file at its destination.
pub(crate) fn open_checked_sidecar(path: &Path) -> Result<Option<File>, FsError> {
    open_checked(path, Access::StorageSidecar)
}

fn open_checked(path: &Path, access: Access) -> Result<Option<File>, FsError> {
    let opened = || -> io::Result<File> {
        let path = local_path(path)?;
        let _parents = pin_directories(parent_path(&path)?, false)?;
        let file = file_options().read(true).open(path)?;
        check_regular_file(&file)?;
        check_access_handle(&file, access)?;
        Ok(file)
    };
    match opened() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => private_result(path, result.map(Some)),
    }
}

fn canonical_leaf(path: &Path) -> io::Result<PathBuf> {
    let directory = parent_path(path)?.canonicalize()?;
    let parent = self::directory(
        &directory,
        READ_CONTROL | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ,
    )?;
    check_owner_handle(&parent)?;
    let leaf = path
        .file_name()
        .ok_or_else(|| refused("has no file name"))?;
    Ok(directory.join(leaf))
}

/// Creates a single-link private file with the protected DACL supplied at file creation.
pub(crate) fn create_private(path: &Path) -> Result<File, FsError> {
    let created = || {
        let path = local_path(path)?;
        let _parents = pin_directories(parent_path(&path)?, false)?;
        let path = canonical_leaf(&path)?;
        cigar_windows_ipc::create_owner_only_credential_file(&path)
    };
    private_result(path, created())
}

/// Opens an existing validated file, or creates a protected file before appending to it.
pub(crate) fn open_append_private(path: &Path) -> Result<File, FsError> {
    let opened = || {
        let path = local_path(path)?;
        let _parents = pin_directories(parent_path(&path)?, false)?;
        let open = || file_options().read(true).append(true).open(&path);
        let file = match open() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let canonical = canonical_leaf(&path)?;
                match cigar_windows_ipc::create_owner_only_credential_file(&canonical) {
                    Ok(created) => drop(created),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                open()?
            }
            result => result?,
        };
        check_file(&file)?;
        Ok(file)
    };
    private_result(path, opened())
}

pub(super) fn publication_path(
    path: &Path,
    replace: bool,
) -> Result<(PathBuf, Vec<File>), FsError> {
    let prepare = || {
        let path = local_path(path)?;
        let parents = pin_directories(parent_path(&path)?, false)?;
        let path = canonical_leaf(&path)?;
        if replace {
            match file_options().read(true).open(&path) {
                Ok(existing) => check_file(&existing)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok((path, parents))
    };
    private_result(path, prepare())
}

pub(super) fn publish_move(src: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    if replace {
        atomicwrites::replace_atomic(src, dst)
    } else {
        atomicwrites::move_atomic(src, dst)
    }
}

/// Opens a checked file without delete sharing; `create` never truncates existing PID data.
pub(crate) fn lock_file(path: &Path, create: bool) -> io::Result<(File, Vec<File>)> {
    let path = local_path(path)?;
    let parents = pin_directories(parent_path(&path)?, false)?;
    let open = || {
        file_options()
            .read(true)
            .write(create)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
    };
    let file = match open() {
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            let canonical = canonical_leaf(&path)?;
            cigar_windows_ipc::open_or_create_owner_only_lock_file(&canonical)?
        }
        result => result?,
    };
    check_file(&file)?;
    Ok((file, parents))
}

/// Applies a protected private DACL to a regular file owned by this user (SQLite backup).
pub(crate) fn set_owner_only(path: &Path) -> Result<(), FsError> {
    let applied = || {
        let path = local_path(path)?;
        let _parents = pin_directories(parent_path(&path)?, false)?;
        let mut file = file_options()
            .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
            .open(&path)?;
        check_regular_file(&file)?;
        let descriptor = GetSecurityInfo(
            &file,
            FILE_OBJECT,
            SecurityInformation::Owner | SecurityInformation::Dacl,
        )?;
        if descriptor_owner(&descriptor)?.to_str() != Some(owner_sid()?) {
            // `VACUUM INTO` can use the elevated token's group owner like WAL/SHM. Require a
            // restrictive inherited DACL before changing that new database to the exact user SID.
            check_access(&descriptor, Access::StorageSidecar)?;
            file = file_options()
                .access_mode(READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES)
                .open(&path)?;
            check_regular_file(&file)?;
            check_access_handle(&file, Access::StorageSidecar)?;
            let owner: LocalBox<Sid> = owner_sid()?.parse()?;
            SetSecurityInfo(
                &mut file,
                FILE_OBJECT,
                SecurityInformation::Owner,
                Some(&owner),
                None,
                None,
                None,
            )?;
        }
        replace_dacl(&mut file, "")?;
        check_file(&file)
    };
    private_result(path, applied())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tests::scratch;
    use super::*;

    pub(crate) fn grant_world_read(path: &Path) {
        let mut file = file_options()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .open(path)
            .unwrap();
        let inheritance = if file.metadata().unwrap().is_dir() {
            "OICI"
        } else {
            ""
        };
        set_dacl(
            &mut file,
            &format!(
                "D:P(A;{inheritance};FA;;;{})(A;{inheritance};FR;;;WD)",
                owner_sid().unwrap()
            ),
        )
        .unwrap();
    }

    #[test]
    fn windows_refuses_world_read_even_with_a_protected_dacl() {
        let root = scratch("win-acl");
        let file = root.join("secret");
        super::super::write_atomic(&file, b"token").unwrap();
        grant_world_read(&file);
        assert!(matches!(
            super::super::read_private(&file, 64),
            Err(FsError::NotPrivate { .. })
        ));
        let handle = file_options().read(true).open(&file).unwrap();
        assert!(
            check_transcript_handle(&handle).is_ok(),
            "world-read is fine for transcripts"
        );
        drop(handle);

        let folder = root.join("folder");
        ensure_private_dir(&folder).unwrap();
        grant_world_read(&folder);
        assert!(matches!(
            check_private_dir(&folder),
            Err(FsError::NotPrivate { .. })
        ));
        assert!(claim_private_dir(&folder).unwrap());
        assert!(!claim_private_dir(&folder).unwrap());
        assert!(check_private_dir(&folder).is_ok());
    }

    #[test]
    fn windows_staging_directory_creation_does_not_take_an_existing_name() {
        let root = scratch("win-exclusive-dir");
        let folder = root.join("stage");
        create_private_dir(&folder).unwrap();
        let retained = folder.join("keep");
        super::super::write_atomic(&retained, b"retained").unwrap();
        assert!(create_private_dir(&folder).is_err());
        assert_eq!(
            super::super::read_private(&retained, 64).unwrap().unwrap(),
            b"retained"
        );
        assert_eq!(fs::read_dir(&*root).unwrap().count(), 1);
    }

    #[test]
    fn windows_directory_pins_allow_private_publication_but_not_replacement() {
        const FILE_WRITE_DATA: u32 = 0x0002;
        let root = scratch("win-pin-publication");
        let folder = root.join("pinned");
        ensure_private_dir(&folder).unwrap();
        let pin = pin_directory(&folder).unwrap();
        super::super::write_atomic(&folder.join("state"), b"new").unwrap();
        assert_eq!(
            super::super::read_private(&folder.join("state"), 32).unwrap(),
            Some(b"new".to_vec())
        );
        assert!(fs::rename(&folder, root.join("moved")).is_err());
        assert!(folder.join("state").is_file());
        drop(pin);

        let mut handle = directory(
            &folder,
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )
        .unwrap();
        set_dacl(
            &mut handle,
            &format!("D:P(A;OICI;FA;;;{})(A;;FW;;;WD)", owner_sid().unwrap()),
        )
        .unwrap();
        drop(handle);
        let _pin = pin_directory(&folder).unwrap();
        let denied = directory(
            &folder,
            FILE_WRITE_DATA | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )
        .unwrap_err();
        assert_eq!(denied.raw_os_error(), Some(32));
    }

    #[test]
    fn windows_rejects_junctions_and_hard_links_without_touching_targets() {
        let root = scratch("win-reparse");
        let real = root.join("target");
        ensure_private_dir(&real).unwrap();
        let secret = real.join("secret");
        super::super::write_atomic(&secret, b"token").unwrap();

        // Unlike symbolic links, directory junctions do not require Developer Mode or special
        // privileges. Use constant relative names so no path is interpolated as shell syntax.
        let output = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", "redirect", "target"])
            .current_dir(&*root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let junction = root.join("redirect");
        assert!(matches!(
            claim_private_dir(&junction),
            Err(FsError::NotPrivate { .. })
        ));
        assert!(matches!(
            super::super::read_private(&junction.join("secret"), 64),
            Err(FsError::NotPrivate { .. })
        ));
        assert!(windows_no_reparse(&junction).is_err());
        crate::sys::tree::make_writable_and_remove(&junction).unwrap();
        assert_eq!(
            super::super::read_private(&secret, 64).unwrap().unwrap(),
            b"token"
        );

        fs::hard_link(&secret, root.join("other-name")).unwrap();
        assert!(matches!(
            super::super::read_private(&secret, 64),
            Err(FsError::NotPrivate {
                reason: "has more than one link",
                ..
            })
        ));
    }

    #[test]
    fn windows_rejects_aliases_before_opening_a_credential() {
        let root = scratch("win-alias");
        let path = root.join("secret");
        super::super::write_atomic(&path, b"ordinary").unwrap();
        for leaf in ["secret:alternate", "secret.", "secret ", "COM¹.log"] {
            assert!(
                matches!(
                    super::super::read_private(&root.join(leaf), 32),
                    Err(FsError::NotPrivate { .. })
                ),
                "{leaf}"
            );
        }
        assert_eq!(
            super::super::read_private(&path, 32).unwrap().unwrap(),
            b"ordinary"
        );
    }

    #[test]
    fn windows_tree_removes_read_only_entries() {
        let parent = scratch("win-readonly-tree");
        let path = parent.join("remove");
        fs::create_dir(&path).unwrap();
        let file = path.join("readonly");
        fs::write(&file, b"x").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
        crate::sys::tree::make_writable_and_remove(&path).unwrap();
        assert!(!path.exists());
    }
}
