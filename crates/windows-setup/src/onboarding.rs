use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cigar_windows_ipc::{PrivateStorageDirectory, open_owner_only_credential_file};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::CREATE_NO_WINDOW;

const PORTAL: &str = "https://discord.com/developers/applications";
const INVITE: &str = "https://discord.com/oauth2/authorize?";
const PANEL: &str = "https://discord.com/channels/";
const MAX_LINE: u64 = 8 * 1024;
const RECEIPT_MAX: u64 = 64 * 1024;
const BINARY_MAX: u64 = 128 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(50);

pub(super) enum Guide {
    Portal,
    Invite(String),
}

impl Guide {
    pub(super) fn url(&self) -> &str {
        match self {
            Self::Portal => PORTAL,
            Self::Invite(url) => url,
        }
    }
}

pub(super) enum Completion {
    Panel(String),
    Unconfirmed(String),
}

pub(super) enum Event {
    Log(String),
    Model(String),
    Prompt { secret: bool, text: String },
    Guide(Guide),
    Notice(String),
    Completion(Completion),
    Fault(&'static str),
    End(Result<(), String>),
}

enum Request {
    Answer(String),
    Stop,
}

pub(super) struct Session {
    request: Sender<Request>,
    events: Receiver<Event>,
    worker: JoinHandle<()>,
}

impl Session {
    pub(super) fn start(sign_in: bool) -> io::Result<Self> {
        let (request, requests) = mpsc::channel();
        let (events, event_receiver) = mpsc::sync_channel(64);
        let worker = thread::Builder::new().spawn(move || {
            let result = launch(sign_in, &requests, &events);
            let _ = events.send(Event::End(result));
        })?;
        Ok(Self {
            request,
            events: event_receiver,
            worker,
        })
    }

    pub(super) fn receive(&self) -> Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    pub(super) fn answer(&self, answer: String) -> bool {
        self.request.send(Request::Answer(answer)).is_ok()
    }

    pub(super) fn stop(&self) {
        let _ = self.request.send(Request::Stop);
    }

    pub(super) fn stop_and_wait(self) {
        self.stop();
        drop(self.events);
        let _ = self.worker.join();
    }
}

#[derive(Deserialize)]
struct Entrypoints {
    launcher_version: String,
    extension: PathBuf,
}

#[derive(Deserialize)]
struct Receipt {
    version: String,
    target: String,
    binary_sha256: String,
}

struct Runtime {
    root: PrivateStorageDirectory,
    directory: PrivateStorageDirectory,
    binary: File,
    receipt: Receipt,
    _current: File,
}

impl Runtime {
    fn open() -> Result<Self, String> {
        let program = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("Cannot locate Cataly: LOCALAPPDATA is not an absolute path.")?
            .join("Cataly");
        let root = private_directory(&program)?;
        match fs::symlink_metadata(root.path().join("uninstalling")) {
            Ok(_) => return Err("Cataly is being uninstalled.".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot check Cataly's uninstall status: {error}")),
        }
        let marker = private_bytes(root.path(), "cataly-install", 256)?;
        if marker != b"Cataly Windows program folder v1\n" {
            return Err("The Cataly program folder has an invalid installation receipt.".into());
        }
        let entries: Entrypoints = serde_json::from_slice(&private_bytes(
            root.path(),
            "entrypoints.json",
            RECEIPT_MAX,
        )?)
        .map_err(|error| format!("Cataly has an invalid entrypoint receipt: {error}"))?;
        if release_name(entries.launcher_version.as_bytes()).is_none()
            || !entries.extension.is_absolute()
            || entries
                .extension
                .file_name()
                .is_none_or(|name| name != "cataly.ts")
        {
            return Err("Cataly has an invalid entrypoint receipt.".into());
        }
        let mut current = private_file(&root.path().join("current"))?;
        let pointer = bounded_bytes(&mut current, 1024)
            .map_err(|error| format!("Cannot read Cataly's active release pointer: {error}"))?;
        let version =
            release_name(&pointer).ok_or("Cataly's active release pointer is invalid.")?;
        let records = private_directory(&root.path().join("records"))?;
        let bytes = private_bytes(records.path(), &format!("{version}.json"), RECEIPT_MAX)?;
        let receipt: Receipt = serde_json::from_slice(&bytes)
            .map_err(|error| format!("Cataly has an invalid release receipt: {error}"))?;
        if receipt.version != version
            || receipt.target != "windows-x64"
            || receipt.binary_sha256.len() != 64
            || !receipt.binary_sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Cataly has an invalid release receipt.".into());
        }
        let directory = private_directory(&root.path().join("versions").join(version))?;
        let binary = private_file(&directory.path().join("cataly.exe"))?;
        Ok(Self {
            root,
            directory,
            binary,
            receipt,
            _current: current,
        })
    }

