//! Worker mode (design 2.2, 2.4, 2.5): `cataly worker serve --hub <id>`, started by the worker's sshd
//! as the forced command of one hub's key. It speaks the worker protocol on channel 0 of the stream
//! on its stdin and stdout, runs bounded commands and OMP children for the hub, moves bytes of files
//! under its root, and carries every connection to its bridge socket as a channel to the hub. Each
//! OMP child belongs to the hub's attempt token: recorded under the root before it starts, its exit
//! recorded once reaped and then acknowledged on its channel, and answered for by `attempts` after a
//! reconnect. When the stream ends (end of input, a write error, 45 s of silence) or a newer `serve`
//! takes over, it closes and reaps its OMP children before exiting. Unix follows HOST-20 (end
//! input, 15 s, TERM, 5 s, KILL); Windows closes input, then terminates its owned job if needed.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::attempt::{self, AttemptState, Attempts, Report};
use super::mux::{Mux, Timing};
use super::workspace;
use super::{FILE_MAX, Hello, LINE_MAX, MARKER, PROTOCOL, Probed, WorkspaceIdentity, method};
use crate::host::lead::Lease;
use crate::omp::superkit;
use crate::proto::{self, Line, Response, code};
use crate::sys::backoff::Backoff;
use crate::sys::command::{self, KILL_GRACE, Output, Spec};
use crate::sys::paths::Paths;

/// After end of input before TERM (HOST-20).
const CLOSE_WAIT: Duration = Duration::from_secs(15);
/// An older `serve` for the same hub gets this long to end after TERM (design 2.4).
const TAKEOVER: Duration = Duration::from_secs(30);
/// OMP child stderr kept per spawn.
const STDERR_CAP: u64 = 1024 * 1024;
/// Largest captured output of one `exec`.
const EXEC_CAP: u64 = 4 * 1024 * 1024;
/// Longest `exec`.
const EXEC_MAX: Duration = Duration::from_hours(2);
/// File access bound (design 2.2).
const FILE_TIMEOUT: Duration = Duration::from_secs(10);
/// The managed package must finish verifying before it can be returned for a launch.
const SUPERKIT_TIMEOUT: Duration = Duration::from_secs(20);
/// Children of one hub connection at once.
const CHILDREN_MAX: usize = 16;
/// `attempts` answers within this time; a token not checked by then is unknown.
const ATTEMPTS_BOUND: Duration = Duration::from_secs(10);
/// The lease check after an attempt's OMP ended.
const LEASE_BOUND: Duration = Duration::from_secs(5);

enum WorkspaceSupport {
    #[cfg(unix)]
    Descriptor(workspace::Image),
    #[cfg(windows)]
    Pinned(Result<(), String>),
}

impl WorkspaceSupport {
    fn capture(root: &Path) -> Self {
        #[cfg(unix)]
        {
            let _ = root;
            let image = workspace::Image::capture();
            if let Some(error) = image.capture_error() {
                crate::log::warn(
                    "worker workspace executable unavailable",
                    &[("error", &error)],
                );
            }
            Self::Descriptor(image)
        }
        #[cfg(windows)]
        Self::Pinned(workspace::check_support(root))
    }

    fn available(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Descriptor(image) => image.capture_error().is_none(),
            #[cfg(windows)]
            Self::Pinned(result) => result.is_ok(),
        }
    }
}

/// `<config>/worker.toml`, written by `worker init`: where the worker's OMP is and the `PATH` its
/// commands get (sshd starts the forced command with a short default `PATH`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct WorkerFile {
    pub(crate) omp: Option<String>,
    pub(crate) path: Option<String>,
}

impl WorkerFile {
    pub(crate) fn path(paths: &Paths) -> PathBuf {
        paths
            .config_file
            .parent()
            .map_or_else(|| PathBuf::from("worker.toml"), |d| d.join("worker.toml"))
    }

