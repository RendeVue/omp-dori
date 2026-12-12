//! Read the login through Codex's local app-server. Cataly does not own or refresh the login.

use std::env;
use std::ffi::OsString;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom as _, SystemRandom};
#[cfg(unix)]
use rustix::fs::{Access, access};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::timeout;

use super::account::{Account, AuthStatus, Login, Object};

#[cfg(windows)]
#[path = "broker_windows.rs"]
mod windows;
#[cfg(windows)]
type Child = Box<dyn process_wrap::tokio::ChildWrapper>;

const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(8);
const REAP_DEADLINE: Duration = Duration::from_secs(1);
const FRAME_CAP: usize = 256 * 1024;
const FRAMES_PER_REPLY: usize = 64;
const UNEXPECTED: &str = "Unexpected Codex managed-login response";

pub(super) async fn read_login() -> Result<Login, String> {
    #[cfg(unix)]
    let (command, cwd) = (
        broker_command(|key| env::var_os(key))?,
        PrivateCwd::create()?,
    );
    #[cfg(windows)]
    let (command, cwd, pins) = windows::broker_command(|key| env::var_os(key))?;
    let mut broker = Broker::spawn(command, &cwd.0)?;
    #[cfg(windows)]
    drop(pins);
    #[cfg(unix)]
    let (input, output) = (broker.0.stdin.take(), broker.0.stdout.take());
    #[cfg(windows)]
    let (input, output) = (broker.0.stdin().take(), broker.0.stdout().take());
    let input = input.ok_or("Codex managed-login stdin unavailable")?;
    let output = output.ok_or("Codex managed-login stdout unavailable")?;
    let result = timeout(HANDSHAKE_DEADLINE, read_account(input, output))
        .await
        .unwrap_or(Err("Codex managed login timed out"));
    broker.finish().await?;
    result.map_err(str::to_owned)
}

fn app_server(codex: &Path) -> Command {
    let mut command = Command::new(codex);
    command
        .args([
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "analytics.enabled=false",
        ])
        .env_clear()
        .env("RUST_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

#[cfg(unix)]
fn broker_command(mut env_value: impl FnMut(&str) -> Option<OsString>) -> Result<Command, String> {
    let mut absolute = |key| match env_value(key) {
        Some(value) if Path::new(&value).is_absolute() => Ok(Some(value)),
        Some(_) => Err("Codex managed-login paths must be absolute"),
        None => Ok(None),
    };
    let home = PathBuf::from(absolute("HOME")?.ok_or("Codex voice requires an absolute HOME")?);
    // Use the managed broker's standard paths, not the caller's or project's PATH.
    let paths = [
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/bin"),
    ];
    let codex = paths
        .iter()
        .map(|dir| dir.join("codex"))
        .find(|path| path.is_file() && access(path, Access::EXEC_OK).is_ok())
        .ok_or("Codex CLI is not installed")?;
    let path = env::join_paths(paths).map_err(|_| "Invalid Codex managed-login PATH")?;
    let mut command = app_server(&codex);
    command
        .env("HOME", home)
        .env("PATH", path)
        .process_group(0)
        .kill_on_drop(true);
    for key in ["CODEX_HOME", "TMPDIR", "TEMP", "TMP"] {
        if let Some(value) = absolute(key)? {
            command.env(key, value);
        }
    }
    Ok(command)
}

struct PrivateCwd(PathBuf);

impl PrivateCwd {
    fn create(#[cfg(windows)] local: &Path) -> Result<Self, &'static str> {
        const ERROR: &str = "Could not create private Codex managed-login directory";
        let mut name = [0; 16];
        SystemRandom::new().fill(&mut name).map_err(|_| ERROR)?;
        #[cfg(unix)]
        let base = Path::new("/tmp");
        #[cfg(windows)]
        let base = local.join("CatalyData").join("runtime");
        let dir = base.join(format!("cataly-codex-voice-{}", crate::sys::hex(&name)));
        #[cfg(unix)]
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| ERROR)?;
        #[cfg(windows)]
        {
            crate::sys::fs::ensure_private_dir(&base).map_err(|_| ERROR)?;
            crate::sys::fs::create_private_dir(&dir).map_err(|_| ERROR)?;
        }
        Ok(Self(dir))
    }
}

impl Drop for PrivateCwd {
    fn drop(&mut self) {
        let _ = crate::sys::tree::make_writable_and_remove(&self.0);
    }
}

struct Broker(Child);

impl Broker {
    fn spawn(mut command: Command, cwd: &Path) -> Result<Self, &'static str> {
        command.current_dir(cwd);
        #[cfg(unix)]
        let child = command.spawn();
        #[cfg(windows)]
        let child = {
            use process_wrap::tokio::{CommandWrap, JobObject, KillOnDrop};

            // Assign the suspended child to a kill-on-close job before it can spawn helpers.
            CommandWrap::from(command)
                .wrap(KillOnDrop)
                .wrap(JobObject)
                .spawn()
        };
        child
            .map(Self)
            .map_err(|_| "Could not start Codex managed-login broker")
    }

    #[cfg(unix)]
    fn stop_group(&mut self) -> Result<(), &'static str> {
        let Some(pid) = self.0.id() else {
            return Ok(());
        };
        let group = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or("Invalid Codex broker process ID")?;
        // Signal before reaping: an unreaped leader's PID cannot have been reused. The broker
        // only read account state, so it does not need to stay alive for background work.
        match kill_process_group(group, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(_) => Err("Could not stop Codex managed-login process group"),
        }
    }

    async fn finish(&mut self) -> Result<(), &'static str> {
        #[cfg(unix)]
        self.stop_group()?;
        #[cfg(windows)]
        self.0
            .start_kill()
            .map_err(|_| "Could not stop Codex managed-login job")?;
        timeout(REAP_DEADLINE, self.0.wait())
            .await
            .map_err(|_| "Codex managed-login shutdown timed out")?
            .map_err(|_| "Could not reap Codex managed-login broker")?;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for Broker {
    fn drop(&mut self) {
        // This also runs on cancellation. Tokio's kill-on-drop covers the direct child and the
        // runtime reaps it when this future can no longer wait for it.
        let _ = self.stop_group();
    }
}

