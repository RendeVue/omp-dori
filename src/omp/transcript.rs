//! OMP session-file reader (DESIGN 3.3, 7.1; PATCH-01 rules 8-10, HOST req. 9-10): whether a saved
//! session file may be resumed exactly and which model OMP will restore from it, and the search for
//! a delivery marker in a user entry. Session files belong to OMP; the hub only reads them, with
//! no symlink followed, no FIFO opened, a 64 KiB header (1 MiB for a reopen check), and 2 s for a
//! reply read from retained request/search offsets or the last 8 MiB. Missing tags resume beyond
//! searched prefixes; a spent head-search budget leaves complete tail results usable. Marker searches
//! read the whole file within 10 s. Nothing over 64 MiB is read. Every read here blocks; callers use
//! the async wrappers, which run on the blocking pool.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Header search window for a delivery check.
const HEADER_BYTES: u64 = 64 * 1024;
/// Header search window when a transcript is reopened.
const REOPEN_HEADER_BYTES: u64 = 1024 * 1024;
/// Largest session file read at all.
const FILE_LIMIT: u64 = 64 * 1024 * 1024;
/// Leave room for the last in-flight turn before the lead's transcript reaches `FILE_LIMIT`.
pub(crate) const LEAD_ROLLOVER_BYTES: u64 = 56 * 1024 * 1024;
/// The initial reply-search window and the longest entry a reply or marker search parses.
const SEARCH_TAIL: u64 = 8 * 1024 * 1024;
/// The total reply-read budget, including a search outside the tail.
const SEARCH_BUDGET: Duration = Duration::from_secs(2);
/// A marker search reads the whole file within this time, or proves nothing.
pub(crate) const MARKER_BUDGET: Duration = Duration::from_secs(10);

/// A session file could not be read safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptError {
    Io(String),
    /// Over the size limit, or a line over it.
    TooLarge,
    /// Not valid JSON lines.
    Malformed,
    Verification(VerificationCheck),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerificationCheck {
    Path,
    FileNameIdentity,
    CanonicalLocation,
    DirectorySafety,
    FileSafety,
    Header,
    WorkingDirectory,
    HeaderIdentity,
    SiblingSafety,
    Continuation,
    Departed,
    RemoteUnverified,
}

impl fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "session file: {e}"),
            Self::TooLarge => f.write_str("session file exceeds 64 MiB"),
            Self::Malformed => f.write_str("session file is not valid JSON lines"),
            Self::Verification(check) => write!(f, "exact resume check failed: {check:?}"),
        }
    }
}

impl std::error::Error for TranscriptError {}

impl From<std::io::Error> for TranscriptError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<rustix::io::Errno> for TranscriptError {
    fn from(e: rustix::io::Errno) -> Self {
        Self::Io(e.to_string())
    }
}

type Result<T, E = TranscriptError> = std::result::Result<T, E>;

/// What a verified saved session file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Transcript {
    /// The model OMP restores on resume (`provider/id`), when the file names one.
    pub(crate) model: Option<String>,
    /// The real working folder the header records; a resume runs there.
    pub(crate) cwd: PathBuf,
}

/// The working folder a saved session may resume in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Folder {
    /// Exactly this real folder (a lane's recorded worktree).
    Exactly(PathBuf),
    /// The folder the session recorded: this real default, or another real folder the user owns. OMP
    /// resumes a session in the folder its header records, so a changed default never blocks a resume.
    Recorded(PathBuf),
}

/// The session ID in an OMP session file name `<stamp>Z_<uuid>.jsonl`.
pub(crate) fn session_file_id(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    let (stamp, id) = stem.split_once("Z_")?;
    let valid_id = id.len() == 36
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    // 2026-01-02T03-04-05-678
    let bytes = stamp.as_bytes();
    let shape = bytes.len() == 23
        && bytes.iter().enumerate().all(|(at, b)| match at {
            4 | 7 | 13 | 16 | 19 => *b == b'-',
            10 => *b == b'T',
            _ => b.is_ascii_digit(),
        });
    if !valid_id || !shape {
        return None;
    }
    let iso = format!(
        "{}:{}:{}.{}Z",
        stamp.get(..13)?,
        stamp.get(14..16)?,
        stamp.get(17..19)?,
        stamp.get(20..23)?
    );
    iso.parse::<jiff::Timestamp>().ok().map(|_| id)
}

#[derive(Debug, PartialEq)]
struct BranchEntry {
    parent: Option<String>,
    model: Option<(String, String)>,
    assistant_model: Option<String>,
}

/// What one line of a session file is to [`read_branch`].
#[derive(Debug, PartialEq)]
enum BranchStep {
    /// The session left this file for another.
    Departed,
    /// Nothing of the branch: no ID, the header, or no usable parent.
    Skip,
    Entry {
        id: String,
        entry: BranchEntry,
        leaf: Leaf,
    },
}

/// The active leaf after an entry.
#[derive(Debug, PartialEq)]
enum Leaf {
    /// `activeLeafId` is null.
    None,
    /// `activeLeafId` names an entry.
    Named(String),
    /// No usable `activeLeafId`: the entry itself.
    Own,
}

/// [`BranchStep`] of an entry parsed whole: the reading every other one must agree with.
fn branch_step(entry: &Value) -> BranchStep {
    if entry.get("type").and_then(Value::as_str) == Some("custom_message")
        && entry.get("customType").and_then(Value::as_str) == Some("session-transfer")
        && entry
            .get("details")
            .is_some_and(|d| d.get("kind").and_then(Value::as_str) == Some("departed"))
    {
        return BranchStep::Departed;
    }
    let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return BranchStep::Skip;
    };
    if entry.get("type").and_then(Value::as_str) == Some("session") {
        return BranchStep::Skip;
    }
    let Some(parsed) = branch_entry(entry) else {
        return BranchStep::Skip;
    };
    let leaf = match entry.get("activeLeafId") {
        Some(Value::Null) => Leaf::None,
        Some(Value::String(active)) => Leaf::Named(active.clone()),
        _ => Leaf::Own,
    };
    BranchStep::Entry {
        id,
        entry: parsed,
        leaf,
    }
}

/// The fields [`branch_step`] reads, taken from a line without building the entry: every message
/// and tool result of a session passes here each time it is resumed, and none of their text is
/// used. A field absent and a field null differ only where [`Given`] keeps the difference.
#[derive(serde::Deserialize)]
struct BranchLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "customType", default)]
    custom: Option<String>,
    #[serde(default, deserialize_with = "object")]
    details: Option<BranchDetails>,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "parentId", default)]
    parent: Given,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default, deserialize_with = "object")]
    message: Option<BranchMessage>,
    #[serde(rename = "activeLeafId", default)]
    leaf: Given,
}

#[derive(serde::Deserialize)]
struct BranchDetails {
    #[serde(default)]
    kind: Option<String>,
}

#[derive(serde::Deserialize)]
struct BranchMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// A field that may be a string: absent, null or there.
#[derive(Default)]
enum Given {
    #[default]
    Absent,
    Null,
    Text(String),
}

impl<'de> serde::Deserialize<'de> for Given {
    fn deserialize<D>(from: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        <Option<String> as serde::Deserialize>::deserialize(from)
            .map(|text| text.map_or(Self::Null, Self::Text))
    }
}

/// A JSON object as `T`, or null as `None`; anything else is an error. A derived struct would also
/// take an array, field by field, which no reader of a whole entry does.
fn object<'de, D, T>(from: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = Option<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object or null")
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<T>, E> {
            Ok(None)
        }

        fn visit_map<A>(self, map: A) -> std::result::Result<Option<T>, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
    }
    from.deserialize_any(Object(std::marker::PhantomData))
}

impl BranchLine {
    /// The fields of the entry on `line`. `None` whenever the line is not plainly an object with
    /// those fields in the shapes OMP writes (not JSON, a field twice, a field of another type):
    /// the caller then reads the entry whole.
    fn of(line: &[u8]) -> Option<Self> {
        let mut from = serde_json::Deserializer::from_slice(line);
        let fields = object(&mut from).ok()??;
        from.end().ok()?;
        Some(fields)
    }

    /// [`branch_step`] of an entry with these fields.
    fn step(self) -> BranchStep {
        let kind = self.kind.as_deref();
        if kind == Some("custom_message")
            && self.custom.as_deref() == Some("session-transfer")
            && self.details.and_then(|d| d.kind).as_deref() == Some("departed")
        {
            return BranchStep::Departed;
        }
        let parent = match self.parent {
            Given::Absent => return BranchStep::Skip,
            Given::Null => None,
            Given::Text(parent) => Some(parent),
        };
        let Some(id) = self.id else {
            return BranchStep::Skip;
        };
        if kind == Some("session") {
            return BranchStep::Skip;
        }
        let said_by = self
            .message
            .filter(|m| kind == Some("message") && m.role.as_deref() == Some("assistant"))
            .and_then(|m| m.provider.zip(m.model))
            .filter(|(_, model)| model != "<synthetic>");
        let entry = match (kind, self.model.filter(|m| !m.is_empty()), said_by) {
            (Some("model_change"), Some(model), _) => BranchEntry {
                parent,
                model: Some((self.role.unwrap_or_else(|| "default".to_owned()), model)),
                assistant_model: None,
            },
            (_, _, Some((provider, model))) => BranchEntry {
                parent,
                model: None,
                assistant_model: Some(format!("{provider}/{model}")),
            },
            _ => BranchEntry {
                parent,
                model: None,
                assistant_model: None,
            },
        };
        let leaf = match self.leaf {
            Given::Null => Leaf::None,
            Given::Text(active) => Leaf::Named(active),
            Given::Absent => Leaf::Own,
        };
        BranchStep::Entry { id, entry, leaf }
    }
}

fn branch_entry(entry: &Value) -> Option<BranchEntry> {
    let parent = match entry.get("parentId") {
        Some(Value::Null) => None,
        Some(Value::String(parent)) => Some(parent.clone()),
        _ => return None,
    };
    if entry.get("type").and_then(Value::as_str) == Some("model_change")
        && let Some(model) = entry
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
    {
        let role = entry
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("default");
        return Some(BranchEntry {
            parent,
            model: Some((role.to_owned(), model.to_owned())),
            assistant_model: None,
        });
    }
    if entry.get("type").and_then(Value::as_str) == Some("message")
        && let Some(message) = entry.get("message").filter(|m| m.is_object())
        && message.get("role").and_then(Value::as_str) == Some("assistant")
        && let (Some(provider), Some(model)) = (
            message.get("provider").and_then(Value::as_str),
            message.get("model").and_then(Value::as_str),
        )
        && model != "<synthetic>"
    {
        return Some(BranchEntry {
            parent,
            model: None,
            assistant_model: Some(format!("{provider}/{model}")),
        });
    }
    Some(BranchEntry {
        parent,
        model: None,
        assistant_model: None,
    })
}

/// `provider/id`, neither part empty, no whitespace or control characters.
pub(crate) fn model_selector(selector: &str) -> bool {
    let Some((provider, id)) = selector.split_once('/') else {
        return false;
    };
    let bad = |c: char| c.is_whitespace() || c.is_control();
    !provider.is_empty() && !id.is_empty() && !provider.chars().any(bad) && !id.chars().any(bad)
}

/// The active branch's last model role, never "fallback".
fn saved_model(entries: &HashMap<String, BranchEntry>, leaf: Option<&str>) -> Option<String> {
    let mut role: Option<&str> = None;
    let mut preferred: Option<&str> = None;
    let mut default_model: Option<&str> = None;
    let mut legacy: Option<&str> = None;
    let mut seen = HashSet::new();
    let mut id = leaf;
    while let Some(at) = id {
        let entry = entries.get(at)?;
        if !seen.insert(at) {
            return None;
        }
        if let Some((entry_role, selector)) = &entry.model {
            let current = *role.get_or_insert(entry_role.as_str());
            if current != "fallback" && entry_role == current {
                preferred = preferred.or(Some(selector.as_str()));
            }
            if entry_role == "default" {
                default_model = default_model.or(Some(selector.as_str()));
            }
        }
        legacy = legacy.or(entry.assistant_model.as_deref());
        id = entry.parent.as_deref();
    }
    preferred
        .or(default_model)
        .or(legacy)
        .filter(|selector| model_selector(selector))
        .map(str::to_owned)
}