    pub(crate) fn load(paths: &Paths) -> Result<Self, String> {
        let path = Self::path(paths);
        match crate::sys::fs::read_private(&path, 64 * 1024) {
            Ok(None) => Ok(Self::default()),
            Ok(Some(bytes)) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not UTF-8", path.display()))?;
                toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// The file's text.
    pub(crate) fn render(&self) -> String {
        let mut out = String::from("# Written by `cataly worker init`.\n");
        if let Some(omp) = &self.omp {
            let _ = writeln!(out, "omp = {}", crate::config::file::toml_string(omp));
        }
        if let Some(path) = &self.path {
            let _ = writeln!(out, "path = {}", crate::config::file::toml_string(path));
        }
        out
    }
}

/// `<state>/worker/<hub>`: the root of everything this hub's lanes keep on the worker.
pub(crate) fn root(paths: &Paths, hub: &str) -> PathBuf {
    paths.state_dir.join("worker").join(hub)
}

/// The bridge endpoint of this hub's sessions. On Windows this logical path names a private pipe.
pub(crate) fn socket(paths: &Paths, hub: &str) -> PathBuf {
    paths.runtime_dir.join(format!("worker-{hub}.sock"))
}

/// `cataly worker serve --hub <id>`; returns the exit status.
pub(crate) fn run(hub: &str, paths: &Paths) -> u8 {
    let refuse = |m: &str| {
        crate::cli::out::error_line(&format!("cataly worker serve: {m}"));
        crate::cli::exit::FAILED
    };
    if std::io::stdin().is_terminal() {
        return refuse(
            "worker mode runs only as the forced command of a hub's key; to enrol this machine run \
             `cataly worker init`",
        );
    }
    if std::env::var("SSH_ORIGINAL_COMMAND").as_deref() != Ok(MARKER) {
        return refuse("this key runs only Cataly worker mode for its hub");
    }
    if !super::enrol::hub_id_ok(hub) {
        return refuse("--hub takes the six-digit hub ID of the key's line");
    }
    let file = match WorkerFile::load(paths) {
        Ok(f) => f,
        Err(e) => return refuse(&e),
    };
    let root = root(paths, hub);
    for dir in [
        &paths.state_dir,
        &paths.state_dir.join("worker"),
        &root,
        &root.join("logs"),
        &paths.runtime_dir,
    ] {
        if let Err(e) = crate::sys::fs::ensure_private_dir(dir) {
            return refuse(&e.to_string());
        }
    }
    // Give OMP canonical session paths from the first launch, as exact reopen requires.
    #[cfg(unix)]
    let canonical_root = root.canonicalize();
    #[cfg(windows)]
    let canonical_root = crate::sys::fs::canonical_private_directory(&root);
    let root = match canonical_root {
        Ok(root) => root,
        Err(e) => return refuse(&format!("worker root: {e}")),
    };
    let attempts = Attempts::new(&root);
    if let Err(e) = crate::sys::fs::ensure_private_dir(attempts.dir()) {
        return refuse(&e.to_string());
    }
    // An unavailable optional module does not stop ordinary sessions on this worker.
    let _ = crate::omp::extension::prepare_worker_memory_module(&root);
    crate::log::set_level(crate::log::Level::Warn);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_name("cataly-worker")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return refuse(&format!("runtime: {e}")),
    };
    let worker = Worker {
        hub: hub.to_string(),
        root,
        socket: socket(paths, hub),
        omp: file.omp.unwrap_or_else(|| "omp".into()),
        path: file.path,
        attempts,
        children: Mutex::new(HashMap::new()),
        #[cfg(windows)]
        bridge_exe: match std::env::current_exe() {
            Ok(path) => path,
            Err(e) => return refuse(&format!("finding the worker bridge executable: {e}")),
        },
    };
    let code = runtime.block_on(async move {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        serve(
            Arc::new(worker),
            stdin,
            stdout,
            Timing::STANDARD,
            shutdown_signal(),
        )
        .await
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    code
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(_) => std::future::pending::<()>().await,
    }
}

#[cfg(windows)]
async fn shutdown_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// One hub connection's worker.
pub(crate) struct Worker {
    pub(crate) hub: String,
    pub(crate) root: PathBuf,
    pub(crate) socket: PathBuf,
    /// The OMP program `spawn` and `exec` run for `omp`.
    pub(crate) omp: String,
    /// The `PATH` commands get, when `worker init` captured one.
    pub(crate) path: Option<String>,
    /// The hub's attempt records under the root.
    pub(crate) attempts: Attempts,
    /// Spawned children by channel.
    pub(crate) children: Mutex<HashMap<u32, Child>>,
    /// A local, absolute bridge helper, never supplied by the hub.
    #[cfg(windows)]
    pub(crate) bridge_exe: PathBuf,
}

/// A spawned OMP: its PID, Windows job authority, and its attempt token.
pub(crate) struct Child {
    pid: Option<u32>,
    attempt: String,
    #[cfg(windows)]
    input: tokio::task::AbortHandle,
    #[cfg(windows)]
    kill: command::KillHandle,
}

impl Worker {
    fn children(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Child>> {
        self.children.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The PID of attempt `token`'s OMP while this connection still runs it.
    fn live(&self, token: &str) -> Option<u32> {
        self.children()
            .values()
            .find(|c| c.attempt == token)
            .and_then(|c| c.pid)
    }

    /// The program for `argv[0]`: `omp` is the configured OMP.
    fn program(&self, argv: &[String]) -> Vec<String> {
        let mut argv = argv.to_vec();
        if let Some(first) = argv.first_mut()
            && first == "omp"
        {
            first.clone_from(&self.omp);
        }
        argv
    }

    /// The environment of a command: the captured `PATH`, then the hub's variables, with the bridge
    /// socket always this connection's.
    fn env(&self, extra: &HashMap<String, String>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .path
            .iter()
            .map(|p| ("PATH".to_string(), p.clone()))
            .collect();
        env.extend(
            extra
                .iter()
                .filter(|(k, _)| {
                    #[cfg(unix)]
                    let reserved = k.as_str() == "CATALY_SOCKET";
                    #[cfg(windows)]
                    let reserved = k.eq_ignore_ascii_case("CATALY_SOCKET")
                        || k.eq_ignore_ascii_case("CATALY_BRIDGE_EXE");
                    !reserved
                })
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        env.push(("CATALY_SOCKET".into(), self.socket.display().to_string()));
        #[cfg(windows)]
        env.push((
            "CATALY_BRIDGE_EXE".into(),
            self.bridge_exe.display().to_string(),
        ));
        env
    }

    /// A path under the root: relative paths are taken from it; `..` and anything that leaves the
    /// root through a link are refused.
    fn confine(&self, path: &str) -> Result<PathBuf, String> {
        let p = Path::new(path);
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{path}: '..' is not allowed"));
        }
        #[cfg(windows)]
        if !p.is_absolute()
            && (p.has_root() || matches!(p.components().next(), Some(Component::Prefix(_))))
        {
            return Err(format!(
                "{path}: not an absolute path or a plain relative path"
            ));
        }
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        };
        #[cfg(windows)]
        let full = crate::sys::fs::windows_local_path(&full).map_err(|e| format!("{path}: {e}"))?;
        let root = std::fs::canonicalize(&self.root).map_err(|e| format!("worker root: {e}"))?;
        // The nearest existing ancestor must resolve inside the root.
        let mut probe = full.as_path();
        let real = loop {
            match std::fs::canonicalize(probe) {
                Ok(real) => break real,
                Err(_) => match probe.parent() {
                    Some(parent) => probe = parent,
                    None => return Err(format!("{path} is outside the worker root")),
                },
            }
        };
        if !real.starts_with(&root) {
            return Err(format!("{path} is outside the worker root"));
        }
        Ok(full)
    }
}

/// Serves one hub connection until the stream ends or `stop` completes.
pub(crate) async fn serve<R, W, S>(
    worker: Arc<Worker>,
    read: R,
    write: W,
    timing: Timing,
    stop: S,
) -> u8
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    S: Future<Output = ()>,
{
    let workspace = Arc::new(WorkspaceSupport::capture(&worker.root));
    let _lock = match take_lock(&worker.root).await {
        Ok(lock) => lock,
        Err(e) => {
            crate::cli::out::error_line(&format!("cataly worker serve: {e}"));
            return crate::cli::exit::FAILED;
        }
    };
    #[cfg(windows)]
    let stop = {
        let listener = match bind_bridge(&takeover_path(&worker.root)) {
            Ok(listener) => listener,
            Err(e) => {
                crate::cli::out::error_line(&format!("cataly worker serve takeover: {e}"));
                return crate::cli::exit::FAILED;
            }
        };
        async move {
            tokio::select! {
                () = stop => {}
                () = wait_for_takeover(listener) => {}
            }
        }
    };
    let listener = match bind_bridge(&worker.socket) {
        Ok(l) => Some(l),
        Err(e) => {
            crate::log::warn("worker bridge socket", &[("error", &e)]);
            #[cfg(windows)]
            return crate::cli::exit::FAILED;
            #[cfg(unix)]
            None
        }
    };
    let (mux, control, _accepted) = Mux::start(read, write, timing);
    let bridge = listener.map(|listener| {
        let mux = mux.clone();
        tokio::spawn(async move { bridges(mux, || accept_bridge(&listener)).await })
    });
    let (mut requests, replies) = dispatch(&worker, &workspace, &mux, control, stop).await;
    mux.close();
    let deadline = tokio::time::Instant::now() + CLOSE_WAIT + KILL_GRACE + Duration::from_secs(5);
    if let Some(task) = bridge {
        let _ = task.await;
        #[cfg(unix)]
        let _ = std::fs::remove_file(&worker.socket);
    }
    replies.abort();
    // Drain requests still recording or starting a child before waiting on registered children.
    // An exec receives the mux close as cancellation rather than extending the serve lifetime.
    if tokio::time::timeout_at(deadline, async {
        while requests.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        requests.shutdown().await;
    }
    while !worker.children().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    crate::cli::exit::OK
}

/// Dispatch control requests until input, the mux or the platform shutdown source ends.
async fn dispatch(
    worker: &Arc<Worker>,
    workspace: &Arc<WorkspaceSupport>,
    mux: &Mux,
    control: tokio::io::DuplexStream,
    stop: impl Future<Output = ()>,
) -> (JoinSet<()>, tokio::task::JoinHandle<()>) {
    let (read, mut write) = tokio::io::split(control);
    let (tx, mut rx) = mpsc::channel::<Response>(64);
    let replies = tokio::spawn(async move {
        while let Some(reply) = rx.recv().await {
            let line = reply.to_line();
            if write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let mut reader = BufReader::new(read);
    let mut stop = std::pin::pin!(stop);
    let mut requests = JoinSet::new();
    loop {
        let line = tokio::select! {
            l = proto::read_line(&mut reader, LINE_MAX) => l,
            () = mux.closed() => break,
            () = &mut stop => break,
        };
        let line = match line {
            Line::Text(l) => l,
            Line::TooLong => {
                let _ = tx
                    .send(Response::err(0, code::BAD_REQUEST, "request line too long"))
                    .await;
                break;
            }
            Line::Closed => break,
        };
        let request = match proto::decode(&line) {
            Ok(r) => r,
            Err(reply) => {
                let _ = tx.send(*reply).await;
                continue;
            }
        };
        let (worker, workspace, mux, tx) = (
            Arc::clone(worker),
            Arc::clone(workspace),
            mux.clone(),
            tx.clone(),
        );
        while requests.try_join_next().is_some() {}
        requests.spawn(async move {
            let id = request.id;
            let reply =
                match handle(&worker, &workspace, &mux, &request.method, request.params).await {
                    Ok(value) => Response::ok(id, value),
                    Err(message) => Response::err(id, code::REFUSED, message),
                };
            let _ = tx.send(reply).await;
        });
    }
    (requests, replies)
}

/// Takes `serve.lock`; an older `serve` of the same hub that still holds it (a half-open
/// connection) is asked to shut down and gets up to 30 s to end (design 2.4).
async fn take_lock(root: &Path) -> Result<crate::sys::lock::HubLock, String> {
    use crate::sys::lock::{LockOutcome, acquire};
    let path = root.join("serve.lock");
    let deadline = tokio::time::Instant::now() + TAKEOVER;
    let mut signalled = false;
    loop {
        match acquire(&path).map_err(|e| e.to_string())? {
            LockOutcome::Acquired(lock) => return Ok(lock),
            LockOutcome::Held { pid } => {
                if !signalled {
                    #[cfg(unix)]
                    {
                        signalled = true;
                        if let Some(p) = pid
                            .and_then(|p| i32::try_from(p).ok())
                            .and_then(rustix::process::Pid::from_raw)
                        {
                            let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
                        }
                    }
                    #[cfg(windows)]
                    {
                        // Never signal a PID from a lock file. Only this worker root's
                        // same-owner takeover pipe can ask its current holder to drain.
                        let _ = pid;
                        signalled = matches!(
                            tokio::time::timeout_at(deadline, request_takeover(root),).await,
                            Ok(Ok(()))
                        );
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("an older worker serve for this hub still runs".into());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

#[cfg(windows)]
fn takeover_path(root: &Path) -> PathBuf {
    root.join("serve.stop")
}

#[cfg(windows)]
const TAKEOVER_REQUEST: &[u8; 22] = b"cataly-worker-stop-v1\n";

#[cfg(windows)]
async fn request_takeover(root: &Path) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt as _;

    let mut stream = crate::sys::pipe::connect(&takeover_path(root)).await?;
    stream.write_all(TAKEOVER_REQUEST).await?;
    if stream.read_u8().await? == b'\n' {
        Ok(())
    } else {
        Err(std::io::Error::other(
            "the worker did not acknowledge takeover",
        ))
    }
}

#[cfg(windows)]
async fn wait_for_takeover(listener: BridgeListener) {
    use tokio::io::AsyncReadExt as _;

    loop {
        match accept_bridge(&listener).await {
            Ok(mut stream) if bridge_peer(&stream) => {
                let matched = tokio::time::timeout(Duration::from_secs(1), async {
                    let mut request = [0; TAKEOVER_REQUEST.len()];
                    stream.read_exact(&mut request).await.is_ok() && &request == TAKEOVER_REQUEST
                })
                .await
                .unwrap_or(false);
                if matched {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), stream.write_all(b"\n")).await;
                    return;
                }
            }
            Ok(_) => {}
            Err(e) if transient_accept(&e) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(e) => {
                crate::log::warn("worker takeover pipe failed", &[("error", &e)]);
                return;
            }
        }
    }
}

#[cfg(unix)]
type BridgeListener = tokio::net::UnixListener;
#[cfg(unix)]
type BridgeStream = tokio::net::UnixStream;
#[cfg(windows)]
type BridgeListener = crate::sys::pipe::Listener;
#[cfg(windows)]
type BridgeStream = crate::sys::pipe::Stream;

#[cfg(unix)]
fn bind_bridge(path: &Path) -> Result<BridgeListener, String> {
    crate::hub::socket::bind(path).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn bind_bridge(path: &Path) -> Result<BridgeListener, String> {
    crate::sys::pipe::bind(path).map_err(|e| e.to_string())
}

#[cfg(unix)]
async fn accept_bridge(listener: &BridgeListener) -> std::io::Result<BridgeStream> {
    listener.accept().await.map(|(stream, _)| stream)
}

#[cfg(windows)]
async fn accept_bridge(listener: &BridgeListener) -> std::io::Result<BridgeStream> {
    listener.accept().await
}

#[cfg(unix)]
fn bridge_peer(stream: &BridgeStream) -> bool {
    crate::sys::peer::check_peer(stream, crate::sys::own_uid()).is_ok()
}

#[cfg(windows)]
fn bridge_peer(stream: &BridgeStream) -> bool {
    crate::sys::peer::check_peer(stream).is_ok()
}

fn transient_accept(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;

    if matches!(
        e.kind(),
        ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        use rustix::io::Errno;
        matches!(
            Errno::from_io_error(e),
            Some(Errno::MFILE | Errno::NFILE | Errno::NOBUFS | Errno::NOMEM)
        )
    }
    #[cfg(windows)]
    {
        const ERROR_TOO_MANY_OPEN_FILES: i32 = 4;
        const ERROR_NOT_ENOUGH_MEMORY: i32 = 8;
        const ERROR_OUTOFMEMORY: i32 = 14;
        e.kind() == ErrorKind::BrokenPipe
            || matches!(
                e.raw_os_error(),
                Some(ERROR_TOO_MANY_OPEN_FILES | ERROR_NOT_ENOUGH_MEMORY | ERROR_OUTOFMEMORY)
            )
    }
}

/// Carries each connection to the bridge socket as a channel to the hub. The hub decides what each
/// may do; this side only checks that the peer is this user. A permanent accept failure closes
/// the mux so the hub can reconnect.
async fn bridges<F>(mux: Mux, mut accept: impl FnMut() -> F)
where
    F: Future<Output = std::io::Result<BridgeStream>>,
{
    let mut connections = JoinSet::new();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    loop {
        let next = tokio::select! {
            () = mux.closed() => break,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = accept() => accepted,
        };
        let mut stream = match next {
            Ok(accepted) => {
                backoff.reset();
                accepted
            }
            Err(e) => {
                if !transient_accept(&e) {
                    crate::log::warn("worker bridge accept failed", &[("error", &e)]);
                    mux.close();
                    break;
                }
                let wait = backoff.next_delay();
                crate::log::warn(
                    "worker bridge accept delayed",
                    &[("error", &e), ("retry_s", &wait.as_secs())],
                );
                tokio::select! {
                    () = mux.closed() => break,
                    () = tokio::time::sleep(wait) => {}
                }
                continue;
            }
        };
        if !bridge_peer(&stream) {
            continue;
        }
        let header = json!({ "kind": "bridge" });
        let opened = tokio::select! {
            () = mux.closed() => break,
            opened = mux.open(&header) => opened,
        };
        let Ok((_, mut channel)) = opened else {
            break;
        };
        connections.spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut channel).await;
        });
    }
    connections.shutdown().await;
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExecParams {
    argv: Vec<String>,
    cwd: Option<String>,
    env: HashMap<String, String>,
    workspace: Option<WorkspaceIdentity>,
    timeout_ms: u64,
    cap: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SpawnParams {
    argv: Vec<String>,
    cwd: Option<String>,
    env: HashMap<String, String>,
    workspace: Option<WorkspaceIdentity>,
    /// The hub's attempt token (protocol 2), recorded before the process exists.
    attempt: String,
    /// The OMP session the start is to bind, for the lease check once it ended.
    session: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AttemptsParams {
    attempts: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileParams {
    path: String,
    data: Option<String>,
    max: Option<u64>,
    cwd: Option<String>,
    workspace: Option<WorkspaceIdentity>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuperkitParams {
    id: String,
    tag: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SignalParams {
    channel: u32,
    signal: String,
}

fn parse<T: serde::de::DeserializeOwned + Default>(params: Value) -> Result<T, String> {
    if params.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(params).map_err(|e| format!("bad parameters: {e}"))
}

async fn blocking_file<T: Send + 'static>(
    timeout_error: &str,
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::time::timeout(FILE_TIMEOUT, tokio::task::spawn_blocking(operation))
        .await
        .map_err(|_| timeout_error.to_string())?
        .map_err(|e| e.to_string())?
}

async fn handle(
    worker: &Arc<Worker>,
    workspace: &WorkspaceSupport,
    mux: &Mux,
    name: &str,
    params: Value,
) -> Result<Value, String> {
    match name {
        method::HELLO => {
            Ok(serde_json::to_value(hello(worker, workspace).await).unwrap_or_default())
        }
        method::STATUS => status(worker).await,
        method::EXEC => exec(worker, workspace, mux, parse(params)?).await,
        method::SPAWN => spawn(worker, workspace, mux, parse(params)?).await,
        method::SUPERKIT_PREPARE => {
            let params =
                serde_json::from_value(params).map_err(|e| format!("bad parameters: {e}"))?;
            prepare_superkit(worker, params).await
        }
        method::SIGNAL => signal(worker, &parse(params)?),
        method::ATTEMPTS => attempts(worker, parse(params)?).await,
        method::FORGET_ATTEMPTS => {
            let p: AttemptsParams = parse(params)?;
            if p.attempts.len() > attempt::QUERY_MAX {
                return Err("too many attempt tokens".into());
            }
            for token in p.attempts {
                if worker.live(&token).is_some() {
                    return Err("attempt is still running; kept".into());
                }
                worker.attempts.forget(&token).await?;
            }
            Ok(json!({}))
        }
        method::READ | method::STAT | method::WRITE => {
            let p: FileParams = parse(params)?;
            let (worker, name) = (Arc::clone(worker), name.to_string());
            blocking_file("the file operation took longer than 10 s", move || {
                file(&worker, &name, &p)
            })
            .await
        }
        #[cfg(windows)]
        method::MKDIR_SESSION => {
            let p: FileParams = parse(params)?;
            let worker = Arc::clone(worker);
            blocking_file(
                "creating the worker session directory took longer than 10 s",
                move || {
                    create_session_dir(&worker, &p.path)?;
                    Ok(json!({}))
                },
            )
            .await
        }
        method::WORKSPACE => {
            #[cfg(windows)]
            if let WorkspaceSupport::Pinned(Err(error)) = workspace {
                return Err(error.clone());
            }
            let worker = Arc::clone(worker);
            blocking_file("the workspace operation took longer than 10 s", move || {
                if params.get("identity_only") == Some(&Value::Bool(true)) {
                    let root_id = workspace::root_id(&worker.root)
                        .map_err(|e| format!("worker workspace root identity: {e}"))?;
                    return Ok(json!({ "root_id": root_id }));
                }
                let p: workspace::Params =
                    serde_json::from_value(params).map_err(|e| format!("bad parameters: {e}"))?;
                let root_id = if p.create {
                    Some(
                        p.root_id
                            .as_deref()
                            .ok_or("workspace allocation needs the worker root identity")?,
                    )
                } else {
                    None
                };
                let directory = workspace::resolve(&worker.root, &p.identity, root_id)?;
                let cwd = directory
                    .cwd
                    .to_str()
                    .ok_or("worker workspace path is not UTF-8")?;
                Ok(json!({ "cwd": cwd }))
            })
            .await
        }
        method::FORGET => forget(&worker.hub),
        method::FIND | method::VERIFY => {
            let (worker, name) = (Arc::clone(worker), name.to_string());
            blocking_file("the session file check took longer than 10 s", move || {
                transcript(&worker, &name, &params)
            })
            .await
        }
        other => Err(format!("unknown worker method {other}")),
    }
}

/// Report a verified cache hit or fetch the exact hub-selected release on this machine.
async fn prepare_superkit(worker: &Arc<Worker>, p: SuperkitParams) -> Result<Value, String> {
    let omp = superkit_omp(worker)?;
    let path = tokio::time::timeout(
        SUPERKIT_TIMEOUT,
        superkit::prepare_worker(&worker.root, &p.tag, &p.id, &omp, worker.path.as_deref()),
    )
    .await
    .map_err(|_| "managed Superkit verification took longer than 20 s".to_string())??;
    Ok(json!({ "path": path }))
}

/// Resolve against the same captured PATH as `spawn`, without changing the configured symlink.
fn superkit_omp(worker: &Worker) -> Result<PathBuf, String> {
    let path = worker
        .path
        .as_deref()
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    // A relative `PATH` entry may pick a different executable in the lane's working directory.
    if !Path::new(&worker.omp).is_absolute()
        && path
            .as_deref()
            .is_some_and(|path| std::env::split_paths(path).any(|dir| !dir.is_absolute()))
    {
        return Err("the worker's OMP needs an absolute path or an absolute PATH".into());
    }
    let omp = crate::omp::resolve_with_path(&worker.omp, path.as_deref());
    omp.filter(|path| path.is_absolute())
        .ok_or_else(|| "could not resolve the worker's OMP to an absolute path".into())
}

/// The first line of `<program> --version`, bounded to 5 s.
async fn version_of(argv: Vec<String>, worker: &Worker) -> Probed {
    let env = worker.env(&HashMap::new());
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let done = command::run(&Spec {
        argv: &argv,
        cwd: None,
        env: &env,
        timeout: Duration::from_secs(5),
        kill_grace: Duration::from_secs(1),
        output_cap: 4096,
        output: Output::Capture,
    })
    .await;
    match done {
        Ok(d) if d.success() => Probed {
            version: String::from_utf8_lossy(&d.stdout)
                .lines()
                .next()
                .map(|l| l.trim().to_string()),
            error: None,
        },
        Ok(d) => Probed {
            version: None,
            error: Some(format!("{} ended with {:?}", argv.join(" "), d.exit)),
        },
        Err(e) => Probed {
            version: None,
            error: Some(e.to_string()),
        },
    }
}

async fn hello(worker: &Worker, workspace: &WorkspaceSupport) -> Hello {
    let omp = version_of(worker.program(&["omp".into(), "--version".into()]), worker);
    let git = version_of(vec!["git".into(), "--version".into()], worker);
    let (omp, git) = tokio::join!(omp, git);
    // The simulated older build reports only the capabilities it had.
    let (protocol, version, current) = match older() {
        Some((protocol, version)) => (protocol, version, false),
        None => (PROTOCOL, env!("CARGO_PKG_VERSION").to_string(), true),
    };
    Hello {
        protocol,
        bridge: crate::hub::bridge::PROTOCOL,
        version,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        root: worker.root.display().to_string(),
        empty_workspace: current && workspace.available(),
        managed_superkit: current,
        omp,
        git,
        bridge_link: crate::omp::extension::check().err(),
        socket: worker.socket.display().to_string(),
        command: current
            .then(crate::sys::install::command_path)
            .and_then(Result::ok)
            .map(|p| p.display().to_string()),
        env: LAYOUT_ENV
            .iter()
            .filter(|_| current)
            .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_string(), v)))
            .collect(),
    }
}

/// What the worker's `cataly update` needs to find this user's program folder, files and OMP the
/// way worker mode found them; commands otherwise get only [`command::PASS_ENV`].
const LAYOUT_ENV: &[&str] = &[
    "HOME",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "APPDATA",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
];

/// The older Cataly this worker reports to be: none, it reports this build.
#[cfg(not(debug_assertions))]
fn older() -> Option<(u32, String)> {
    None
}

/// Debug builds only: `CATALY_WORKER_AS="<protocol> <version>"` makes this worker report an older
/// Cataly, for the hub's outdated-worker tests. Release builds hold neither the hook nor its name.
#[cfg(debug_assertions)]
fn older() -> Option<(u32, String)> {
    let hook = std::env::var("CATALY_WORKER_AS").ok()?;
    let (protocol, version) = hook.split_once(' ')?;
    Some((protocol.parse().ok()?, version.to_string()))
}

async fn status(worker: &Worker) -> Result<Value, String> {
    use crate::sys::host;
    let cpu = host::cpu().await;
    Ok(json!({
        "memory": host::memory().await.ok().map(crate::proto::HostMemory::from),
        "load": cpu.load.map(crate::proto::HostLoad::from),
        "cpu_busy_percent": cpu.busy_percent,
        "disk": host::disk(&worker.root).ok().map(crate::proto::HostDisk::from),
    }))
}

async fn exec(
    worker: &Worker,
    workspace: &WorkspaceSupport,
    mux: &Mux,
    p: ExecParams,
) -> Result<Value, String> {
    if p.argv.is_empty() {
        return Err("exec needs a program".into());
    }
    let mut child = ChildCommand::new(worker, &p.argv, &p.env);
    if let Some(identity) = &p.workspace {
        child = ChildCommand::in_workspace(child, worker, workspace, p.cwd.as_deref(), identity)
            .await?;
    } else {
        child.cwd = Some(match &p.cwd {
            Some(c) => worker.root.join(c),
            None => worker.root.clone(),
        });
    }
    let env = child.env_refs();
    let timeout = Duration::from_millis(p.timeout_ms).clamp(Duration::from_secs(1), EXEC_MAX);
    let cap = if p.cap == 0 {
        EXEC_CAP
    } else {
        p.cap.min(EXEC_CAP)
    };
    if mux.is_closed() {
        return Err("the worker stream is closed".into());
    }
    let running = command::spawn(&Spec {
        argv: &child.argv,
        cwd: child.cwd.as_deref(),
        env: &env,
        timeout,
        kill_grace: KILL_GRACE,
        output_cap: cap,
        output: Output::Capture,
    })
    .map_err(|e| e.to_string())?;
    #[cfg(windows)]
    if let Some(directory) = &mut child.directory {
        directory.launched();
    }
    let done = running.wait(Some(mux.cancellation())).await;
    Ok(super::link::exec_reply(&done))
}

struct ChildCommand {
    argv: Vec<String>,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    #[cfg(unix)]
    launch_failure: Option<workspace::LaunchFailure>,
    // CreateProcess takes a path. Hold its verified chain continuously through launch and reap.
    #[cfg(windows)]
    directory: Option<workspace::Directory>,
}

impl ChildCommand {
    fn new(worker: &Worker, argv: &[String], env: &HashMap<String, String>) -> Self {
        Self {
            argv: worker.program(argv),
            cwd: None,
            env: worker.env(env),
            #[cfg(unix)]
            launch_failure: None,
            #[cfg(windows)]
            directory: None,
        }
    }

    fn env_refs(&self) -> Vec<(&str, &str)> {
        self.env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    fn attach(&mut self, stderr: &Path) -> Result<command::Attached, command::CommandError> {
        let child = command::attach(
            &self.argv,
            self.cwd.as_deref(),
            &self.env_refs(),
            Some(stderr),
            STDERR_CAP,
        )?;
        #[cfg(windows)]
        if let Some(directory) = &mut self.directory {
            directory.launched();
        }
        Ok(child)
    }

    async fn for_omp(
        worker: &Worker,
        workspace: &WorkspaceSupport,
        p: &SpawnParams,
    ) -> Result<Self, String> {
        let mut command = Self::new(worker, &p.argv, &p.env);
        if let Some(identity) = &p.workspace {
            command =
                Self::in_workspace(command, worker, workspace, p.cwd.as_deref(), identity).await?;
            #[cfg(unix)]
            {
                let proof = workspace::LaunchFailure::new(&worker.root.join("logs"))?;
                command.env.push(proof.env());
                command.launch_failure = Some(proof);
            }
            return Ok(command);
        }
        command.cwd = Some(match &p.cwd {
            Some(c) => worker.confine(c)?,
            None => worker.root.clone(),
        });
        Ok(command)
    }

    #[cfg(unix)]
    async fn in_workspace(
        mut self,
        worker: &Worker,
        workspace: &WorkspaceSupport,
        cwd: Option<&str>,
        identity: &WorkspaceIdentity,
    ) -> Result<Self, String> {
        let launch = workspace::Launch {
            root: worker.root.clone(),
            cwd: cwd
                .ok_or("workspace command needs its working directory")?
                .into(),
            identity: identity.clone(),
        };
        let payload = launch.encode()?;
        let WorkspaceSupport::Descriptor(image) = workspace;
        let exe = image.program(&worker.root).await?;
        self.argv
            .splice(..0, [exe, workspace::EXEC_ARG.into(), "--".into()]);
        // Keep the hub's environment inert until the child has verified the workspace.
        for (key, _) in &mut self.env {
            key.insert_str(0, workspace::CHILD_ENV_PREFIX);
        }
        self.env.push((workspace::EXEC_ENV.into(), payload));
        Ok(self)
    }

    #[cfg(windows)]
    async fn in_workspace(
        mut self,
        worker: &Worker,
        workspace: &WorkspaceSupport,
        cwd: Option<&str>,
        identity: &WorkspaceIdentity,
    ) -> Result<Self, String> {
        let WorkspaceSupport::Pinned(supported) = workspace;
        supported.clone()?;
        let root = worker.root.clone();
        let identity = identity.clone();
        let cwd = PathBuf::from(cwd.ok_or("workspace command needs its working directory")?);
        let directory = blocking_file("workspace verification took longer than 10 s", move || {
            workspace::open_verified(&root, &identity, &cwd)
        })
        .await?;
        self.cwd = Some(directory.cwd.clone());
        self.directory = Some(directory);
        Ok(self)
    }
}

/// Starts the worker's own OMP for one attempt on a new channel: its stdout flows to the hub, the
/// hub's bytes to its stdin. The attempt is recorded before the process exists; the hub's end of
/// input, the end of the child's output, the stream's end or a stop closes it by the HOST-20 rule,
/// and then its recorded end goes to the hub as the channel's one `exit` frame.
async fn spawn(
    worker: &Arc<Worker>,
    workspace: &WorkspaceSupport,
    mux: &Mux,
    p: SpawnParams,
) -> Result<Value, String> {
    if p.argv.first().map(String::as_str) != Some("omp") {
        return Err("spawn runs only omp".into());
    }
    let logs = worker.root.join("logs");
    let mut command = ChildCommand::for_omp(worker, workspace, &p).await?;
    if mux.is_closed() {
        return Err("the worker stream is closed".into());
    }
    if worker.children().len() >= CHILDREN_MAX {
        return Err(format!(
            "{CHILDREN_MAX} OMP children already run for this hub"
        ));
    }
    // A refusal before this line started nothing; after it, every failure answers with the state
    // it recorded, so the hub knows whether a process existed.
    let mut record = worker.attempts.begin(&p.attempt, p.session.as_deref())?;
    let stderr = logs.join(format!("omp-{}.err", p.attempt));
    let mut child = match command.attach(&stderr) {
        Ok(child) => child,
        Err(e) => return Ok(failed(&mut record, not_spawned(), &e.to_string())),
    };
    let pid = child.pid();
    let pipes = match record.spawned(pid).await {
        Ok(()) => match (child.take_stdin(), child.take_stdout()) {
            (Some(stdin), Some(stdout)) => Ok((stdin, stdout)),
            _ => Err("OMP's pipes are not available".to_string()),
        },
        Err(e) => Err(format!("the OMP child's identity was not recorded: {e}")),
    };
    let opened = match pipes {
        Ok(pipes) => {
            let header = json!({ "kind": "spawn", "pid": pid, "attempt": p.attempt });
            tokio::select! {
                () = mux.closed() => Err("the worker stream is closed".to_string()),
                open = mux.open(&header) => open.map(|(channel, stream)| (pipes, channel, stream)),
            }
        }
        Err(e) => Err(e),
    };
    let ((mut stdin, mut stdout), channel, stream) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            let (exit, _) = child.close(Duration::ZERO, KILL_GRACE).await;
            let state = closed_attempt(exit, command, None).await;
            return Ok(failed(&mut record, state, &e));
        }
    };
    let (mut from_hub, mut to_hub) = tokio::io::split(stream);
    let input = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_hub, &mut stdin).await;
    });
    worker.children().insert(
        channel,
        Child {
            pid,
            attempt: p.attempt.clone(),
            #[cfg(windows)]
            input: input.abort_handle(),
            #[cfg(windows)]
            kill: child.kill_handle(),
        },
    );
    let output = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut to_hub).await;
        let _ = to_hub.shutdown().await;
    });
    let (worker2, mux2) = (Arc::clone(worker), mux.clone());
    tokio::spawn(async move {
        // The hub's end of input closes the child; so do the end of its output (it exited or was
        // killed) and the worker stream's end.
        let (mut input, mut output) = (input, output);
        let output_ended = tokio::select! {
            _ = &mut input => false,
            _ = &mut output => true,
            () = mux2.closed() => false,
        };
        input.abort();
        let (exit, _) = child.close(CLOSE_WAIT, KILL_GRACE).await;
        if !output_ended {
            let _ = tokio::time::timeout(Duration::from_secs(2), output).await;
        }
        let lease = record
            .session()
            .filter(|_| !mux2.is_closed())
            .map(|session| (worker2.as_ref(), session));
        let state = closed_attempt(exit, command, lease).await;
        acknowledge(&worker2, &mux2, channel, &mut record, state).await;
    });
    Ok(json!({
        "channel": channel,
        "pid": pid,
        "attempt": p.attempt,
        "stderr": stderr.display().to_string(),
    }))
}

fn not_spawned() -> AttemptState {
    AttemptState::Reaped {
        exit: attempt::Reaped::NotSpawned,
        lease: Lease::Unknown,
    }
}

/// In Unix workspace mode the worker initially attaches to the verifier, which execs OMP under the
/// same PID. Only the verifier's private receipt, read after a reap, proves OMP never started.
async fn closed_attempt(
    exit: command::Exit,
    command: ChildCommand,
    lease: Option<(&Worker, &str)>,
) -> AttemptState {
    #[cfg(unix)]
    if exit != command::Exit::Unknown
        && command
            .launch_failure
            .as_ref()
            .is_some_and(workspace::LaunchFailure::confirmed)
    {
        return not_spawned();
    }
    drop(command);
    let lease = match lease {
        Some((worker, session)) => lease_of(worker, session).await,
        None => Lease::Unknown,
    };
    AttemptState::closed(exit, lease)
}

/// Records how the attempt's OMP ended, then acknowledges it as the channel's last frame. The lease
/// is checked by the caller while the hub can still hear the answer; the durable record answers
/// `attempts` after a reconnect.
async fn acknowledge(
    worker: &Worker,
    mux: &Mux,
    channel: u32,
    record: &mut attempt::Attempt,
    state: AttemptState,
) {
    let state = record_end(record, state);
    // Once the hub can see the acknowledgement, a subsequent query must not see this
    // connection's live entry shadowing the durable end.
    worker.children().remove(&channel);
    let report = Report {
        attempt: record.token().to_string(),
        state,
    };
    if let Ok(value) = serde_json::to_value(&report) {
        let _ = mux.exit(channel, &value).await;
    }
}

/// The `spawn` answer of an attempt that failed after it was recorded: the reason, and the state
/// the worker recorded for it (never started, or how the started process ended).
fn failed(record: &mut attempt::Attempt, state: AttemptState, why: &str) -> Value {
    let state = record_end(record, state);
    json!({ "attempt": record.token(), "failed": why, "state": state })
}

/// Records the attempt's end before replying. Retrying a launch requires durable proof.
fn record_end(record: &mut attempt::Attempt, state: AttemptState) -> AttemptState {
    let allows_retry = matches!(
        state,
        AttemptState::Reaped {
            exit: attempt::Reaped::NotSpawned,
            ..
        }
    );
    if let Err(e) = record.ended(&state) {
        crate::log::warn(
            "attempt end not recorded",
            &[("attempt", &record.token()), ("error", &e)],
        );
        if allows_retry {
            return AttemptState::Unknown {
                reason: "the worker could not record that OMP never started".into(),
            };
        }
    }
    #[cfg(debug_assertions)]
    if allows_retry {
        crate::sys::fault::point("worker_after_workspace_not_spawned");
    }
    state
}

/// OMP's lease answer for `id` on this worker, `unknown` when OMP cannot say within [`LEASE_BOUND`].
async fn lease_of(worker: &Worker, id: &str) -> Lease {
    let argv = worker.program(&[
        "omp".into(),
        "session".into(),
        "lease".into(),
        "--json".into(),
        "--".into(),
        id.to_string(),
    ]);
    let env = worker.env(&HashMap::new());
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let done = command::run(&Spec {
        argv: &argv,
        cwd: Some(&worker.root),
        env: &env,
        timeout: LEASE_BOUND,
        kill_grace: Duration::from_secs(1),
        output_cap: 1024 * 1024,
        output: Output::Capture,
    })
    .await;
    match done {
        Ok(d) if d.success() && !d.truncated => match crate::omp::usage::parse_lease(&d.stdout) {
            Ok(l) if l.held.iter().any(|h| h == id) => Lease::Held,
            Ok(l) if l.unknown.iter().any(|u| u == id) => Lease::Unknown,
            Ok(_) => Lease::Free,
            Err(_) => Lease::Unknown,
        },
        _ => Lease::Unknown,
    }
}

/// The state of each named attempt token, within [`ATTEMPTS_BOUND`]: one this connection still
/// runs, else what its record proves. An earlier attempt's process that still runs is reported as
/// running; it is never killed or adopted.
async fn attempts(worker: &Worker, p: AttemptsParams) -> Result<Value, String> {
    if p.attempts.len() > attempt::QUERY_MAX {
        return Err(format!(
            "attempts takes at most {} tokens",
            attempt::QUERY_MAX
        ));
    }
    let deadline = tokio::time::Instant::now() + ATTEMPTS_BOUND;
    let mut states = serde_json::Map::new();
    for token in p.attempts {
        let state = match worker.live(&token) {
            Some(pid) => AttemptState::Running { pid },
            None => tokio::time::timeout_at(deadline, worker.attempts.state(&token))
                .await
                .unwrap_or_else(|_| AttemptState::Unknown {
                    reason: format!("not checked within {} s", ATTEMPTS_BOUND.as_secs()),
                }),
        };
        let value = serde_json::to_value(&state).map_err(|e| e.to_string())?;
        states.insert(token, value);
    }
    Ok(json!({ "attempts": states }))
}

/// TERM or KILL to one of this connection's own Unix children.
#[cfg(unix)]
fn signal(worker: &Worker, p: &SignalParams) -> Result<Value, String> {
    let sig = match p.signal.as_str() {
        "TERM" => rustix::process::Signal::TERM,
        "KILL" => rustix::process::Signal::KILL,
        other => return Err(format!("signal {other} is not TERM or KILL")),
    };
    let pid = worker
        .children()
        .get(&p.channel)
        .and_then(|c| c.pid)
        .ok_or("no child of this hub on that channel")?;
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or("bad child PID")?;
    rustix::process::kill_process(pid, sig).map_err(|e| e.to_string())?;
    Ok(json!({}))
}

/// Windows TERM drops the sole stdin writer. Ending that task starts the normal close timer;
/// a repeated request during close is harmless. Only a reap can report the actual exit.
#[cfg(windows)]
fn signal(worker: &Worker, p: &SignalParams) -> Result<Value, String> {
    let (input, kill) = worker
        .children()
        .get(&p.channel)
        .map(|child| (child.input.clone(), child.kill.clone()))
        .ok_or("no child of this hub on that channel")?;
    match p.signal.as_str() {
        "TERM" => input.abort(),
        "KILL" => kill.start_kill().map_err(|e| e.to_string())?,
        other => return Err(format!("signal {other} is not TERM or KILL")),
    }
    Ok(json!({}))
}

#[cfg(windows)]
fn create_session_dir(worker: &Worker, path: &str) -> Result<(), String> {
    let path = worker.confine(path)?;
    let sessions = worker.root.join("sessions");
    let mut parts = path
        .strip_prefix(&sessions)
        .map_err(|_| "the session directory must be under the worker sessions root")?
        .components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return Err(
            "the session directory must be a direct child of the worker sessions root".into(),
        );
    }
    crate::sys::fs::ensure_private_dir(&sessions).map_err(|e| e.to_string())?;
    crate::sys::fs::ensure_private_dir(&path).map_err(|e| e.to_string())
}

/// `read`, `stat` and `write` under the root.
fn file(worker: &Worker, name: &str, p: &FileParams) -> Result<Value, String> {
    if name == method::READ {
        return read_file(worker, p);
    }
    if p.workspace.is_some() {
        return Err("only read accepts a workspace identity".into());
    }
    let path = worker.confine(&p.path)?;
    if name == method::STAT {
        return Ok(match std::fs::metadata(&path) {
            Ok(m) => json!({
                "exists": true,
                "kind": if m.is_dir() { "dir" } else if m.is_file() { "file" } else { "other" },
                "size": m.len(),
                "path": path.display().to_string(),
                "real": std::fs::canonicalize(&path).ok().map(|r| r.display().to_string()),
            }),
            Err(_) => json!({ "exists": false, "path": path.display().to_string() }),
        });
    }
    let data = p.data.as_deref().ok_or("write needs data")?;
    let bytes = crate::sys::base64::decode(data).ok_or("data is not base64")?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > FILE_MAX {
        return Err("larger than 8 MiB".into());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    crate::sys::fs::write_atomic(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(json!({ "size": bytes.len() }))
}

fn read_file(worker: &Worker, p: &FileParams) -> Result<Value, String> {
    use std::io::Read as _;

    let (file, size, path) = open_read(worker, p)?;
    let max = p.max.unwrap_or(FILE_MAX).min(FILE_MAX);
    let mut bytes = Vec::new();
    // Workspace evidence must reach EOF. Detect data beyond the cap even if the file grew.
    let read_limit = if p.workspace.is_some() { max + 1 } else { max };
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let truncated = if p.workspace.is_some() {
        let truncated = u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max;
        if truncated {
            bytes.pop();
        }
        truncated
    } else {
        size > max
    };
    Ok(json!({
        "data": crate::sys::base64::encode(&bytes),
        "size": size,
        "truncated": truncated,
    }))
}

fn open_read(worker: &Worker, p: &FileParams) -> Result<(std::fs::File, u64, PathBuf), String> {
    if let Some(identity) = &p.workspace {
        let cwd = p
            .cwd
            .as_deref()
            .ok_or("workspace read needs its working directory")?;
        let directory = workspace::open_verified(&worker.root, identity, Path::new(cwd))?;
        let path = PathBuf::from(&p.path);
        let (file, size) = directory
            .open_file(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok((file, size, path));
    }
    let path = worker.confine(&p.path)?;
    let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let size = file.metadata().map_or(0, |m| m.len());
    Ok((file, size, path))
}

/// The per-user `authorized_keys`; Win32 OpenSSH uses the profile of the dedicated worker user.
pub(crate) fn authorized_keys() -> Result<PathBuf, String> {
    #[cfg(unix)]
    let home = "HOME";
    #[cfg(windows)]
    let home = "USERPROFILE";
    std::env::var_os(home)
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .map(|h| h.join(".ssh").join("authorized_keys"))
        .ok_or_else(|| format!("{home} is not set to an absolute path"))
}

/// Removes this hub's line from `authorized_keys` (design 2.2 `forget`).
fn forget(hub: &str) -> Result<Value, String> {
    let path = authorized_keys()?;
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let kept = super::enrol::replace_line(&text, hub, None);
    let removed = kept != text;
    if removed {
        crate::sys::fs::write_atomic(&path, kept.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(json!({ "removed": removed }))
}

/// `find` and `verify`: the hub's own session-file parsers, run on the worker where the file is.
fn transcript(worker: &Worker, name: &str, params: &Value) -> Result<Value, String> {
    use crate::omp::transcript::{Folder, Found, exact, find_marker};
    let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or_default();
    let path = worker.confine(text("path"))?;
    if name == method::FIND {
        let (found, reason) = match find_marker(&path, text("marker")).map_err(|e| e.to_string())? {
            Found::Yes => ("yes", None),
            Found::Absent => ("absent", None),
            Found::Missing => ("missing", None),
            Found::Unknown(reason) => ("unknown", Some(reason)),
        };
        return Ok(json!({ "found": found, "reason": reason }));
    }
    if let Some(previous) = params.get("previous").and_then(Value::as_str) {
        let path = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
        let previous = worker.confine(previous)?;
        let moved = crate::omp::transcript::moved_from(&path, text("session"), &previous)
            .map_err(|e| e.to_string())?;
        return Ok(if moved {
            json!({"file":path})
        } else {
            Value::Null
        });
    }
    let root = worker.confine(text("root"))?;
    let folder = match (params.get("exactly"), params.get("recorded")) {
        (Some(Value::String(dir)), _) => Folder::Exactly(PathBuf::from(dir)),
        (_, Some(Value::String(dir))) => Folder::Recorded(PathBuf::from(dir)),
        _ => return Err("verify needs exactly or recorded".into()),
    };
    let verified = exact(&path, &root, text("session"), &folder).map_err(|e| e.to_string())?;
    Ok(verified.map_or(
        Value::Null,
        |t| json!({ "model": t.model, "cwd": t.cwd.display().to_string() }),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rustix::io::Errno;
    use tokio::io::AsyncReadExt as _;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn bridge_accept_recovers_after_temporary_errors() {
        let root = crate::sys::fs::tests::scratch("worker-bridge");
        let path = root.join("w.sock");
        let listener = crate::hub::socket::bind(&path).unwrap();
        let mut client = UnixStream::connect(&path).await.unwrap();
        let (worker_end, hub_end) = tokio::io::duplex(256 * 1024);
        let (wr, ww) = tokio::io::split(worker_end);
        let (hr, hw) = tokio::io::split(hub_end);
        let (mux, _control, _accepted) = Mux::start(wr, ww, Timing::STANDARD);
        let (hub, _hub_control, mut accepted) = Mux::start(hr, hw, Timing::STANDARD);
        let serving = tokio::spawn(async move {
            let mut errors = [Errno::CONNABORTED, Errno::MFILE].into_iter();
            bridges(mux, || {
                let error = errors.next();
                let listener = &listener;
                async move {
                    match error {
                        Some(e) => Err(std::io::Error::from_raw_os_error(e.raw_os_error())),
                        None => accept_bridge(listener).await,
                    }
                }
            })
            .await;
        });

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut channel = accepted.recv().await.unwrap();
            assert_eq!(channel.header, json!({"kind": "bridge"}));
            client.write_all(b"query").await.unwrap();
            let mut query = [0; 5];
            channel.stream.read_exact(&mut query).await.unwrap();
            assert_eq!(&query, b"query");
            channel.stream.write_all(b"answer").await.unwrap();
            let mut answer = [0; 6];
            client.read_exact(&mut answer).await.unwrap();
            assert_eq!(&answer, b"answer");
        })
        .await
        .unwrap();
        hub.close();
        serving.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn bridge_accept_permanent_error_closes_mux() {
        let (worker_end, _hub_end) = tokio::io::duplex(256 * 1024);
        let (wr, ww) = tokio::io::split(worker_end);
        let (mux, _control, _accepted) = Mux::start(wr, ww, Timing::STANDARD);
        let mut attempts = 0;
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                biased;
                mux.closed(),
                bridges(mux.clone(), || {
                    attempts += 1;
                    std::future::ready(Err(std::io::Error::from_raw_os_error(
                        Errno::BADF.raw_os_error(),
                    )))
                }),
            );
        })
        .await
        .unwrap();
        assert_eq!(attempts, 1);
        assert!(mux.is_closed());
    }
}