async fn read_account(
    input: impl AsyncWrite + Unpin,
    output: impl AsyncRead + Unpin,
) -> Result<Login, &'static str> {
    #[derive(Deserialize)]
    struct Initialized {}

    let mut rpc = Rpc {
        input,
        output: BufReader::new(output),
        frame: Vec::new(),
    };
    rpc.request::<Initialized>(
        1,
        concat!(
            r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"cataly-voice","version":""#,
            env!("CARGO_PKG_VERSION"),
            "\"}}}\n"
        ),
    )
    .await?;
    rpc.send("{\"method\":\"initialized\"}\n").await?;
    let active: Account = rpc
        .request(
            2,
            concat!(
                r#"{"id":2,"method":"account/read","params":{"refreshToken":false}}"#,
                "\n"
            ),
        )
        .await?;
    active.check()?;
    let status: AuthStatus = rpc
        .request(
            3,
            concat!(
                r#"{"id":3,"method":"getAuthStatus","params":{"includeToken":true,"refreshToken":false}}"#,
                "\n"
            ),
        )
        .await?;
    let token = status.into_token()?;
    let confirmed: Account = rpc
        .request(
            4,
            concat!(
                r#"{"id":4,"method":"account/read","params":{"refreshToken":false}}"#,
                "\n"
            ),
        )
        .await?;
    if confirmed != active {
        return Err("The active Codex account changed during voice startup");
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Invalid Codex managed login")?;
    active.login(token, now.as_secs())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    method: String,
    params: Option<Value>,
    #[serde(rename = "jsonrpc", default, deserialize_with = "jsonrpc_v2")]
    _version: (),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<T> {
    id: u64,
    result: Object<T>,
    #[serde(rename = "jsonrpc", default, deserialize_with = "jsonrpc_v2")]
    _version: (),
}

fn jsonrpc_v2<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    if String::deserialize(deserializer)? == "2.0" {
        Ok(())
    } else {
        Err(serde::de::Error::custom("expected JSON-RPC 2.0"))
    }
}

struct Rpc<W, R> {
    input: W,
    output: BufReader<R>,
    frame: Vec<u8>,
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> Rpc<W, R> {
    async fn send(&mut self, wire: &str) -> Result<(), &'static str> {
        self.input
            .write_all(wire.as_bytes())
            .await
            .map_err(|_| "Could not write to Codex managed-login broker")
    }

    async fn line(&mut self) -> Result<(), &'static str> {
        self.frame.clear();
        loop {
            let bytes = self
                .output
                .fill_buf()
                .await
                .map_err(|_| "Could not read Codex managed-login broker")?;
            if bytes.is_empty() {
                return Err("Codex managed-login broker closed its output");
            }
            let newline = bytes.iter().position(|byte| *byte == b'\n');
            let len = newline.unwrap_or(bytes.len());
            if self.frame.len() + len > FRAME_CAP {
                return Err(UNEXPECTED);
            }
            self.frame
                .extend_from_slice(bytes.get(..len).ok_or(UNEXPECTED)?);
            self.output.consume(len + usize::from(newline.is_some()));
            if newline.is_some() {
                return Ok(());
            }
        }
    }

    async fn request<T: DeserializeOwned>(
        &mut self,
        id: u64,
        wire: &str,
    ) -> Result<T, &'static str> {
        self.send(wire).await?;
        for _ in 0..FRAMES_PER_REPLY {
            self.line().await?;
            if let Ok(Object(notification)) =
                serde_json::from_slice::<Object<Notification>>(&self.frame)
            {
                if notification.method.is_empty()
                    || notification
                        .params
                        .is_some_and(|params| !params.is_object() && !params.is_array())
                {
                    return Err(UNEXPECTED);
                }
                continue;
            }
            let Object(reply): Object<Reply<T>> =
                serde_json::from_slice(&self.frame).map_err(|_| UNEXPECTED)?;
            if reply.id == id {
                return Ok(reply.result.0);
            }
            return Err(UNEXPECTED);
        }
        Err(UNEXPECTED)
    }
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "broker_windows_tests.rs"]
mod windows_tests;