/// Opens read-only without following a final symlink and without blocking on a FIFO.
fn read_only(path: &Path) -> Result<File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

/// The first `session` entry, skipping only leading `title` entries in the first `limit` bytes.
fn header(file: &mut File, limit: u64) -> Result<Option<Value>> {
    let mut head = Vec::new();
    file.by_ref().take(limit).read_to_end(&mut head)?;
    let mut rest = head.as_slice();
    while !rest.is_empty() {
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            return Ok(None);
        };
        let (line, tail) = rest.split_at(end);
        let entry: Value = serde_json::from_slice(line).map_err(|_| TranscriptError::Malformed)?;
        if !entry.is_object() {
            return Ok(None);
        }
        match entry.get("type").and_then(Value::as_str) {
            Some("session") => return Ok(Some(entry)),
            Some("title") => rest = tail.get(1..).unwrap_or_default(),
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn real(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(path)?)
}

/// A canonical alias or OMP moveTo's header trace identifies the same transcript, not a copy.
/// The old file may be gone; its existing parent still resolves directory aliases.
pub(crate) fn moved_from(path: &Path, session: &str, previous: &Path) -> Result<bool> {
    let canonical = crate::sys::fs::canonical_file(previous).ok();
    let previous = canonical.as_deref().unwrap_or(previous);
    if path == previous {
        return Ok(true);
    }
    let mut file = read_only(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != rustix::process::getuid().as_raw()
        || info.nlink() != 1
        || info.mode() & 0o002 != 0
    {
        return Err(TranscriptError::Verification(VerificationCheck::FileSafety));
    }
    if info.len() > FILE_LIMIT {
        return Err(TranscriptError::TooLarge);
    }
    let Some(head) = header(&mut file, REOPEN_HEADER_BYTES)? else {
        return Ok(false);
    };
    if head.get("id").and_then(Value::as_str) != Some(session) {
        return Ok(false);
    }
    Ok(head
        .get("previousSessionFiles")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(Path::new)
                .any(|old| {
                    old == previous
                        || (old.is_absolute()
                            && crate::sys::fs::canonical_file(old).is_ok_and(|old| old == previous))
                })
        }))
}

/// Checks a relocation on the file's machine and returns its canonical destination, if proven.
pub(crate) async fn verify_move(
    path: PathBuf,
    session: String,
    previous: PathBuf,
) -> Result<Option<PathBuf>> {
    if let Some((worker, file)) = crate::worker::split_remote(&path) {
        let previous = crate::worker::split_remote(&previous)
            .map_or(previous.as_path(), |(_, file)| Path::new(file));
        let link = crate::worker::link::connect(worker)
            .await
            .map_err(TranscriptError::Io)?;
        let answer = link
            .verify(serde_json::json!({"path":file, "session":session, "previous":previous}))
            .await
            .map_err(TranscriptError::Io)?;
        return Ok(answer
            .get("file")
            .and_then(Value::as_str)
            .map(PathBuf::from));
    }
    tokio::task::spawn_blocking(move || {
        let path = real(&path)?;
        Ok(moved_from(&path, &session, &previous)?.then_some(path))
    })
    .await
    .map_err(|e| TranscriptError::Io(format!("move verification task: {e}")))?
}

/// `file` lies below `root` (not equal to it) without `..` or root components.
fn strictly_inside(root: &Path, file: &Path) -> bool {
    file.strip_prefix(root).is_ok_and(|rel| {
        rel.components().next().is_some()
            && rel.components().all(|c| matches!(c, Component::Normal(_)))
    })
}

/// Verifies a saved session file for an exact resume (HOST req. 9-10). `Ok(None)` is "not verified".
/// Entries next to the file that are not session files (OMP's per-session artifact folder, its lock
/// files) are not looked at.
pub(crate) fn exact(
    path: &Path,
    root: &Path,
    session: &str,
    folder: &Folder,
) -> Result<Option<Transcript>> {
    match exact_checked(path, root, session, folder) {
        Ok(transcript) => Ok(Some(transcript)),
        Err(TranscriptError::Verification(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn exact_checked(path: &Path, root: &Path, session: &str, folder: &Folder) -> Result<Transcript> {
    let (handle, recorded, _) = exact_header(path, root, session, folder, Some(FILE_LIMIT))?;
    read_branch(handle, recorded)
}

/// Verify the file and its header independently of the size of its conversation history.
fn exact_header(
    path: &Path,
    root: &Path,
    session: &str,
    folder: &Folder,
    limit: Option<u64>,
) -> Result<(File, PathBuf, u64)> {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    if !path.is_absolute() || path.to_string_lossy().chars().any(char::is_control) {
        return Err(TranscriptError::Verification(VerificationCheck::Path));
    }
    if session_file_id(name) != Some(session) {
        return Err(TranscriptError::Verification(
            VerificationCheck::FileNameIdentity,
        ));
    }
    let file = real(path)?;
    let root = real(root)?;
    if file != path || !strictly_inside(&root, &file) {
        return Err(TranscriptError::Verification(
            VerificationCheck::CanonicalLocation,
        ));
    }
    let uid = rustix::process::getuid().as_raw();
    let parent = root.parent().map(fs::metadata).transpose()?;
    // OMP sometimes writes group-writable files beneath its mode-0700 agent directory.
    let write_mask =
        if parent.is_some_and(|p| p.is_dir() && p.uid() == uid && p.mode().trailing_zeros() >= 6) {
            0o002
        } else {
            0o022
        };
    let mut dir = file.parent().map(Path::to_path_buf);
    while let Some(at) = dir {
        let info = fs::metadata(&at)?;
        if !info.is_dir() || info.uid() != uid || info.mode() & write_mask != 0 {
            return Err(TranscriptError::Verification(
                VerificationCheck::DirectorySafety,
            ));
        }
        if at == root {
            break;
        }
        dir = at.parent().map(Path::to_path_buf);
    }
    let mut handle = read_only(&file)?;
    let info = handle.metadata()?;
    if !info.is_file() || info.uid() != uid || info.nlink() != 1 || info.mode() & write_mask != 0 {
        return Err(TranscriptError::Verification(VerificationCheck::FileSafety));
    }
    if limit.is_some_and(|limit| info.len() > limit) {
        return Err(TranscriptError::TooLarge);
    }
    let Some(head) = header(&mut handle, REOPEN_HEADER_BYTES)? else {
        return Err(TranscriptError::Verification(VerificationCheck::Header));
    };
    let header_cwd = head.get("cwd").and_then(Value::as_str).map(Path::new);
    let Some(recorded) = header_cwd.filter(|c| c.is_absolute()) else {
        return Err(TranscriptError::Verification(
            VerificationCheck::WorkingDirectory,
        ));
    };
    let recorded = real(recorded)?;
    let allowed = match folder {
        Folder::Exactly(cwd) => recorded == *cwd,
        Folder::Recorded(default) => {
            recorded == *default
                || fs::metadata(&recorded).is_ok_and(|m| m.is_dir() && m.uid() == uid)
        }
    };
    if head.get("id").and_then(Value::as_str) != Some(session) {
        return Err(TranscriptError::Verification(
            VerificationCheck::HeaderIdentity,
        ));
    }
    if !allowed {
        return Err(TranscriptError::Verification(
            VerificationCheck::WorkingDirectory,
        ));
    }
    check_siblings(&file, session, write_mask)?;
    handle.seek(SeekFrom::Start(0))?;
    Ok((handle, recorded, info.len()))
}
/// Generated sibling headers can redirect OMP's target; every such sibling must be readable.
fn check_siblings(file: &Path, session: &str, write_mask: u32) -> Result<()> {
    let dir = file.parent().ok_or(TranscriptError::Verification(
        VerificationCheck::CanonicalLocation,
    ))?;
    let uid = rustix::process::getuid().as_raw();
    for sibling in fs::read_dir(dir)? {
        let sibling = sibling?;
        let name = sibling.file_name();
        let Some(name) = name.to_str() else { continue };
        if Some(std::ffi::OsStr::new(name)) == file.file_name() || session_file_id(name).is_none() {
            continue;
        }
        let mut other = read_only(&sibling.path())?;
        let entry = other.metadata()?;
        if !entry.is_file() || entry.uid() != uid || entry.mode() & write_mask != 0 {
            return Err(TranscriptError::Verification(
                VerificationCheck::SiblingSafety,
            ));
        }
        match header(&mut other, HEADER_BYTES)? {
            Some(candidate)
                if candidate.get("continuationOf").and_then(Value::as_str) != Some(session) => {}
            _ => {
                return Err(TranscriptError::Verification(
                    VerificationCheck::Continuation,
                ));
            }
        }
    }
    Ok(())
}

/// Reads every entry for the saved model; `None` when the transcript departed or holds a non-object
/// line.
fn read_branch(handle: File, cwd: PathBuf) -> Result<Transcript> {
    let mut reader = BufReader::new(handle);
    let mut entries: HashMap<String, BranchEntry> = HashMap::new();
    let mut leaf: Option<String> = None;
    let mut last_self_selected: Option<String> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(FILE_LIMIT + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if u64::try_from(line.len()).unwrap_or(u64::MAX) > FILE_LIMIT {
            return Err(TranscriptError::TooLarge);
        }
        trim_newline(&mut line);
        let step = if let Some(fields) = BranchLine::of(&line) {
            fields.step()
        } else {
            let entry: Value =
                serde_json::from_slice(&line).map_err(|_| TranscriptError::Malformed)?;
            if !entry.is_object() {
                return Err(TranscriptError::Malformed);
            }
            branch_step(&entry)
        };
        let (id, parsed, active) = match step {
            BranchStep::Departed => {
                return Err(TranscriptError::Verification(VerificationCheck::Departed));
            }
            BranchStep::Skip => continue,
            BranchStep::Entry { id, entry, leaf } => (id, entry, leaf),
        };
        entries.insert(id.clone(), parsed);
        leaf = match active {
            Leaf::None => None,
            Leaf::Named(active) => Some(active),
            Leaf::Own => Some(id.clone()),
        };
        if leaf.as_deref() == Some(id.as_str()) {
            last_self_selected = Some(id);
        }
    }
    let start = match &leaf {
        None => None,
        Some(at) if entries.contains_key(at) => Some(at.as_str()),
        Some(_) => last_self_selected.as_deref(),
    };
    Ok(Transcript {
        model: saved_model(&entries, start),
        cwd,
    })
}

fn trim_newline(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
}

/// What a delivery search proved (PATCH-01 rule 10). Only `Yes` and `Absent` are evidence: anything
/// the search could not read completely is `Unknown`, never absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    /// A user message entry carries the marker.
    Yes,
    /// Every entry of the whole file was read and parsed, and none carries the marker.
    Absent,
    /// The file does not exist (yet).
    Missing,
    /// Part of the file could not be checked (a partial or unparsable entry, an entry longer than
    /// 8 MiB, the time budget): whether it holds the marker is not known.
    Unknown(String),
}

/// Looks for `marker` in the text of a user `message` entry anywhere in `path`: the newest 8 MiB
/// first, where a delivery usually is, then the rest. A marker quoted by the assistant or a tool
/// does not count. Absence needs every line of the file read and parsed within [`MARKER_BUDGET`].
/// On an oversized file only the bounded tail is checked, which can prove presence, not absence.
pub(crate) fn find_marker(path: &Path, marker: &str) -> Result<Found> {
    marker_search(path, marker, true)
}

/// Whether a user entry of `path` carries `marker`: [`find_marker`]'s `Yes`, searched over the same
/// parts of the file in the same order and budget, but without proving anything else, so lines
/// that do not contain the marker are not parsed (and a search that `find_marker` would end on its
/// time budget can finish). For a caller to which every other outcome means the same.
fn has_marker(path: &Path, marker: &str) -> Result<bool> {
    Ok(marker_search(path, marker, false)? == Found::Yes)
}

/// [`find_marker`]; with `proof` false, only `Yes` means anything.
fn marker_search(path: &Path, marker: &str, proof: bool) -> Result<Found> {
    let started = Instant::now();
    let mut file = match read_only(path) {
        Ok(f) => f,
        Err(TranscriptError::Io(_)) if !path.exists() => return Ok(Found::Missing),
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(TranscriptError::Io("not a regular file".into()));
    }
    let start = info.len().saturating_sub(SEARCH_TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = BufReader::new(file.take(info.len() - start));
    // A tail that starts mid-file begins inside a line; the head part reads that line whole.
    let boundary = if start > 0 {
        start + u64::try_from(tail.skip_until(b'\n')?).unwrap_or(u64::MAX)
    } else {
        0
    };
    let mut scan = MarkerScan {
        text: marker,
        started,
        doubt: None,
        proof,
    };
    if let Some(found) = scan.lines(&mut tail)? {
        return Ok(found);
    }
    if info.len() > FILE_LIMIT {
        return Ok(Found::Unknown(TranscriptError::TooLarge.to_string()));
    }
    if boundary > 0 {
        let mut file = tail.into_inner().into_inner();
        file.seek(SeekFrom::Start(0))?;
        if let Some(found) = scan.lines(&mut BufReader::new(file.take(boundary)))? {
            return Ok(found);
        }
    }
    Ok(scan.doubt.map_or(Found::Absent, Found::Unknown))
}

/// One marker search: the first doubt is kept while the search goes on, since a later entry may
/// still prove the marker there.
struct MarkerScan<'a> {
    text: &'a str,
    started: Instant,
    doubt: Option<String>,
    /// Absence is to be proved: every line without the marker is checked to be JSON.
    proof: bool,
}

impl MarkerScan<'_> {
    /// Reads `reader` to its end: `Some` for a found marker or a spent budget.
    fn lines(&mut self, reader: &mut impl std::io::BufRead) -> Result<Option<Found>> {
        let limit = usize::try_from(SEARCH_TAIL).unwrap_or(usize::MAX);
        let mut line = Vec::new();
        loop {
            if self.started.elapsed() > MARKER_BUDGET {
                return Ok(Some(Found::Unknown(format!(
                    "the search ran out of its {} s budget",
                    MARKER_BUDGET.as_secs()
                ))));
            }
            line.clear();
            if reader
                .by_ref()
                .take(SEARCH_TAIL + 1)
                .read_until(b'\n', &mut line)?
                == 0
            {
                return Ok(None);
            }
            let complete = line.last() == Some(&b'\n');
            if !complete && line.len() > limit {
                reader.skip_until(b'\n')?;
                self.doubt("an entry is longer than 8 MiB and was not checked");
                continue;
            }
            trim_newline(&mut line);
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if contains(&line, self.text) {
                match serde_json::from_slice::<Value>(&line) {
                    Ok(entry) if user_text_has(&entry, self.text) => return Ok(Some(Found::Yes)),
                    Ok(_) => {}
                    Err(_) if complete => {
                        self.doubt("an entry carrying the marker is not valid JSON");
                    }
                    Err(_) => self.doubt("the file ends inside an entry carrying the marker"),
                }
            } else if self.proof && serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_err()
            {
                self.doubt(if complete {
                    "an entry is not valid JSON"
                } else {
                    "the file ends inside an unfinished entry"
                });
            }
        }
    }

    fn doubt(&mut self, why: &str) {
        self.doubt.get_or_insert_with(|| why.to_string());
    }
}

/// Whether `needle` occurs in `haystack`: the standard library's substring search on a UTF-8 line
/// (every line OMP writes), a byte-by-byte comparison on any other.
fn contains(haystack: &[u8], needle: &str) -> bool {
    !needle.is_empty()
        && std::str::from_utf8(haystack).map_or_else(
            |_| {
                haystack
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
            },
            |text| text.contains(needle),
        )
}

/// A user message, or the custom message the terminal runtime's bridge delivers (EXT req. 25), whose
/// text carries `marker`.
fn user_text_has(entry: &Value, marker: &str) -> bool {
    let content = match entry.get("type").and_then(Value::as_str) {
        Some("custom_message") => entry.get("content"),
        Some("message") => {
            let Some(message) = entry.get("message") else {
                return false;
            };
            match message.get("role").and_then(Value::as_str) {
                Some("user" | "custom") => message.get("content"),
                _ => return false,
            }
        }
        _ => return false,
    };
    match content {
        Some(Value::String(text)) => text.contains(marker),
        Some(Value::Array(parts)) => parts.iter().any(|p| {
            p.get("type").and_then(Value::as_str) == Some("text")
                && p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains(marker))
        }),
        _ => false,
    }
}

/// Where the answer to one request stands in a session file (DISC-OUT req. 21-23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reply {
    /// No user entry carries the tag in the searched part of the file.
    NotFound,
    /// The turn has not given its final message yet.
    Pending,
    /// `text` is the final assistant text of the turn the request is the latest request of; `more`
    /// the final text of each later turn OMP started by itself (a background job's result) before
    /// another input, in order. `open` while no input followed, so more such turns may come.
    Answer {
        text: String,
        more: Vec<String>,
        open: bool,
    },
    /// A later request entered the same turn (steered in, or in the same batch) before its final
    /// message: that message answers the later request and covers this one.
    Joined,
    /// The request was handed for an answer with the lead's tool (a line of its text is its
    /// [`tool_request`]): no turn text answers it.
    Tool,
}