    fn spawn(mut self, sign_in: bool) -> Result<Child, String> {
        let executable = self.directory.path().join("cataly.exe");
        let mut hash = Sha256::new();
        let mut input = (&mut self.binary).take(BINARY_MAX + 1);
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let count = input
                .read(&mut buffer)
                .map_err(|error| format!("Cannot verify the installed Cataly: {error}"))?;
            if count == 0 {
                break;
            }
            hash.update(buffer.get(..count).unwrap_or_default());
        }
        let hash = hash.finalize();
        let (expected, _) = self.receipt.binary_sha256.as_bytes().as_chunks::<2>();
        if input.limit() == 0
            || !hash.iter().zip(expected).all(|(actual, hex)| {
                std::str::from_utf8(hex)
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                    == Some(*actual)
            })
        {
            return Err(
                "The installed Cataly does not match its release receipt. Use Install / Update to repair it."
                    .into(),
            );
        }

        // The stable bin facade can be from a release that does not hide its child console.
        // Keep the private release pointer, the executable and its parents pinned through spawn.
        let mut command = Command::new(&executable);
        command
            .arg("--internal-windows-onboarding")
            .env("CATALY_SETUP_MODEL_LIST", "1")
            .current_dir(self.root.path())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if sign_in {
            command.arg("--start-at-sign-in");
        }
        command.spawn().map_err(|error| {
            format!(
                "Cannot open the installed Cataly at {}: {error}.",
                executable.display()
            )
        })
    }
}

fn private_directory(path: &Path) -> Result<PrivateStorageDirectory, String> {
    PrivateStorageDirectory::open(path, false).map_err(|error| {
        format!(
            "Cannot trust Cataly's program folder {}: {error}.",
            path.display()
        )
    })
}

fn private_file(path: &Path) -> Result<File, String> {
    open_owner_only_credential_file(path).map_err(|error| {
        format!(
            "Cannot open a private Cataly file at {}: {error}.",
            path.display()
        )
    })
}

fn private_bytes(directory: &Path, name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut file = private_file(&directory.join(name))?;
    bounded_bytes(&mut file, limit).map_err(|error| format!("Cannot read Cataly's {name}: {error}"))
}

fn bounded_bytes(file: &mut File, limit: u64) -> io::Result<Vec<u8>> {
    let mut input = file.take(limit + 1);
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    if input.limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is too large",
        ));
    }
    Ok(bytes)
}

/// Keep the exact release spelling written by the installed CLI; Windows path aliases
/// such as trailing dots are not valid version-directory names.
fn release_name(bytes: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(bytes).ok()?;
    let text = name.strip_prefix('v').unwrap_or(name);
    let core = if let Some((core, pre)) = text.split_once('-') {
        if pre.is_empty()
            || pre.len() > 32
            || pre.ends_with('.')
            || !pre.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        {
            return None;
        }
        core
    } else {
        text
    };
    let mut parts = core.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then_some(name)
}

pub(super) fn installed() -> bool {
    // The interactive startup only checks the layout; hash on the worker immediately before launch.
    Runtime::open().is_ok()
}

fn launch(
    sign_in: bool,
    requests: &Receiver<Request>,
    events: &SyncSender<Event>,
) -> Result<(), String> {
    let mut child = Runtime::open()?.spawn(sign_in)?;
    supervise(&mut child, requests, events)
}