/// What follows the request tag on the first line of a relay's hand-off envelope.
pub(crate) const REQUEST_FROM_OWNER: &str = " request from the owner";

/// The line a request handed for an answer with the chat tool carries (`[cataly] answers = "tool"`,
/// DISC-OUT req. 21a), naming it as `<relay>:<room>/<message>` (`id`: `<room>/<message>`). Session
/// files keep it across an update and a rollback, and every version matches it whole, so its
/// wording stays as 0.2.10 wrote it.
pub(crate) fn tool_request(relay: &str, id: &str) -> String {
    format!(
        "[answer] Your final message is not posted: answer with cataly_lead op answer, message \
         \"{relay}:{id}\"."
    )
}

/// Follows [`tool_request`] for a session whose extension offers the tool as `cataly`.
pub(crate) const TOOL_REQUEST_NAME: &str =
    "[answer] If this session offers the cataly tool instead of cataly_lead, use it the same way.";

/// One message entry: role, visible text, whether it calls a tool, and the stop reason.
struct Said {
    offset: u64,
    user: bool,
    text: String,
    tool_call: bool,
    stop: Option<String>,
}

/// The custom message type the terminal runtime's bridge delivers with (EXT req. 25).
const DELIVERY_TYPE: &str = "cataly-delivery";

/// A message entry, or a delivery of the terminal runtime's bridge, which is an input like a user
/// message.
fn said(entry: &Value, offset: u64) -> Option<Said> {
    let (user, content, stop) = match entry.get("type").and_then(Value::as_str)? {
        "custom_message"
            if entry.get("customType").and_then(Value::as_str) == Some(DELIVERY_TYPE) =>
        {
            (true, entry.get("content"), None)
        }
        "message" => {
            let message = entry.get("message")?;
            let user = match message.get("role").and_then(Value::as_str)? {
                "user" => true,
                "assistant" => false,
                _ => return None,
            };
            (user, message.get("content"), message.get("stopReason"))
        }
        _ => return None,
    };
    let mut text = String::new();
    let mut tool_call = false;
    match content {
        Some(Value::String(t)) => text.push_str(t),
        Some(Value::Array(parts)) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    // Commentary is the provider's running narration, not the answer.
                    Some("text")
                        if part.get("phase").and_then(Value::as_str) != Some("commentary") =>
                    {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                    }
                    Some("toolCall" | "tool_use" | "toolUse") => tool_call = true,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Some(Said {
        offset,
        user,
        text,
        tool_call,
        stop: stop.and_then(Value::as_str).map(str::to_string),
    })
}

/// The three fields that decide whether an entry is read at all, taken from its line without
/// building the entry: a tool result or a compaction can be megabytes that no reader here uses.
#[derive(serde::Deserialize)]
struct Outline {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "customType", default)]
    custom: Option<String>,
    #[serde(default)]
    message: Option<OutlineMessage>,
}

#[derive(serde::Deserialize)]
struct OutlineMessage {
    #[serde(default)]
    role: Option<String>,
}

impl Outline {
    /// The fields of the entry on `line`. `None` whenever the line is not plainly an object with
    /// those fields as strings (not JSON, a field twice, a field of another type): the caller then
    /// reads the entry whole, as if this look had not happened.
    fn of(line: &[u8]) -> Option<Self> {
        serde_json::from_slice(line).ok()
    }

    fn role(&self) -> Option<&str> {
        self.message.as_ref().and_then(|m| m.role.as_deref())
    }

    /// Whether [`said`] returns nothing for an entry with these fields, whatever else it holds.
    fn says_nothing(&self) -> bool {
        match self.kind.as_deref() {
            Some("custom_message") => self.custom.as_deref() != Some(DELIVERY_TYPE),
            Some("message") => !matches!(self.role(), Some("user" | "assistant")),
            _ => true,
        }
    }

    /// Whether [`Spend::entry`] counts nothing for an entry with these fields.
    fn spends_nothing(&self) -> bool {
        match self.kind.as_deref() {
            Some("message") => self.role() != Some("assistant"),
            Some("model_usage") => false,
            _ => true,
        }
    }
}

/// [`said`] of the entry on `line`, which is parsed whole only when it may say something.
fn said_line(line: &[u8], offset: u64) -> Option<Said> {
    if Outline::of(line).is_some_and(|kind| kind.says_nothing()) {
        return None;
    }
    said(&serde_json::from_slice::<Value>(line).ok()?, offset)
}

/// Request positions and searched prefixes for one relay's current session file, and where the
/// entries that say something lie in the stretch read last. Only tags still being read are kept; a
/// replaced or shortened file discards all of it. No text is cached.
#[derive(Debug, Default)]
pub(crate) struct ReplyOffsets {
    identity: Option<(u64, u64)>,
    length: u64,
    tags: HashMap<String, ReplyPosition>,
    spoken: Option<Spoken>,
}

/// Most entries a [`Spoken`] keeps the place of; a stretch with more is read whole each time.
const SPOKEN_MAX: usize = 1 << 16;

/// Where lines lie in the file: offset and length (newline included) of each, in file order.
type Places = Vec<(u64, u64)>;

/// A stretch of the file a reply read went through, and the lines in it that [`said_line`] made an
/// entry of. A request waiting for its answer is read again from its own position each time, and
/// what follows it is mostly tool results that say nothing: with the places kept, the next read
/// takes those lines alone and then only what the file gained. Session files are appended to, never
/// rewritten, which the kept request positions rely on already; a line that is no longer where it
/// was drops the stretch, and the file is read as if nothing had been kept.
#[derive(Debug, Default)]
struct Spoken {
    /// The first byte read, a line's first.
    from: u64,
    /// The end of the last complete line read.
    through: u64,
    /// The lines that said something.
    lines: Places,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyPosition {
    Request(u64),
    /// No complete entry through this offset carries the tag; `complete` means the rest of the
    /// current file was checked too, apart from an unfinished last line.
    Searched {
        through: u64,
        complete: bool,
    },
}

impl ReplyPosition {
    fn start(self, tail: u64) -> u64 {
        match self {
            Self::Request(at) => at,
            Self::Searched { through, complete } => {
                if complete {
                    through
                } else {
                    through.max(tail)
                }
            }
        }
    }

    fn through(self) -> u64 {
        match self {
            Self::Request(_) => 0,
            Self::Searched { through, .. } => through,
        }
    }
}

impl ReplyOffsets {
    fn remember(&mut self, tag: &str, position: ReplyPosition) {
        if let Some(old) = self.tags.get_mut(tag) {
            *old = position;
        } else {
            self.tags.insert(tag.to_string(), position);
        }
    }
}

struct MessageScan {
    entries: Vec<Said>,
    /// The line of each entry, in the same order.
    lines: Places,
    /// The first byte of an unfinished last entry, or the end of the scanned range.
    through: u64,
    complete: bool,
}

/// Reads from retained request/search positions or the newest 8 MiB, then searches unread prefixes
/// for missing tags. Both parts share the 2 s budget and the file's bounded length. `None` means the
/// file is missing or the initial read ran out of time; a head timeout holds only unresolved tags.
fn message_entries(
    path: &Path,
    tags: &[String],
    offsets: &mut ReplyOffsets,
) -> Result<Option<Vec<Said>>> {
    let started = Instant::now();
    let file = match read_only(path) {
        Ok(f) => f,
        Err(TranscriptError::Io(_)) if !path.exists() => {
            *offsets = ReplyOffsets::default();
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(TranscriptError::Io("not a regular file".into()));
    }
    if info.len() > FILE_LIMIT {
        return Err(TranscriptError::TooLarge);
    }
    let identity = (info.dev(), info.ino());
    if offsets.identity != Some(identity) || info.len() < offsets.length {
        offsets.tags.clear();
        offsets.spoken = None;
        offsets.identity = Some(identity);
    }
    offsets.length = info.len();
    offsets.tags.retain(|tag, _| tags.contains(tag));
    let tail = info.len().saturating_sub(SEARCH_TAIL);
    let mut start = tags
        .iter()
        .map(|tag| offsets.tags.get(tag).map_or(tail, |p| p.start(tail)))
        .min()
        .unwrap_or(tail);
    let mut reader = BufReader::new(file);
    if start > 0 {
        // Include a line beginning exactly at the offset, even at the tail boundary. If a cached
        // offset moved inside a line, the head search below still covers that entire line.
        reader.seek(SeekFrom::Start(start - 1))?;
        start = start - 1
            + reader
                .by_ref()
                .take(info.len() - start + 1)
                .skip_until(b'\n')? as u64;
    }
    let tail = spoken_lines(
        &mut reader,
        (start, info.len()),
        started,
        &mut offsets.spoken,
    )?;
    if !tail.complete {
        return Ok(None);
    }
    finish_messages(&mut reader, start, tail, tags, offsets, started).map(Some)
}

/// The entries from `start` to `end`, the file's length. With a kept stretch that reaches `start`,
/// its lines are taken from their places and only what follows the stretch is gone through;
/// otherwise everything from `start` is. A complete read keeps its stretch for the next one.
fn spoken_lines(
    reader: &mut BufReader<File>,
    (start, end): (u64, u64),
    started: Instant,
    spoken: &mut Option<Spoken>,
) -> Result<MessageScan> {
    let kept = spoken
        .take()
        .filter(|s| s.from <= start && start <= s.through && s.through <= end);
    let mut out = MessageScan {
        entries: Vec::new(),
        lines: Vec::new(),
        through: start,
        complete: false,
    };
    let mut from = start;
    if let Some(kept) = kept
        && let Some((entries, lines)) = kept_entries(reader, &kept, start, started)?
    {
        out.entries = entries;
        out.lines = lines;
        from = kept.through;
    }
    reader.seek(SeekFrom::Start(from))?;
    let rest = message_lines(&mut reader.by_ref().take(end - from), from, started, None)?;
    out.entries.extend(rest.entries);
    out.lines.extend(rest.lines);
    out.through = rest.through;
    out.complete = rest.complete;
    let lines = std::mem::take(&mut out.lines);
    if out.complete && lines.len() <= SPOKEN_MAX {
        *spoken = Some(Spoken {
            from: start,
            through: out.through,
            lines,
        });
    }
    Ok(out)
}

/// The entries of the lines `kept` names from `start` on, each read at its place. `None` when one
/// of them is no longer a whole line that says something there, or the time is spent: the caller
/// then goes through the file as if nothing had been kept.
fn kept_entries(
    reader: &mut BufReader<File>,
    kept: &Spoken,
    start: u64,
    started: Instant,
) -> Result<Option<(Vec<Said>, Places)>> {
    let mut entries = Vec::new();
    let mut lines = Vec::new();
    let mut bytes = Vec::new();
    for &(at, len) in kept.lines.iter().filter(|(at, _)| *at >= start) {
        if started.elapsed() > SEARCH_BUDGET {
            return Ok(None);
        }
        // With the byte before it, which ends the line before.
        let lead = u64::from(at > 0);
        let Ok(want) = usize::try_from(len + lead) else {
            return Ok(None);
        };
        bytes.clear();
        reader.seek(SeekFrom::Start(at - lead))?;
        reader.by_ref().take(len + lead).read_to_end(&mut bytes)?;
        let line = match bytes.split_first() {
            _ if bytes.len() != want => return Ok(None),
            Some((b'\n', line)) if lead == 1 => line,
            Some(_) if lead == 0 => bytes.as_slice(),
            _ => return Ok(None),
        };
        let Some((b'\n', body)) = line.split_last() else {
            return Ok(None);
        };
        if body.contains(&b'\n') {
            return Ok(None);
        }
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Some(said) = said_line(body, at) else {
            return Ok(None);
        };
        entries.push(said);
        lines.push((at, len));
    }
    Ok(Some((entries, lines)))
}

/// A head search may be incomplete without invalidating any complete tail results. Keep only a
/// matching request and its following entries, and retain search progress for every missing tag.
fn finish_messages(
    reader: &mut (impl std::io::BufRead + std::io::Seek),
    start: u64,
    mut tail: MessageScan,
    tags: &[String],
    offsets: &mut ReplyOffsets,
    started: Instant,
) -> Result<Vec<Said>> {
    let missing: Vec<&str> = tags
        .iter()
        .filter(|tag| {
            !tail
                .entries
                .iter()
                .any(|entry| entry.user && entry.text.contains(tag.as_str()))
        })
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return Ok(tail.entries);
    }
    let from = missing
        .iter()
        .map(|tag| offsets.tags.get(*tag).map_or(0, |p| p.through()))
        .min()
        .unwrap_or(start)
        .min(start);
    let mut head = if from < start {
        reader.seek(SeekFrom::Start(from))?;
        message_lines(
            &mut reader.take(start - from),
            from,
            started,
            Some(&missing),
        )?
    } else {
        MessageScan {
            entries: Vec::new(),
            lines: Vec::new(),
            through: start,
            complete: true,
        }
    };
    for tag in missing {
        let position = if let Some(request) = head
            .entries
            .iter()
            .rfind(|entry| entry.user && entry.text.contains(tag))
        {
            ReplyPosition::Request(request.offset)
        } else {
            let previous = offsets.tags.get(tag).map_or(0, |p| p.through());
            let complete = head.complete || previous >= start;
            ReplyPosition::Searched {
                through: if complete {
                    tail.through
                } else {
                    previous.max(head.through)
                },
                complete,
            }
        };
        offsets.remember(tag, position);
    }
    if head.complete {
        head.entries.append(&mut tail.entries);
        Ok(head.entries)
    } else {
        Ok(tail.entries)
    }
}

fn message_lines(
    reader: &mut impl std::io::BufRead,
    mut offset: u64,
    started: Instant,
    after: Option<&[&str]>,
) -> Result<MessageScan> {
    let mut line = Vec::new();
    let mut out = MessageScan {
        entries: Vec::new(),
        lines: Vec::new(),
        through: offset,
        complete: false,
    };
    let mut keeping = after.is_none();
    loop {
        if started.elapsed() > SEARCH_BUDGET {
            return Ok(out);
        }
        line.clear();
        let n = reader
            .by_ref()
            .take(SEARCH_TAIL + 1)
            .read_until(b'\n', &mut line)? as u64;
        if n == 0 {
            out.complete = true;
            return Ok(out);
        }
        let at = offset;
        offset += n;
        // Do not advance the searched prefix past an unfinished entry: an append may complete it.
        if line.last() != Some(&b'\n') {
            offset += reader.skip_until(b'\n')? as u64;
            continue;
        }
        out.through = offset;
        trim_newline(&mut line);
        if let Some(s) = said_line(&line, at) {
            if !keeping {
                keeping = s.user
                    && after.is_some_and(|tags| tags.iter().any(|tag| s.text.contains(*tag)));
            }
            if keeping {
                out.entries.push(s);
                out.lines.push((at, n));
            }
        }
    }
}

/// The answer to each request tag. `prefix` starts every request tag; `settled` means the session is
/// idle, so a final message at the end of the file has ended its turn rather than being a step of
/// one still running.
///
/// A turn runs on to its first final message: input steered into it before then (OMP takes it in at
/// a tool boundary) is part of it. That final message answers the latest request of the turn, and
/// covers every earlier one ([`Reply::Joined`]), also earlier requests of the same user entry (one
/// batch). Every later final message before the next input ends a turn OMP started by itself (a
/// background job's result): it never replaces the answer. A request handed for an answer with the
/// lead's tool takes none of them, and never takes the answer from an earlier request.
pub(crate) fn replies(
    path: &Path,
    tags: &[String],
    prefix: &str,
    settled: bool,
    offsets: &mut ReplyOffsets,
) -> Result<Vec<Reply>> {
    if tags.is_empty() {
        offsets.tags.clear();
        return Ok(Vec::new());
    }
    let Some(entries) = message_entries(path, tags, offsets)? else {
        return Ok(vec![Reply::Pending; tags.len()]);
    };
    Ok(replies_from_entries(
        &entries, tags, prefix, settled, offsets,
    ))
}

fn replies_from_entries(
    entries: &[Said],
    tags: &[String],
    prefix: &str,
    settled: bool,
    offsets: &mut ReplyOffsets,
) -> Vec<Reply> {
    tags.iter()
        .map(|tag| {
            let Some((at, request)) = entries
                .iter()
                .enumerate()
                .rev()
                .find(|(_, e)| e.user && e.text.contains(tag.as_str()))
            else {
                return match offsets.tags.get(tag) {
                    Some(
                        ReplyPosition::Request(_)
                        | ReplyPosition::Searched {
                            complete: false, ..
                        },
                    ) => Reply::Pending,
                    _ => Reply::NotFound,
                };
            };
            let rest = request
                .text
                .find(tag.as_str())
                .and_then(|i| request.text.get(i + tag.len()..))
                .unwrap_or_default();
            let span = entries.get(at + 1..).unwrap_or_default();
            if tool_line(tag).is_some_and(|line| handed_for_tool(rest, &line)) {
                if span.iter().any(|e| e.user) {
                    offsets.tags.remove(tag);
                } else {
                    offsets.remember(tag, ReplyPosition::Request(request.offset));
                }
                return Reply::Tool;
            }
            // A final message counts once anything follows it or the session is idle.
            let counts = |part: &[Said], i: usize, ended: bool| {
                part.get(i).is_some_and(|e| {
                    !e.user
                        && e.stop.as_deref() == Some("stop")
                        && !e.tool_call
                        && !e.text.trim().is_empty()
                        && (settled || ended || i + 1 < part.len())
                })
            };
            let Some(answer) = (0..span.len()).find(|&i| counts(span, i, false)) else {
                offsets.remember(tag, ReplyPosition::Request(request.offset));
                return Reply::Pending;
            };
            let turn = span.get(..answer).unwrap_or_default();
            if takes_answer(rest, prefix)
                || turn.iter().any(|e| e.user && takes_answer(&e.text, prefix))
            {
                offsets.tags.remove(tag);
                return Reply::Joined;
            }
            let after = span.get(answer + 1..).unwrap_or_default();
            let end = after.iter().position(|e| e.user);
            if end.is_some() {
                offsets.tags.remove(tag);
            } else {
                offsets.remember(tag, ReplyPosition::Request(request.offset));
            }
            let later = after.get(..end.unwrap_or(after.len())).unwrap_or_default();
            Reply::Answer {
                text: span
                    .get(answer)
                    .map_or_else(String::new, |e| e.text.clone()),
                more: (0..later.len())
                    .filter(|&i| counts(later, i, end.is_some()))
                    .filter_map(|i| later.get(i).map(|e| e.text.clone()))
                    .collect(),
                open: end.is_none(),
            }
        })
        .collect()
}

/// The line a request with `tag` (`[<relay> <room>/<message>]`) carries when it was handed for an
/// answer with the lead's tool.
fn tool_line(tag: &str) -> Option<String> {
    tag.strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .and_then(|t| t.split_once(' '))
        .map(|(relay, id)| tool_request(relay, id))
}

/// Whether `rest` (a request's text after its tag) hands it for the lead's tool: `line` on a line of
/// its own, never a quote of it (the owner's text is quoted line by line).
fn handed_for_tool(rest: &str, line: &str) -> bool {
    rest.lines().any(|l| l.trim_end() == line)
}

/// Whether `text` carries a request of `prefix` that the turn's final message answers: a hand-off
/// (its tag starts a line followed by [`REQUEST_FROM_OWNER`], as the envelope puts it; a reminder
/// or recap only names a tag) not handed for the lead's tool.
fn takes_answer(text: &str, prefix: &str) -> bool {
    let mut at = 0;
    text.split_inclusive('\n').any(|line| {
        let start = at;
        at += line.len();
        let Some(tag) = line
            .starts_with(prefix)
            .then(|| line.find(']').and_then(|end| line.get(..=end)))
            .flatten()
            .filter(|tag| {
                line.get(tag.len()..)
                    .is_some_and(|r| r.starts_with(REQUEST_FROM_OWNER))
            })
        else {
            return false;
        };
        let rest = text.get(start + tag.len()..).unwrap_or_default();
        !tool_line(tag).is_some_and(|tool| handed_for_tool(rest, &tool))
    })
}

/// [`replies`] on the blocking pool.
pub(crate) async fn read_replies(
    path: PathBuf,
    tags: Vec<String>,
    prefix: String,
    settled: bool,
    offsets: Arc<Mutex<ReplyOffsets>>,
) -> Result<Vec<Reply>> {
    tokio::task::spawn_blocking(move || {
        let mut offsets = offsets.lock().unwrap_or_else(PoisonError::into_inner);
        match replies(&path, &tags, &prefix, settled, &mut offsets) {
            Err(TranscriptError::TooLarge) => {
                // A turn already in flight can cross the hard limit before rollover. A tagged
                // answer entirely in the bounded tail still proves the reply.
                let started = Instant::now();
                let mut file = read_only(&path)?;
                let len = file.metadata()?.len();
                let start = len.saturating_sub(SEARCH_TAIL);
                file.seek(SeekFrom::Start(start))?;
                let mut tail = BufReader::new(file.take(len - start));
                let start = start + u64::try_from(tail.skip_until(b'\n')?).unwrap_or(u64::MAX);
                let scan = message_lines(&mut tail, start, started, None)?;
                if !scan.complete {
                    return Ok(vec![Reply::Pending; tags.len()]);
                }
                Ok(replies_from_entries(
                    &scan.entries,
                    &tags,
                    &prefix,
                    settled,
                    &mut ReplyOffsets::default(),
                ))
            }
            result => result,
        }
    })
    .await
    .map_err(|e| TranscriptError::Io(format!("reply task: {e}")))?
}

/// [`find_marker`] on the blocking pool; a worker's session file is searched on the worker.
pub(crate) async fn search(path: PathBuf, marker: String) -> Result<Found> {
    if let Some((worker, file)) = crate::worker::split_remote(&path) {
        let link = crate::worker::link::connect(worker)
            .await
            .map_err(TranscriptError::Io)?;
        let answer = link
            .find(file, &marker)
            .await
            .map_err(TranscriptError::Io)?;
        let reason = || {
            answer
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("the worker could not read the whole file")
                .to_string()
        };
        return match answer.get("found").and_then(Value::as_str) {
            Some("yes") => Ok(Found::Yes),
            Some("absent") => Ok(Found::Absent),
            Some("missing") => Ok(Found::Missing),
            Some("unknown") => Ok(Found::Unknown(reason())),
            _ => Err(TranscriptError::Io(
                "the worker's search answer is unknown".into(),
            )),
        };
    }
    tokio::task::spawn_blocking(move || find_marker(&path, &marker))
        .await
        .map_err(|e| TranscriptError::Io(format!("search task: {e}")))?
}

/// Whether [`search`] would find `marker` (`Yes`), for a caller to which every other outcome
/// means the same; a local file is searched without proving absence ([`has_marker`]).
pub(crate) async fn present(path: PathBuf, marker: String) -> Result<bool> {
    if crate::worker::split_remote(&path).is_some() {
        return Ok(search(path, marker).await? == Found::Yes);
    }
    tokio::task::spawn_blocking(move || has_marker(&path, &marker))
        .await
        .map_err(|e| TranscriptError::Io(format!("search task: {e}")))?
}

/// [`exact`] on the blocking pool; a worker's session file is verified on the worker, its paths
/// given as the hub records them (`worker:<name>:/path`).
pub(crate) async fn verify(
    path: PathBuf,
    root: PathBuf,
    session: String,
    folder: Folder,
) -> Result<Option<Transcript>> {
    if let Some((worker, file)) = crate::worker::split_remote(&path) {
        let local = |p: &Path| {
            crate::worker::split_remote(p)
                .map_or_else(|| p.display().to_string(), |(_, f)| f.into())
        };
        let (kind, dir) = match &folder {
            Folder::Exactly(d) => ("exactly", d),
            Folder::Recorded(d) => ("recorded", d),
        };
        let params = serde_json::json!({
            "path": file,
            "root": local(&root),
            "session": session,
            kind: local(dir),
        });
        let link = crate::worker::link::connect(worker)
            .await
            .map_err(TranscriptError::Io)?;
        let answer = link.verify(params).await.map_err(TranscriptError::Io)?;
        if answer.is_null() {
            return Ok(None);
        }
        let cwd = answer
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Ok(Some(Transcript {
            model: answer
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            cwd: PathBuf::from(cwd),
        }));
    }
    tokio::task::spawn_blocking(move || exact(&path, &root, &session, &folder))
        .await
        .map_err(|e| TranscriptError::Io(format!("verify task: {e}")))?
}

/// Exact resume with a diagnostic for the precise failed verification gate.
pub(crate) async fn verify_exact(
    path: PathBuf,
    root: PathBuf,
    session: String,
    folder: Folder,
) -> Result<Transcript> {
    if crate::worker::split_remote(&path).is_some() {
        return verify(path, root, session, folder)
            .await?
            .ok_or(TranscriptError::Verification(
                VerificationCheck::RemoteUnverified,
            ));
    }
    tokio::task::spawn_blocking(move || exact_checked(&path, &root, &session, &folder))
        .await
        .map_err(|e| TranscriptError::Io(format!("verify task: {e}")))?
}

/// An unpinned local lead can retire a verified transcript instead of reopening it.
pub(crate) enum LeadTranscript {
    Resume(Transcript),
    Retire { cwd: PathBuf },
}

/// Verifies the lead binding even when its history is too big to read. Retirement does not
/// parse, mutate, or resume that history, and still requires all path and header checks.
pub(crate) async fn inspect_lead(
    path: PathBuf,
    root: PathBuf,
    session: String,
    folder: Folder,
) -> Result<LeadTranscript> {
    tokio::task::spawn_blocking(move || {
        let (handle, cwd, len) = exact_header(&path, &root, &session, &folder, None)?;
        if len >= LEAD_ROLLOVER_BYTES {
            Ok(LeadTranscript::Retire { cwd })
        } else {
            read_branch(handle, cwd).map(LeadTranscript::Resume)
        }
    })
    .await
    .map_err(|e| TranscriptError::Io(format!("verify task: {e}")))?
}

/// A session file larger than this is an issue for spend reading (WS req. 34).
const SPEND_FILE_MAX: u64 = 64 * 1024 * 1024;

/// Token and cost totals of one session file, read incrementally (WS-20; WS req. 30-35): from the
/// last offset while the file identity is unchanged, from the start again when it shrank or was
/// replaced. Only numbers are kept, never content. Any issue makes the totals unknown. Lanes read
/// it through [`SpendTree`].
#[derive(Debug, Default)]
struct Spend {
    identity: Option<(u64, u64)>,
    offset: u64,
    /// Billed calls by record ID: tokens and cost, to tell a repeat from a conflict.
    calls: HashMap<String, (u64, u64)>,
    tokens: u64,
    /// Cost in micro-dollars, so sums stay exact.
    micros: u64,
    issue: Option<String>,
}

impl Spend {
    /// Reads what was appended since the last call. Calls before `since_ms` are not charged.
    pub(crate) fn read(&mut self, path: &Path, since_ms: i64) {
        if let Err(e) = self.step(path, since_ms) {
            self.issue = Some(e);
        }
    }