fn supervise(
    child: &mut Child,
    requests: &Receiver<Request>,
    events: &SyncSender<Event>,
) -> Result<(), String> {
    let mut stdin = Some(child.stdin.take().ok_or("Cataly input is unavailable.")?);
    let stdout = child.stdout.take().ok_or("Cataly output is unavailable.")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Cataly errors are unavailable.")?;
    let read_progress = thread::Builder::new()
        .spawn({
            let events = events.clone();
            move || pump(stdout, true, &events)
        })
        .map_err(|err| format!("Cannot read Cataly's setup progress: {err}"))?;
    let read_errors = thread::Builder::new()
        .spawn({
            let events = events.clone();
            move || pump(stderr, false, &events)
        })
        .map_err(|err| format!("Cannot read Cataly's errors: {err}"))?;

    let mut status = None;
    let mut write_error = None;
    let mut requests = Some(requests);
    loop {
        if status.is_none() {
            status = child
                .try_wait()
                .map_err(|err| format!("Cannot get Cataly's setup result: {err}"))?;
        }
        if let Some(status) = status
            && read_progress.is_finished()
            && read_errors.is_finished()
        {
            read_progress
                .join()
                .map_err(|_| "The setup progress reader stopped unexpectedly.")?;
            read_errors
                .join()
                .map_err(|_| "The setup error reader stopped unexpectedly.")?;
            return if let Some(error) = write_error {
                Err(error)
            } else if status.success() {
                Ok(())
            } else if status.code() == Some(2) {
                Err(
                    "This installed version does not support Discord setup in this window. Choose Install / Update, then try again."
                        .into(),
                )
            } else {
                Err(format!("Cataly stopped with {status}."))
            };
        }
        let Some(receiver) = requests else {
            thread::sleep(POLL);
            continue;
        };
        match receiver.recv_timeout(POLL) {
            Ok(Request::Answer(answer)) => {
                // Never pass credentials in process arguments, environment, or logs.
                if let Some(input) = &mut stdin
                    && let Err(err) = input
                        .write_all(answer.as_bytes())
                        .and_then(|()| input.write_all(b"\n"))
                        .and_then(|()| input.flush())
                {
                    stdin = None;
                    write_error = Some(format!("Cannot send the answer to Cataly: {err}"));
                }
            }
            Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => {
                // Close the input so the CLI can stop at a prompt without interrupting a save.
                // Continue draining both outputs and wait for the CLI itself.
                stdin = None;
                requests = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn pump(input: impl Read, protocol: bool, events: &SyncSender<Event>) {
    if let Err(err) = read_lines(input, protocol, events) {
        let _ = events.send(Event::Log(format!("Cannot read Cataly's output: {err}")));
        let _ = events.send(Event::Fault("Cataly's setup output could not be read."));
    }
}

fn read_lines(input: impl Read, protocol: bool, events: &SyncSender<Event>) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut protocol_failed = false;
    loop {
        line.clear();
        let count = (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        let record = protocol && line.first() == Some(&0x1e);
        let oversized = count as u64 > MAX_LINE;
        if oversized && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
        if record && protocol_failed {
            continue;
        }
        let event = if oversized {
            if record {
                Event::Fault("Cataly returned an oversized setup record.")
            } else {
                Event::Log("[A long line of Cataly output was omitted.]".into())
            }
        } else if record {
            std::str::from_utf8(&line).map_or(
                Event::Fault("Cataly returned an invalid setup record."),
                |line| parse_record(line.trim_end_matches(['\r', '\n'])),
            )
        } else {
            Event::Log(
                String::from_utf8_lossy(&line)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned(),
            )
        };
        protocol_failed |= matches!(event, Event::Fault(_));
        if events.send(event).is_err() {
            return Ok(());
        }
    }
}

fn parse_record(line: &str) -> Event {
    if let Some((kind, text)) = line
        .strip_prefix('\x1e')
        .and_then(|line| line.split_once(' '))
    {
        match kind {
            "M" if text.contains('/')
                && !text.chars().any(|c| c.is_control() || c.is_whitespace()) =>
            {
                return Event::Model(text.to_owned());
            }
            "P" | "S" => {
                return Event::Prompt {
                    secret: kind == "S",
                    text: text.to_owned(),
                };
            }
            "L" if text == PORTAL => return Event::Guide(Guide::Portal),
            "L" if invite_url(text) => return Event::Guide(Guide::Invite(text.to_owned())),
            "N" if !text.trim().is_empty() => return Event::Notice(text.to_owned()),
            "D" if panel_url(text) => {
                return Event::Completion(Completion::Panel(text.to_owned()));
            }
            "W" if !text.trim().is_empty() => {
                return Event::Completion(Completion::Unconfirmed(text.to_owned()));
            }
            _ => {}
        }
    }
    Event::Fault(
        "Cataly returned an invalid setup record. Close Setup and try the installer again.",
    )
}

fn invite_url(url: &str) -> bool {
    url.strip_prefix(INVITE).is_some_and(|query| {
        !query.is_empty()
            && query.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'&' | b'=' | b'_' | b'-')
            })
    })
}

fn panel_url(url: &str) -> bool {
    url.strip_prefix(PANEL).is_some_and(|path| {
        let mut parts = path.split('/');
        let id = |p: &str| !p.is_empty() && p.bytes().all(|byte| byte.is_ascii_digit());
        parts.next().is_some_and(id)
            && parts.next().is_some_and(id)
            && parts.next().is_none_or(id)
            && parts.next().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_release_is_an_exact_single_windows_component() {
        for name in ["1.2.3", "v1.02.999999999", "0.2.16-rc.1"] {
            assert_eq!(release_name(name.as_bytes()), Some(name));
        }
        for name in [
            "",
            ".",
            "..",
            "../1.2.3",
            r"..\1.2.3",
            r"1.2.3\cataly.exe",
            "1.2.3:stream",
            "1.2.3-rc.",
            "1.2.3-",
            "1.2.3\n",
            "1.2.3 ",
            "1.2.3.4",
            "1.2.1000000000",
            "1.2.3-é",
            "1.2.3\0",
        ] {
            assert_eq!(release_name(name.as_bytes()), None, "{name:?}");
        }
        assert_eq!(release_name(b"1.2.3-\xff"), None);
    }

    #[test]
    fn only_explicit_model_records_populate_choices() {
        assert!(matches!(
            parse_record("\x1eM provider/model"),
            Event::Model(model) if model == "provider/model"
        ));
        assert!(matches!(parse_record("\x1eM invalid"), Event::Fault(_)));
        assert!(matches!(parse_record("\x1eM a/b\tc"), Event::Fault(_)));
    }

    #[test]
    fn a_notice_is_plain_text_even_if_it_contains_a_url() {
        let text = "See https://discord.com/channels/123/456 to check permissions.";
        assert!(matches!(
            parse_record(&format!("\x1eN {text}")),
            Event::Notice(notice) if notice == text
        ));
        assert!(matches!(parse_record("\x1eN  "), Event::Fault(_)));
    }

    #[test]
    fn only_control_records_can_make_an_approved_link_clickable() -> io::Result<()> {
        let invite = "https://discord.com/oauth2/authorize?client_id=123&scope=bot&permissions=42";
        let output = format!("Visit {PORTAL}.\r\n\x1eL {PORTAL}\r\n\x1eL {invite}\n");
        let (sender, receiver) = mpsc::sync_channel(3);
        read_lines(output.as_bytes(), true, &sender)?;
        assert!(matches!(receiver.try_recv(), Ok(Event::Log(_))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Guide(Guide::Portal))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Guide(Guide::Invite(url))) if url == invite
        ));
        for url in [
            "https://discord.com.evil.test/oauth2/authorize?scope=bot",
            "https://discord.com/developers/applications-other",
            "https://discord.com/oauth2/authorize/extra?scope=bot",
            "https://discord.com/oauth2/authorize?next=https://evil.test",
        ] {
            assert!(matches!(
                parse_record(&format!("\x1eL {url}")),
                Event::Fault(_)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_confirmed_panel_requires_the_discord_https_host_and_numeric_ids() {
        assert!(matches!(
            parse_record("\x1eD https://discord.com/channels/123/456/789"),
            Event::Completion(Completion::Panel(_))
        ));
        for url in [
            "http://discord.com/channels/123/456",
            "https://discord.com@evil.test/channels/123/456",
            "https://discord.com/channels/123/456?x=y",
            "https://discord.com/channels/123/456/",
            "https://discord.com/channels/123/456/789/012",
        ] {
            assert!(matches!(
                parse_record(&format!("\x1eD {url}")),
                Event::Fault(_)
            ));
        }
    }
}