    fn step(&mut self, path: &Path, since_ms: i64) -> std::result::Result<(), String> {
        let meta = fs::symlink_metadata(path).map_err(|e| format!("unreadable: {e}"))?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != rustix::process::getuid().as_raw()
        {
            return Err("not a regular single-link file of this user".into());
        }
        if meta.len() > SPEND_FILE_MAX {
            return Err("larger than 64 MiB".into());
        }
        let identity = (meta.dev(), meta.ino());
        if self.identity != Some(identity) || meta.len() < self.offset {
            *self = Self {
                identity: Some(identity),
                ..Self::default()
            };
        }
        let mut file = File::open(path).map_err(|e| format!("unreadable: {e}"))?;
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|e| format!("unreadable: {e}"))?;
        let mut reader = BufReader::new(file.take(meta.len() - self.offset));
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader
                .read_until(b'\n', &mut line)
                .map_err(|e| format!("unreadable: {e}"))?;
            // A line without its end is read again next time.
            if n == 0 || line.last() != Some(&b'\n') {
                break;
            }
            self.offset += n as u64;
            if !Outline::of(&line).is_some_and(|kind| kind.spends_nothing())
                && let Ok(entry) = serde_json::from_slice::<Value>(&line)
            {
                self.entry(&entry, since_ms)?;
            }
        }
        Ok(())
    }

    fn entry(&mut self, entry: &Value, since_ms: i64) -> std::result::Result<(), String> {
        let usage = match entry.get("type").and_then(Value::as_str) {
            Some("message") => entry
                .get("message")
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                .and_then(|m| m.get("usage")),
            Some("model_usage") => entry.get("usage").or(Some(entry)),
            _ => None,
        };
        let Some(usage) = usage else {
            return Ok(());
        };
        let at = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|t| t.parse::<jiff::Timestamp>().ok())
            .map(jiff::Timestamp::as_millisecond);
        if at.is_some_and(|at| at < since_ms) {
            return Ok(());
        }
        let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        let tokens = n("input") + n("output") + n("cacheWrite");
        let cost = usage
            .pointer("/cost/total")
            .or_else(|| usage.get("cost"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(0.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let micros = (cost * 1_000_000.0).round() as u64;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("@{}", self.offset), str::to_string);
        match self.calls.get(&id) {
            Some(seen) if *seen == (tokens, micros) => Ok(()),
            Some(_) => Err(format!("call {id} seen twice with different numbers")),
            None => {
                self.calls.insert(id, (tokens, micros));
                self.tokens += tokens;
                self.micros += micros;
                Ok(())
            }
        }
    }
}

/// Entries a directory of a session's artifact tree may hold before spend reading gives up (WS
/// req. 34), and how deep subagent spawns nest.
const TREE_DIR_MAX: usize = 4096;
const TREE_DEPTH_MAX: usize = 8;

/// Totals of a session file and of every subagent and advisor transcript OMP keeps next to it
/// (WS-20, WS req. 33). OMP stores those in the session's artifact directory, the session file's
/// path without `.jsonl`, as `<agent>.jsonl`, nested in `<agent>/` per spawn; a child is found by
/// its place in that tree, which only its parent session writes. Each file is read incrementally;
/// any issue in any file makes the totals unknown.
#[derive(Debug, Default)]
pub(crate) struct SpendTree {
    files: HashMap<PathBuf, Spend>,
}

impl SpendTree {
    /// Reads what every file of the tree appended since the last call: tokens and US dollars over
    /// all of them, and how many child transcripts there are.
    pub(crate) fn read(
        &mut self,
        main: &Path,
        since_ms: i64,
    ) -> std::result::Result<(f64, f64, usize), String> {
        let mut paths = vec![main.to_path_buf()];
        children(&main.with_extension(""), 0, &mut paths)?;
        self.files.retain(|p, _| paths.contains(p));
        let (mut tokens, mut micros) = (0u64, 0u64);
        for path in &paths {
            let spend = self.files.entry(path.clone()).or_default();
            spend.read(path, since_ms);
            if let Some(issue) = &spend.issue {
                let name = path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                return Err(format!("{name}: {issue}"));
            }
            tokens += spend.tokens;
            micros += spend.micros;
        }
        #[allow(clippy::cast_precision_loss)]
        Ok((tokens as f64, micros as f64 / 1_000_000.0, paths.len() - 1))
    }
}

/// Every `*.jsonl` below `dir`, depth first; a missing directory has none. Spill output under
/// `local/` holds no transcripts and is skipped.
fn children(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> std::result::Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: unreadable: {e}", dir.display())),
    };
    let mut found: Vec<(PathBuf, bool)> = Vec::new();
    for (n, entry) in entries.enumerate() {
        if n >= TREE_DIR_MAX {
            return Err(format!("{}: over {TREE_DIR_MAX} entries", dir.display()));
        }
        let entry = entry.map_err(|e| format!("{}: unreadable: {e}", dir.display()))?;
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: unreadable: {e}", dir.display()))?;
        let path = entry.path();
        if kind.is_dir() && entry.file_name() != "local" {
            found.push((path, true));
        } else if kind.is_file() && path.extension().is_some_and(|x| x == "jsonl") {
            found.push((path, false));
        }
    }
    found.sort();
    for (path, is_dir) in found {
        if !is_dir {
            out.push(path);
        } else if depth + 1 < TREE_DEPTH_MAX {
            children(&path, depth + 1, out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "transcript_read_tests.rs"]
mod read_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_trace_names_both_the_session_and_previous_file() {
        let scratch = crate::sys::fs::tests::scratch("move-trace");
        let dir = fs::canonicalize(&scratch).unwrap();
        let previous = dir.join("old.jsonl");
        let path = dir.join("new.jsonl");
        for (head, expected) in [
            (serde_json::json!({"type":"session", "id":"same"}), false),
            (
                serde_json::json!({"type":"session", "id":"other", "previousSessionFiles":[previous]}),
                false,
            ),
            (
                serde_json::json!({"type":"session", "id":"same", "previousSessionFiles":["/unrelated.jsonl"]}),
                false,
            ),
            (
                serde_json::json!({"type":"session", "id":"same", "previousSessionFiles":previous}),
                false,
            ),
            (
                serde_json::json!({"type":"message", "id":"same", "previousSessionFiles":[previous]}),
                false,
            ),
            (
                serde_json::json!({"type":"session", "id":"same", "previousSessionFiles":[previous]}),
                true,
            ),
        ] {
            fs::write(&path, format!("{{\"type\":\"title\"}}\n{head}\n")).unwrap();
            assert_eq!(
                moved_from(&path, "same", &previous).unwrap(),
                expected,
                "{head}"
            );
        }
    }

    #[test]
    fn replies_follow_the_turn_a_request_started() {
        use serde_json::json;
        let dir = crate::sys::fs::tests::scratch("replies");
        let path = dir.join("s.jsonl");
        let user = |t: &str| {
            json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": t}]}}).to_string()
        };
        let said = |t: &str, stop: &str, tool: bool| {
            let mut content = vec![json!({"type": "text", "text": t})];
            if tool {
                content
                    .push(json!({"type": "toolCall", "id": "c", "name": "bash", "arguments": {}}));
            }
            json!({"type": "message", "message": {"role": "assistant", "content": content, "stopReason": stop}}).to_string()
        };
        let request = |id: &str, text: &str| {
            format!("[d {id}]{REQUEST_FROM_OWNER}, room r\nThe owner wrote:\n> {text}")
        };
        let lines = [
            r#"{"type":"session","id":"x"}"#.to_string(),
            user(&format!("[cataly:1] from owner\n{}", request("a", "one"))),
            said("looking", "toolUse", true),
            // Steered into the running turn at a tool boundary, then a hub notice the same way;
            // a recap names a request without handing one on.
            user(&format!("[cataly:2] from owner\n{}", request("b", "two"))),
            said("still looking", "toolUse", true),
            user("[cataly:3] from cataly\nlane ci reported:\n[d x] was answered earlier"),
            said("first answer", "stop", false),
            // A tern delivery is a request; another extension's custom message is not.
            json!({"type": "custom_message", "customType": "cataly-delivery", "content": format!("[cataly:4] from owner\n{}", request("c", "three")), "display": true}).to_string(),
            said("thinking", "toolUse", true),
            r#"{"type":"custom_message","customType":"other","content":"[d y] request from the owner","display":true}"#.to_string(),
            user(&format!(
                "[cataly:5] 2 messages queued during your turn, oldest first:\n\n(1) owner, 10:01 UTC:\n{}\n\n(2) owner, 10:02 UTC:\n{}",
                request("e", "five"),
                request("f", "six")
            )),
            said("done", "stop", false),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let tags: Vec<String> = ["[d a]", "[d b]", "[d c]", "[d e]", "[d f]", "[d z]"]
            .map(String::from)
            .to_vec();
        let answer = |text: &str, open: bool| Reply::Answer {
            text: text.into(),
            more: Vec::new(),
            open,
        };
        let mut offsets = ReplyOffsets::default();
        let got = replies(&path, &tags, "[d ", false, &mut offsets).unwrap();
        assert_eq!(
            got[0],
            Reply::Joined,
            "a later request steered into its turn"
        );
        assert_eq!(
            got[1],
            answer("first answer", false),
            "the latest request of the turn, past a notice naming a request"
        );
        assert_eq!(got[2], Reply::Pending, "the session still works");
        assert_eq!(got[3], Reply::Pending);
        assert_eq!(got[4], Reply::Pending);
        assert_eq!(got[5], Reply::NotFound);
        let got = replies(&path, &tags, "[d ", true, &mut offsets).unwrap();
        assert_eq!(got[2], Reply::Joined, "a later batch entered its turn");
        assert_eq!(got[3], Reply::Joined, "a later request in the same batch");
        assert_eq!(got[4], answer("done", true));
    }

    /// A request handed for the lead's tool takes no turn text, and never takes the final message
    /// from an earlier request of its turn.
    #[test]
    fn a_tool_request_in_a_turn_leaves_its_answer_to_the_earlier_request() {
        use serde_json::json;
        let dir = crate::sys::fs::tests::scratch("replies-tool");
        let path = dir.join("s.jsonl");
        let user = |t: &str| {
            json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": t}]}}).to_string()
        };
        let said = |t: &str, stop: &str| {
            json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": t}], "stopReason": stop}}).to_string()
        };
        let lines = [
            r#"{"type":"session","id":"x"}"#.to_string(),
            user(&format!(
                "[cataly:1] from owner\n[d i]{REQUEST_FROM_OWNER}, room r\n> nine"
            )),
            said("working", "toolUse"),
            user(&format!(
                "[cataly:2] from owner\n[d j]{REQUEST_FROM_OWNER}, room r\n> ten\n{}\n{TOOL_REQUEST_NAME}",
                // The marker as 0.2.10 wrote it: a session file from before an update.
                "[answer] Your final message is not posted: answer with cataly_lead op answer, \
                 message \"d:j\"."
            )),
            said("final", "stop"),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let tags = vec!["[d i]".to_string(), "[d j]".to_string()];
        let got = replies(&path, &tags, "[d ", true, &mut ReplyOffsets::default()).unwrap();
        assert_eq!(
            got,
            [
                Reply::Answer {
                    text: "final".into(),
                    more: Vec::new(),
                    open: true
                },
                Reply::Tool
            ]
        );
    }

    #[test]
    fn a_reply_tag_outside_the_newest_8_mib_keeps_its_answer() {
        use std::io::{Seek as _, Write as _};

        let dir = crate::sys::fs::tests::scratch("reply-old-tag");
        let path = dir.join("s.jsonl");
        let mut file = std::io::BufWriter::new(File::create(&path).unwrap());
        writeln!(file, r#"{{"type":"session","id":"x"}}"#).unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"role":"user","content":"earlier input"}}}}"#
        )
        .unwrap();
        let request_at = file.stream_position().unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"role":"user","content":"[d old] request"}}}}"#
        )
        .unwrap();
        let filler = serde_json::json!({
            "type": "message",
            "message": {"role": "toolResult", "content": "x".repeat(64 * 1024)}
        })
        .to_string();
        for _ in 0..144 {
            writeln!(file, "{filler}").unwrap();
        }
        writeln!(
            file,
            r#"{{"type":"message","message":{{"role":"assistant","content":"the answer","stopReason":"stop"}}}}"#
        )
        .unwrap();
        file.flush().unwrap();
        let tags = ["[d old]".into()];
        let mut offsets = ReplyOffsets::default();
        assert_eq!(
            replies(&path, &tags, "[d ", true, &mut offsets).unwrap(),
            vec![Reply::Answer {
                text: "the answer".into(),
                more: Vec::new(),
                open: true,
            }]
        );
        assert_eq!(
            offsets.tags.get("[d old]"),
            Some(&ReplyPosition::Request(request_at))
        );
        let entries = message_entries(&path, &tags, &mut offsets)
            .unwrap()
            .unwrap();
        assert_eq!(entries[0].offset, request_at, "the head is not read again");
        assert_eq!(entries[0].text, "[d old] request");

        writeln!(
            file,
            r#"{{"type":"custom_message","customType":"cataly-delivery","content":"[d new] next"}}"#
        )
        .unwrap();
        file.flush().unwrap();
        let mut cold = ReplyOffsets::default();
        assert_eq!(
            replies(
                &path,
                &["[d old]".into(), "[d new]".into()],
                "[d ",
                false,
                &mut cold,
            )
            .unwrap(),
            vec![
                Reply::Answer {
                    text: "the answer".into(),
                    more: Vec::new(),
                    open: false,
                },
                Reply::Pending,
            ],
            "head and tail entries keep their order"
        );
        assert_eq!(cold.tags.len(), 1, "a closed request leaves the cache");
        assert!(cold.tags.contains_key("[d new]"));
    }

    #[test]
    fn reply_search_resumes_after_absence() {
        use std::io::Write as _;

        let dir = crate::sys::fs::tests::scratch("reply-missing-tag");
        let path = dir.join("s.jsonl");
        let mut file = std::io::BufWriter::new(File::create(&path).unwrap());
        let filler = serde_json::json!({
            "type": "message",
            "message": {"role": "toolResult", "content": "x".repeat(64 * 1024)}
        })
        .to_string();
        for _ in 0..144 {
            writeln!(file, "{filler}").unwrap();
        }
        writeln!(
            file,
            r#"{{"type":"message","message":{{"role":"assistant","content":"earlier answer","stopReason":"stop"}}}}"#
        )
        .unwrap();
        file.flush().unwrap();
        let tags = ["[d queued]".into()];
        let mut offsets = ReplyOffsets::default();
        assert_eq!(
            replies(&path, &tags, "[d ", true, &mut offsets).unwrap(),
            vec![Reply::NotFound]
        );
        assert!(
            message_entries(&path, &tags, &mut offsets)
                .unwrap()
                .unwrap()
                .is_empty(),
            "an unchanged transcript is not searched again for an absent tag"
        );
        file.write_all(
            b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"[d que",
        )
        .unwrap();
        file.flush().unwrap();
        assert_eq!(
            replies(&path, &tags, "[d ", true, &mut offsets).unwrap(),
            vec![Reply::NotFound]
        );
        file.write_all(b"ued] request\"}}\n").unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"role":"assistant","content":"new answer","stopReason":"stop"}}}}"#
        )
        .unwrap();
        file.flush().unwrap();
        assert_eq!(
            replies(&path, &tags, "[d ", true, &mut offsets).unwrap(),
            vec![Reply::Answer {
                text: "new answer".into(),
                more: Vec::new(),
                open: true,
            }],
            "a partial entry is searched again after it is completed"
        );
    }

    #[test]
    fn reply_search_keeps_tail_answers_when_head_budget_expires() {
        let head =
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"[d old]\"}}\n";
        let tail = concat!(
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"[d ready]\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"ready answer\",\"stopReason\":\"stop\"}}\n"
        );
        let text = format!("{head}{tail}");
        let mut reader = std::io::Cursor::new(text.as_bytes());
        let start = head.len() as u64;
        reader.set_position(start);
        let tail = message_lines(&mut reader, start, Instant::now(), None).unwrap();
        assert!(tail.complete);
        let tags = ["[d old]".into(), "[d ready]".into(), "[d absent]".into()];
        let mut offsets = ReplyOffsets::default();
        offsets.remember(
            "[d absent]",
            ReplyPosition::Searched {
                through: text.len() as u64,
                complete: true,
            },
        );
        let expired = Instant::now()
            .checked_sub(SEARCH_BUDGET + Duration::from_millis(1))
            .unwrap();
        let entries =
            finish_messages(&mut reader, start, tail, &tags, &mut offsets, expired).unwrap();
        assert_eq!(
            replies_from_entries(&entries, &tags, "[d ", true, &mut offsets),
            vec![
                Reply::Pending,
                Reply::Answer {
                    text: "ready answer".into(),
                    more: Vec::new(),
                    open: true,
                },
                Reply::NotFound,
            ],
            "only the tag whose head search is unfinished waits"
        );
        assert_eq!(
            offsets.tags.get("[d old]"),
            Some(&ReplyPosition::Searched {
                through: 0,
                complete: false,
            })
        );
    }

    #[test]
    fn reply_search_keeps_only_matched_head_entries() {
        let text = concat!(
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"unrelated request\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"unrelated answer\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"[d wanted]\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"wanted answer\"}}\n"
        );
        let mut reader = std::io::Cursor::new(text);
        let scan = message_lines(&mut reader, 0, Instant::now(), Some(&["[d wanted]"])).unwrap();
        assert!(scan.complete);
        assert_eq!(scan.through, text.len() as u64);
        assert_eq!(scan.entries.len(), 2);
        assert_eq!(scan.entries[0].text, "[d wanted]");
        assert_eq!(scan.entries[1].text, "wanted answer");
    }

    #[test]
    fn reply_offsets_reset_when_the_file_changes_or_requests_leave() {
        let dir = crate::sys::fs::tests::scratch("reply-offsets");
        let path = dir.join("s.jsonl");
        let user = "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"[d a] request\"}}\n";
        let header = "{\"type\":\"session\",\"id\":\"x\"}\n";
        let tags = ["[d a]".into()];
        let mut offsets = ReplyOffsets::default();
        fs::write(&path, format!("{header}{user}")).unwrap();
        assert_eq!(
            replies(&path, &tags, "[d ", false, &mut offsets).unwrap(),
            vec![Reply::Pending]
        );
        assert_eq!(
            offsets.tags.get("[d a]"),
            Some(&ReplyPosition::Request(header.len() as u64))
        );

        fs::write(&path, user).unwrap();
        let entries = message_entries(&path, &tags, &mut offsets)
            .unwrap()
            .unwrap();
        assert!(
            offsets.tags.is_empty(),
            "truncation invalidates the offsets"
        );
        assert_eq!(entries[0].offset, 0);
        replies(&path, &tags, "[d ", false, &mut offsets).unwrap();
        let identity = offsets.identity;

        let replacement = dir.join("replacement.jsonl");
        fs::write(&replacement, format!("{header}{user}")).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let entries = message_entries(&path, &tags, &mut offsets)
            .unwrap()
            .unwrap();
        assert_ne!(offsets.identity, identity);
        assert!(
            offsets.tags.is_empty(),
            "replacement invalidates the offsets"
        );
        assert_eq!(entries[0].offset, header.len() as u64);
        replies(&path, &tags, "[d ", false, &mut offsets).unwrap();
        assert_eq!(offsets.tags.len(), 1);
        assert_eq!(
            replies(&path, &[], "[d ", false, &mut offsets).unwrap(),
            Vec::<Reply>::new()
        );
        assert!(offsets.tags.is_empty(), "unrequested tags are not retained");
    }

    #[test]
    fn reply_reads_keep_the_file_and_time_bounds() {
        let dir = crate::sys::fs::tests::scratch("reply-bounds");
        let path = dir.join("s.jsonl");
        File::create(&path)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        assert_eq!(
            replies(
                &path,
                &["[d a]".into()],
                "[d ",
                true,
                &mut ReplyOffsets::default(),
            ),
            Err(TranscriptError::TooLarge)
        );
        let mut input = std::io::Cursor::new(b"{}\n");
        let started = Instant::now()
            .checked_sub(SEARCH_BUDGET + Duration::from_millis(1))
            .unwrap();
        assert!(
            !message_lines(&mut input, 0, started, None)
                .unwrap()
                .complete
        );
    }

    #[test]
    fn oversized_transcript_proves_only_a_marker_found_in_its_tail() {
        use std::io::Write as _;

        let dir = crate::sys::fs::tests::scratch("oversized-marker");
        let path = dir.join("s.jsonl");
        File::create(&path)
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        let mut tail = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(
            tail,
            "\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"exact-marker\"}}}}"
        )
        .unwrap();
        assert_eq!(find_marker(&path, "exact-marker"), Ok(Found::Yes));
        assert!(matches!(
            find_marker(&path, "not-found"),
            Ok(Found::Unknown(_))
        ));
    }

    #[test]
    fn a_turn_omp_starts_itself_never_replaces_the_answer() {
        let dir = crate::sys::fs::tests::scratch("continuations");
        let path = dir.join("s.jsonl");
        let said = |t: &str, stop: &str, tool: bool| {
            let tool = if tool {
                r#",{"type":"toolCall","id":"c","name":"bash","arguments":{}}"#
            } else {
                ""
            };
            format!(
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{t}"}}{tool}],"stopReason":"{stop}"}}}}"#
            )
        };
        let result = r#"{"type":"custom_message","customType":"async-result","content":"done","display":true}"#;
        let mut lines = vec![
            r#"{"type":"session","id":"x"}"#.to_string(),
            r#"{"type":"message","message":{"role":"user","content":"[d a] back up"}}"#.to_string(),
            said("started the backup", "stop", false),
            result.to_string(),
            said("checking", "toolUse", true),
            said("the backup finished", "stop", false),
            result.to_string(),
            said("cleaned up", "stop", false),
        ];
        let mut offsets = ReplyOffsets::default();
        let mut read = |lines: &[String], settled| {
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            replies(&path, &["[d a]".to_string()], "[d ", settled, &mut offsets)
                .unwrap()
                .remove(0)
        };
        let reply = |more: &[&str], open| Reply::Answer {
            text: "started the backup".into(),
            more: more.iter().map(|m| (*m).to_string()).collect(),
            open,
        };
        assert_eq!(
            read(&lines, false),
            reply(&["the backup finished"], true),
            "the last turn may still run"
        );
        assert_eq!(
            read(&lines, true),
            reply(&["the backup finished", "cleaned up"], true)
        );
        lines.push(r#"{"type":"message","message":{"role":"user","content":"[d b] next"}}"#.into());
        lines.push(said("next answer", "stop", false));
        assert_eq!(
            read(&lines, false),
            reply(&["the backup finished", "cleaned up"], false),
            "the next input closes the request's turns"
        );
    }

    /// A request handed for an answer with the lead's tool takes no turn text; a quote of that
    /// line in the owner's text, or the line naming another request, does not make one so.
    #[test]
    fn a_request_handed_for_a_tool_answer_takes_no_turn_text() {
        let dir = crate::sys::fs::tests::scratch("tool-requests");
        let path = dir.join("s.jsonl");
        let user = |t: String| {
            serde_json::json!({"type": "message", "message": {"role": "user", "content": t}})
                .to_string()
        };
        let said = |t: &str| {
            serde_json::json!({"type": "message", "message": {"role": "assistant",
                "content": [{"type": "text", "text": t}], "stopReason": "stop"}})
            .to_string()
        };
        let line = tool_request("d", "r/a");
        let lines = [
            serde_json::json!({"type": "session", "id": "x"}).to_string(),
            user(format!("[d r/a] by tool\n{line}")),
            said("not an answer"),
            user(format!("[d r/b] what is this?\n> {line}")),
            said("answer b"),
            user(format!("[d r/c] another's line\n{line}")),
            said("answer c"),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let tags = ["[d r/a]", "[d r/b]", "[d r/c]"].map(String::from).to_vec();
        let answer = |text: &str, open| Reply::Answer {
            text: text.into(),
            more: Vec::new(),
            open,
        };
        let mut offsets = ReplyOffsets::default();
        assert_eq!(
            replies(&path, &tags, "[d ", true, &mut offsets).unwrap(),
            vec![
                Reply::Tool,
                answer("answer b", false),
                answer("answer c", true)
            ]
        );
    }

    #[test]
    fn session_file_names() {
        let id = "0b9e7c1a-1111-4222-8333-444455556666";
        assert_eq!(
            session_file_id(&format!("2026-11-01T10-20-30-400Z_{id}.jsonl")),
            Some(id)
        );
        assert_eq!(
            session_file_id(&format!("2026-13-01T10-20-30-400Z_{id}.jsonl")),
            None
        );
        assert_eq!(session_file_id("x.jsonl"), None);
    }

    #[test]
    fn saved_model_prefers_the_branch_role() {
        let mut entries = HashMap::new();
        let entry = |parent: Option<&str>, model: Option<(&str, &str)>, assistant: Option<&str>| {
            BranchEntry {
                parent: parent.map(str::to_owned),
                model: model.map(|(r, s)| (r.to_owned(), s.to_owned())),
                assistant_model: assistant.map(str::to_owned),
            }
        };
        entries.insert(
            "a".to_owned(),
            entry(None, Some(("default", "p/one")), None),
        );
        entries.insert("b".to_owned(), entry(Some("a"), None, Some("p/legacy")));
        entries.insert(
            "c".to_owned(),
            entry(Some("b"), Some(("fallback", "p/fb")), None),
        );
        assert_eq!(saved_model(&entries, Some("c")).as_deref(), Some("p/one"));
        assert_eq!(saved_model(&entries, Some("b")).as_deref(), Some("p/one"));
        assert_eq!(saved_model(&entries, Some("x")), None);
        assert!(!model_selector("a b/c") && model_selector("a/b/c"));
    }

    #[test]
    fn markers_count_only_in_user_entries() {
        let dir = crate::sys::fs::tests::scratch("transcript");
        let path = dir.join("s.jsonl");
        let user = |text: &str| {
            serde_json::json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
                .to_string()
        };
        let assistant = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "[cataly:bbb] echoed"}]}});
        assert_eq!(find_marker(&path, "[cataly:aaa]").unwrap(), Found::Missing);
        fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"id\":\"x\"}}\n{}\n{assistant}\n{{\"type\":\"message\",\"mess",
                user("[cataly:aaa] owner\nhello")
            ),
        )
        .unwrap();
        assert_eq!(find_marker(&path, "[cataly:aaa]").unwrap(), Found::Yes);
        assert!(has_marker(&path, "[cataly:aaa]").unwrap());
        // A file that ends inside an entry proves nothing about a marker it does not show.
        assert!(matches!(
            find_marker(&path, "[cataly:bbb]").unwrap(),
            Found::Unknown(_)
        ));
        // The assistant's echo is no entry carrying the marker, without a proof of absence too.
        assert!(!has_marker(&path, "[cataly:bbb]").unwrap());
        let whole = fs::read_to_string(&path).unwrap();
        let complete = &whole[..=whole.rfind('\n').unwrap()];
        fs::write(&path, complete).unwrap();
        assert_eq!(find_marker(&path, "[cataly:bbb]").unwrap(), Found::Absent);
        let string_content = serde_json::json!({"type": "message", "message": {"role": "user", "content": "[cataly:ccc] x"}});
        fs::write(&path, format!("{string_content}\n")).unwrap();
        assert_eq!(find_marker(&path, "[cataly:ccc]").unwrap(), Found::Yes);
    }

    /// A delivery marker older than the newest 8 MiB is found; absence is proved only by reading
    /// the whole file, so a long transcript is not mistaken for one without the entry.
    #[test]
    fn a_marker_outside_the_newest_8_mib_is_found() {
        let dir = crate::sys::fs::tests::scratch("transcript-old-marker");
        let path = dir.join("s.jsonl");
        let user = |text: &str| {
            serde_json::json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
                .to_string()
        };
        let filler = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "x".repeat(64 * 1024)}]}}).to_string();
        let mut text = format!(
            "{{\"type\":\"session\",\"id\":\"x\"}}\n{}\n",
            user("[cataly:old] owner\nhi")
        );
        while u64::try_from(text.len()).unwrap() < SEARCH_TAIL + 2 * 1024 * 1024 {
            text.push_str(&filler);
            text.push('\n');
        }
        text.push_str(&user("[cataly:new] owner\nlater"));
        text.push('\n');
        fs::write(&path, &text).unwrap();
        assert_eq!(find_marker(&path, "[cataly:old]").unwrap(), Found::Yes);
        assert_eq!(find_marker(&path, "[cataly:new]").unwrap(), Found::Yes);
        assert_eq!(find_marker(&path, "[cataly:none]").unwrap(), Found::Absent);
        // The search without a proof of absence reads the head part too.
        assert!(has_marker(&path, "[cataly:old]").unwrap());
        assert!(!has_marker(&path, "[cataly:none]").unwrap());
        // The entry the tail starts inside is read whole by the head part.
        let edge = user(&format!("[cataly:edge] {}", "y".repeat(64)));
        let assistant = |text: &str| {
            serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
                .to_string()
        };
        let suffix = usize::try_from(SEARCH_TAIL).unwrap() - edge.len().div_ceil(2);
        let pad = assistant(&"x".repeat(suffix - 1 - assistant("").len()));
        assert_eq!(pad.len() + 1, suffix);
        fs::write(
            &path,
            format!("{{\"type\":\"session\",\"id\":\"x\"}}\n{edge}\n{pad}\n"),
        )
        .unwrap();
        assert_eq!(find_marker(&path, "[cataly:edge]").unwrap(), Found::Yes);
        assert_eq!(find_marker(&path, "[cataly:none]").unwrap(), Found::Absent);
        assert!(has_marker(&path, "[cataly:edge]").unwrap());
    }

    /// An unparsable line, an entry over 8 MiB or a partial last entry leaves absence unknown; a
    /// marker found elsewhere is still found.
    #[test]
    fn unreadable_parts_leave_absence_unknown() {
        let dir = crate::sys::fs::tests::scratch("transcript-unknown");
        let path = dir.join("s.jsonl");
        let user = |text: &str| {
            serde_json::json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
                .to_string()
        };
        fs::write(&path, format!("{}\nnot json\n", user("[cataly:a] x"))).unwrap();
        assert_eq!(find_marker(&path, "[cataly:a]").unwrap(), Found::Yes);
        assert!(has_marker(&path, "[cataly:a]").unwrap());
        assert!(!has_marker(&path, "[cataly:b]").unwrap());
        assert!(
            matches!(find_marker(&path, "[cataly:b]").unwrap(), Found::Unknown(r) if r.contains("not valid JSON"))
        );
        let long = format!(
            "{}\n{}\n",
            user("[cataly:a] x"),
            user(&"z".repeat(usize::try_from(SEARCH_TAIL).unwrap() + 16))
        );
        fs::write(&path, long).unwrap();
        assert!(
            matches!(find_marker(&path, "[cataly:b]").unwrap(), Found::Unknown(r) if r.contains("8 MiB"))
        );
        fs::write(
            &path,
            format!(
                "{}\n{{\"type\":\"message\",\"message\":{{\"content\":\"[cataly:b]",
                user("x")
            ),
        )
        .unwrap();
        assert!(
            matches!(find_marker(&path, "[cataly:b]").unwrap(), Found::Unknown(r) if r.contains("ends inside"))
        );
    }

    /// The owner's layout after a 0.1.0 lead: a title line first, the header cwd `<home>/tmp` while the
    /// default is now `<home>`, OMP's per-session folder (with a subagent transcript) and lock file next
    /// to the file, mode 0664 under 0700 parents. The lead resumes in its recorded folder; a lane
    /// still needs its exact folder; a foreign recorded folder and a redirecting sibling still refuse.
    #[test]
    fn a_session_resumes_in_its_recorded_folder_beside_omps_session_folder() {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::sys::fs::tests::scratch("owner-layout");
        // The hub works below its canonical state folder (`sys::paths`); macOS's temporary folder
        // lies below the `/var` symlink.
        let home = fs::canonicalize(&*base).unwrap().join("home");
        let work = home.join("tmp");
        let state = home.join("state/cataly");
        let root = state.join("sessions/lead");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&root).unwrap();
        for dir in [state.clone(), state.join("sessions"), root.clone()] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let id = "01a21383-7906-7055-a149-9cb73150b636";
        let stem = format!("2026-11-25T16-21-53-030Z_{id}");
        let file = root.join(format!("{stem}.jsonl"));
        let write = |cwd: &Path| {
            let lines = [
                serde_json::json!({"type": "title", "title": "lead"}),
                serde_json::json!({"type": "session", "version": 3, "id": id, "timestamp": "2026-11-25T16:21:53.030Z", "cwd": cwd}),
                serde_json::json!({"type": "model_change", "id": "m1", "parentId": null, "model": "anthropic/claude-opus-5-5"}),
            ];
            fs::write(&file, lines.map(|l| l.to_string() + "\n").concat()).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o664)).unwrap();
        };
        write(&work);
        let artifacts = root.join(&stem);
        fs::create_dir(&artifacts).unwrap();
        fs::set_permissions(&artifacts, fs::Permissions::from_mode(0o775)).unwrap();
        fs::write(
            artifacts.join("Scout.jsonl"),
            serde_json::json!({"type": "session", "id": "sub", "cwd": work}).to_string() + "\n",
        )
        .unwrap();
        fs::write(root.join(format!(".{stem}.jsonl.lock.os")), "").unwrap();
        let home = fs::canonicalize(&home).unwrap();
        let work = fs::canonicalize(&work).unwrap();

        let resumed = exact(&file, &root, id, &Folder::Recorded(home.clone())).unwrap();
        assert_eq!(
            resumed,
            Some(Transcript {
                model: Some("anthropic/claude-opus-5-5".into()),
                cwd: work.clone(),
            })
        );
        let lane = |cwd: &Path| exact(&file, &root, id, &Folder::Exactly(cwd.to_path_buf()));
        assert_eq!(lane(&home).unwrap(), None, "a lane keeps its exact folder");
        assert!(lane(&work).unwrap().is_some());

        let refuses_recorded = |cwd: &Path| {
            write(cwd);
            let result = exact_checked(&file, &root, id, &Folder::Recorded(home.clone()));
            assert!(
                matches!(
                    result,
                    Err(TranscriptError::Verification(
                        VerificationCheck::WorkingDirectory
                    ))
                ),
                "recorded cwd {cwd:?}: {result:?}"
            );
        };
        // The filesystem root can belong to the test's nonzero UID in a user namespace.
        let uid = rustix::process::getuid().as_raw();
        if let Some(foreign) = ["/", "/usr", "/etc", "/System", "/proc"]
            .into_iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .find(|p| fs::metadata(p).is_ok_and(|m| m.is_dir() && m.uid() != uid))
        {
            refuses_recorded(&foreign);
        }
        // Also prove rejection when the test host contains no foreign system directory.
        let not_a_dir = home.join("not-a-directory");
        fs::write(&not_a_dir, "").unwrap();
        refuses_recorded(&not_a_dir);
        write(&work);
        let other =
            root.join("2026-11-25T17-00-00-000Z_0b9e7c1a-1111-4222-8333-444455556666.jsonl");
        fs::write(
            &other,
            serde_json::json!({"type": "session", "id": "x", "cwd": work, "continuationOf": id})
                .to_string()
                + "\n",
        )
        .unwrap();
        assert_eq!(
            exact(&file, &root, id, &Folder::Recorded(home)).unwrap(),
            None,
            "a sibling continuing the session redirects the resume"
        );
    }

    #[test]
    fn spend_counts_subagent_and_advisor_transcripts() {
        let dir = crate::sys::fs::tests::scratch("spend-tree");
        let main = dir.join("2026-11-25T00-00-00-000Z_s1.jsonl");
        let call = |id: &str, cost: f64| {
            format!(
                "{}\n",
                serde_json::json!({"type": "message", "id": id, "message": {"role": "assistant", "usage": {"input": 10, "output": 5, "cost": {"total": cost}}}})
            )
        };
        fs::write(&main, call("m1", 0.5)).unwrap();
        let mut tree = SpendTree::default();
        assert_eq!(tree.read(&main, 0).unwrap(), (15.0, 0.5, 0));
        let artifacts = dir.join("2026-11-25T00-00-00-000Z_s1");
        fs::create_dir_all(artifacts.join("Scout/local")).unwrap();
        fs::write(artifacts.join("Scout.jsonl"), call("s1", 0.25)).unwrap();
        fs::write(artifacts.join("Scout/Helper.jsonl"), call("h1", 0.125)).unwrap();
        fs::write(artifacts.join("__advisor.jsonl"), call("a1", 0.0625)).unwrap();
        fs::write(artifacts.join("Scout/local/1.log"), "spill").unwrap();
        fs::write(artifacts.join("Scout/local/2.jsonl"), call("x", 9.0)).unwrap();
        assert_eq!(tree.read(&main, 0).unwrap(), (60.0, 0.9375, 3));
        let mut more = fs::OpenOptions::new()
            .append(true)
            .open(artifacts.join("Scout.jsonl"))
            .unwrap();
        std::io::Write::write_all(&mut more, call("s2", 1.0).as_bytes()).unwrap();
        assert_eq!(tree.read(&main, 0).unwrap(), (75.0, 1.9375, 3));
        std::io::Write::write_all(&mut more, call("s2", 2.0).as_bytes()).unwrap();
        assert!(
            tree.read(&main, 0).unwrap_err().contains("Scout.jsonl"),
            "one bad child makes the total unknown"
        );
    }

    /// Slice-3a measurement: the first read of a 10 MiB session file, then an incremental read of
    /// one appended call. Run with `cargo test --release -- --ignored --nocapture spend_read_cost`.
    #[test]
    #[ignore = "measurement"]
    fn spend_read_cost() {
        let dir = crate::sys::fs::tests::scratch("spend-cost");
        let main = dir.join("2026-11-25T00-00-00-000Z_s1.jsonl");
        let text = "x".repeat(1500);
        let mut body = String::new();
        let mut n = 0;
        while body.len() < 10 << 20 {
            n += 1;
            let line = if n % 2 == 0 {
                serde_json::json!({"type": "message", "id": format!("m{n}"), "timestamp": "2026-11-25T00:00:01Z", "message": {"role": "assistant", "content": [{"type": "text", "text": text}], "usage": {"input": 10, "output": 5, "cost": {"total": 0.001}}}})
            } else {
                serde_json::json!({"type": "message", "id": format!("u{n}"), "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
            };
            body.push_str(&line.to_string());
            body.push('\n');
        }
        fs::write(&main, &body).unwrap();
        let mut tree = SpendTree::default();
        let began = std::time::Instant::now();
        tree.read(&main, 0).unwrap();
        let full = began.elapsed();
        let mut more = fs::OpenOptions::new().append(true).open(&main).unwrap();
        let call = serde_json::json!({"type": "message", "id": "last", "message": {"role": "assistant", "usage": {"input": 1, "output": 1, "cost": {"total": 0.0}}}});
        std::io::Write::write_all(&mut more, format!("{call}\n").as_bytes()).unwrap();
        let began = std::time::Instant::now();
        tree.read(&main, 0).unwrap();
        let step = began.elapsed();
        eprintln!(
            "MEASURE spend_read bytes={} entries={n} first={full:?} incremental={step:?}",
            body.len()
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
