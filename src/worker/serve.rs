//! Worker mode (design 2.2, 2.4, 2.5): `cataly worker serve --hub <id>`, started by the worker's sshd
//! as the forced command of one hub's key. It speaks the worker protocol on channel 0 of the stream
//! on its stdin and stdout, runs bounded commands and OMP children for the hub, moves bytes of files
//! under its root, and carries every connection to its bridge socket as a channel to the hub. Each
//! OMP child belongs to the hub's attempt token: recorded under the root before it starts, its exit
//! recorded once reaped and then acknowledged on its channel, and answered for by `attempts` after a
//! reconnect. When the stream ends (end of input, a write error, 45 s of silence) or a newer `serve`
//! sends TERM, it closes its OMP children by the HOST-20 rule (end input, 15 s, TERM, 5 s, KILL) and
//! exits.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};

use super::attempt::{self, AttemptState, Attempts, Report};
use super::mux::{Mux, Timing};
use super::{
    FILE_MAX, Hello, LINE_MAX, MARKER, PROTOCOL, Probed, WorkspaceIdentity, method, workspace,
};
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

/// `worker-<hub>.sock` in the runtime directory: the bridge socket of this hub's sessions.
pub(crate) fn socket(paths: &Paths, hub: &str) -> PathBuf {
    paths.runtime_dir.join(format!("worker-{hub}.sock"))
}

/// `cataly worker serve --hub <id>`; returns the exit status.
pub(crate) fn run(hub: &str, paths: &Paths) -> u8 {
    let refuse = |m: &str| {
        crate::cli::out::error_line(&format!("cataly worker serve: {m}"));
        crate::cli::exit::FAILED
    };
    if rustix::termios::isatty(std::io::stdin()) {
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
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(e) => return refuse(&format!("worker root: {e}")),
    };
    let attempts = Attempts::new(&root);
    if let Err(e) = crate::sys::fs::ensure_private_dir(attempts.dir()) {
        return refuse(&e.to_string());
    }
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
    };
    let code = runtime.block_on(async move {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        // A newer `serve` takes over with TERM (design 2.4): this one still reaps its children and
        // records how they ended. Without the handler TERM keeps its default and ends the process.
        let term = async {
            use tokio::signal::unix::{SignalKind, signal};
            match signal(SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        serve(Arc::new(worker), stdin, stdout, Timing::STANDARD, term).await
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    code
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
}

/// A spawned OMP: its PID, the signal that closes it, and its attempt token.
pub(crate) struct Child {
    pid: Option<u32>,
    stop: Arc<Notify>,
    attempt: String,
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
                .filter(|(k, _)| k.as_str() != "CATALY_SOCKET")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        env.push(("CATALY_SOCKET".into(), self.socket.display().to_string()));
        env
    }

    /// A path under the root: relative paths are taken from it; `..` and anything that leaves the
    /// root through a link are refused.
    fn confine(&self, path: &str) -> Result<PathBuf, String> {
        let p = Path::new(path);
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{path}: '..' is not allowed"));
        }
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        };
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
    let image = workspace::Image::capture();
    if let Some(error) = image.capture_error() {
        crate::log::warn(
            "worker workspace executable unavailable",
            &[("error", &error)],
        );
    }
    let _lock = match take_lock(&worker.root.join("serve.lock")).await {
        Ok(lock) => lock,
        Err(e) => {
            crate::cli::out::error_line(&format!("cataly worker serve: {e}"));
            return crate::cli::exit::FAILED;
        }
    };
    let (mux, control, _accepted) = Mux::start(read, write, timing);
    let listener = match crate::hub::socket::bind(&worker.socket) {
        Ok(l) => Some(l),
        Err(e) => {
            crate::log::warn("worker bridge socket", &[("error", &e)]);
            None
        }
    };
    let bridge = listener.map(|listener| {
        let mux = mux.clone();
        tokio::spawn(async move { bridges(mux, || listener.accept()).await })
    });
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
        let (worker, image, mux, tx) =
            (Arc::clone(&worker), image.clone(), mux.clone(), tx.clone());
        tokio::spawn(async move {
            let id = request.id;
            let reply = match handle(&worker, &image, &mux, &request.method, request.params).await {
                Ok(value) => Response::ok(id, value),
                Err(message) => Response::err(id, code::REFUSED, message),
            };
            let _ = tx.send(reply).await;
        });
    }
    mux.close();
    if let Some(task) = bridge {
        task.abort();
    }
    replies.abort();
    let _ = std::fs::remove_file(&worker.socket);
    // Every OMP child ends by the HOST-20 rule and records how; this waits for the last.
    let stops: Vec<Arc<Notify>> = worker
        .children()
        .values()
        .map(|c| Arc::clone(&c.stop))
        .collect();
    for stop in &stops {
        stop.notify_one();
    }
    let deadline = tokio::time::Instant::now() + CLOSE_WAIT + KILL_GRACE + Duration::from_secs(5);
    while !worker.children().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    crate::cli::exit::OK
}

/// Takes `serve.lock`; an older `serve` of the same hub that still holds it (a half-open
/// connection) gets TERM and up to 30 s to end (design 2.4).
async fn take_lock(path: &Path) -> Result<crate::sys::lock::HubLock, String> {
    use crate::sys::lock::{LockOutcome, acquire};
    let deadline = tokio::time::Instant::now() + TAKEOVER;
    let mut signalled = false;
    loop {
        match acquire(path).map_err(|e| e.to_string())? {
            LockOutcome::Acquired(lock) => return Ok(lock),
            LockOutcome::Held { pid } => {
                if !signalled {
                    signalled = true;
                    if let Some(p) = pid
                        .and_then(|p| i32::try_from(p).ok())
                        .and_then(rustix::process::Pid::from_raw)
                    {
                        let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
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

/// Carries each connection to the bridge socket as a channel to the hub. The hub decides what each
/// may do; this side only checks that the peer is this user. A permanent accept failure closes
/// the mux so the hub can reconnect.
async fn bridges<F>(mux: Mux, mut accept: impl FnMut() -> F)
where
    F: Future<Output = std::io::Result<(tokio::net::UnixStream, tokio::net::unix::SocketAddr)>>,
{
    use rustix::io::Errno;
    use std::io::ErrorKind;

    let own = crate::sys::own_uid();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    loop {
        let (mut stream, _) = match accept().await {
            Ok(accepted) => {
                backoff.reset();
                accepted
            }
            Err(e) => {
                let transient = matches!(
                    e.kind(),
                    ErrorKind::Interrupted
                        | ErrorKind::WouldBlock
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                ) || matches!(
                    Errno::from_io_error(&e),
                    Some(Errno::MFILE | Errno::NFILE | Errno::NOBUFS | Errno::NOMEM)
                );
                if !transient {
                    crate::log::warn("worker bridge accept failed", &[("error", &e)]);
                    mux.close();
                    return;
                }
                let wait = backoff.next_delay();
                crate::log::warn(
                    "worker bridge accept delayed",
                    &[("error", &e), ("retry_s", &wait.as_secs())],
                );
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        if crate::sys::peer::check_peer(&stream, own).is_err() {
            continue;
        }
        let Ok((_, mut channel)) = mux.open(&json!({ "kind": "bridge" })).await else {
            return;
        };
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut channel).await;
        });
    }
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SuperkitParams {
    id: String,
    bundle: Option<SuperkitBundle>,
}

#[derive(Debug, Deserialize)]
struct SuperkitBundle {
    archive: String,
    license: String,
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
    image: &workspace::Image,
    mux: &Mux,
    name: &str,
    params: Value,
) -> Result<Value, String> {
    match name {
        method::HELLO => Ok(serde_json::to_value(hello(worker, image).await).unwrap_or_default()),
        method::STATUS => status(worker).await,
        method::EXEC => exec(worker, image, parse(params)?).await,
        method::SPAWN => spawn(worker, image, mux, parse(params)?).await,
        method::SUPERKIT_PREPARE => prepare_superkit(worker, parse(params)?).await,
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
        method::WORKSPACE => {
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

/// Report a verified cache hit or verify an upload with the worker's own OMP.
async fn prepare_superkit(worker: &Arc<Worker>, p: SuperkitParams) -> Result<Value, String> {
    let (omp, bundle) = {
        let worker = Arc::clone(worker);
        blocking_file(
            "the managed Superkit request could not be prepared within 10 s",
            move || {
                let bundle = p
                    .bundle
                    .map(|bundle| {
                        Ok::<_, String>([
                            superkit_bytes(&bundle.archive, superkit::ARCHIVE_MAX)?,
                            superkit_bytes(&bundle.license, superkit::LICENSE_MAX)?,
                        ])
                    })
                    .transpose()?;
                Ok((superkit_omp(&worker)?, bundle))
            },
        )
        .await?
    };
    let path = tokio::time::timeout(SUPERKIT_TIMEOUT, async {
        let (root, id, path) = (&worker.root, p.id.as_str(), worker.path.as_deref());
        match bundle {
            Some([archive, license]) => {
                superkit::install_remote(root, id, &archive, &license, &omp, path)
                    .await
                    .map(Some)
            }
            None => superkit::cached_remote(root, id, &omp, path).await,
        }
    })
    .await
    .map_err(|_| "managed Superkit verification took longer than 20 s".to_string())??;
    Ok(json!({ "path": path }))
}

fn superkit_bytes(text: &str, max: u64) -> Result<Vec<u8>, String> {
    if text.len() as u64 > max.div_ceil(3) * 4 {
        return Err("oversized managed Superkit upload".into());
    }
    let bytes =
        crate::sys::base64::decode(text).ok_or("invalid base64 in managed Superkit upload")?;
    if bytes.len() as u64 > max {
        return Err("oversized managed Superkit upload".into());
    }
    Ok(bytes)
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

async fn hello(worker: &Worker, image: &workspace::Image) -> Hello {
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
        empty_workspace: current && image.capture_error().is_none(),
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
const LAYOUT_ENV: [&str; 8] = [
    "HOME",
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
    Ok(json!({
        "memory": host::memory().await.ok().map(crate::proto::HostMemory::from),
        "load": host::load().await.ok().map(crate::proto::HostLoad::from),
        "disk": host::disk(&worker.root).ok().map(crate::proto::HostDisk::from),
    }))
}

async fn exec(worker: &Worker, image: &workspace::Image, p: ExecParams) -> Result<Value, String> {
    if p.argv.is_empty() {
        return Err("exec needs a program".into());
    }
    let mut child = ChildCommand::new(worker, &p.argv, &p.env);
    if let Some(identity) = &p.workspace {
        child = child
            .in_workspace(worker, image, p.cwd.as_deref(), identity)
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
    let done = command::run(&Spec {
        argv: &child.argv,
        cwd: child.cwd.as_deref(),
        env: &env,
        timeout,
        kill_grace: KILL_GRACE,
        output_cap: cap,
        output: Output::Capture,
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(super::link::exec_reply(&done))
}

struct ChildCommand {
    argv: Vec<String>,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl ChildCommand {
    fn new(worker: &Worker, argv: &[String], env: &HashMap<String, String>) -> Self {
        Self {
            argv: worker.program(argv),
            cwd: None,
            env: worker.env(env),
        }
    }

    fn env_refs(&self) -> Vec<(&str, &str)> {
        self.env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    async fn for_omp(
        worker: &Worker,
        image: &workspace::Image,
        p: &SpawnParams,
        logs: &Path,
    ) -> Result<(Self, Option<workspace::LaunchFailure>), String> {
        let mut command = Self::new(worker, &p.argv, &p.env);
        if let Some(identity) = &p.workspace {
            command = command
                .in_workspace(worker, image, p.cwd.as_deref(), identity)
                .await?;
            let proof = workspace::LaunchFailure::new(logs)?;
            command.env.push(proof.env());
            return Ok((command, Some(proof)));
        }
        command.cwd = Some(match &p.cwd {
            Some(c) => worker.confine(c)?,
            None => worker.root.clone(),
        });
        Ok((command, None))
    }

    async fn in_workspace(
        mut self,
        worker: &Worker,
        image: &workspace::Image,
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
}

/// Starts the worker's own OMP for one attempt on a new channel: its stdout flows to the hub, the
/// hub's bytes to its stdin. The attempt is recorded before the process exists; the hub's end of
/// input, the end of the child's output, the stream's end or a stop closes it by the HOST-20 rule,
/// and then its recorded end goes to the hub as the channel's one `exit` frame.
async fn spawn(
    worker: &Arc<Worker>,
    image: &workspace::Image,
    mux: &Mux,
    p: SpawnParams,
) -> Result<Value, String> {
    if p.argv.first().map(String::as_str) != Some("omp") {
        return Err("spawn runs only omp".into());
    }
    let logs = worker.root.join("logs");
    let (command, launch_failure) = ChildCommand::for_omp(worker, image, &p, &logs).await?;
    if worker.children().len() >= CHILDREN_MAX {
        return Err(format!(
            "{CHILDREN_MAX} OMP children already run for this hub"
        ));
    }
    let env = command.env_refs();
    // A refusal before this line started nothing; after it, every failure answers with the state
    // it recorded, so the hub knows whether a process existed.
    let mut record = worker.attempts.begin(&p.attempt, p.session.as_deref())?;
    let stderr = logs.join(format!("omp-{}.err", p.attempt));
    let mut child = match command::attach(
        &command.argv,
        command.cwd.as_deref(),
        &env,
        Some(&stderr),
        STDERR_CAP,
    ) {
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
        Ok(pipes) => mux
            .open(&json!({ "kind": "spawn", "pid": pid, "attempt": p.attempt }))
            .await
            .map(|(channel, stream)| (pipes, channel, stream)),
        Err(e) => Err(e),
    };
    let ((mut stdin, mut stdout), channel, stream) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            let (exit, _) = child.close(Duration::ZERO, KILL_GRACE).await;
            let state = closed_attempt(exit, launch_failure, None).await;
            return Ok(failed(&mut record, state, &e));
        }
    };
    let stop = Arc::new(Notify::new());
    worker.children().insert(
        channel,
        Child {
            pid,
            stop: Arc::clone(&stop),
            attempt: p.attempt.clone(),
        },
    );
    let (mut from_hub, mut to_hub) = tokio::io::split(stream);
    let input = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_hub, &mut stdin).await;
    });
    let output = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut to_hub).await;
        let _ = to_hub.shutdown().await;
    });
    let (worker2, mux2) = (Arc::clone(worker), mux.clone());
    tokio::spawn(async move {
        // The hub's end of input closes the child; so do the end of its output (it exited or was
        // killed), the stream's end and a stop.
        let (mut input, mut output) = (input, output);
        let output_ended = tokio::select! {
            _ = &mut input => false,
            _ = &mut output => true,
            () = stop.notified() => false,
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
        let state = closed_attempt(exit, launch_failure, lease).await;
        acknowledge(&mux2, channel, &mut record, state).await;
        worker2.children().remove(&channel);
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

/// In workspace mode the worker initially attaches to the verifier, which execs OMP under the
/// same PID. Only the verifier's private receipt, read after a reap, proves OMP never started.
async fn closed_attempt(
    exit: command::Exit,
    failure: Option<workspace::LaunchFailure>,
    lease: Option<(&Worker, &str)>,
) -> AttemptState {
    if exit != command::Exit::Unknown
        && failure
            .as_ref()
            .is_some_and(workspace::LaunchFailure::confirmed)
    {
        return not_spawned();
    }
    let lease = match lease {
        Some((worker, session)) => lease_of(worker, session).await,
        None => Lease::Unknown,
    };
    AttemptState::closed(exit, lease)
}

/// Records how the attempt's OMP ended, then acknowledges it as the channel's last frame. The lease
/// is checked by the caller while the hub can still hear the answer; the durable record answers
/// `attempts` after a reconnect.
async fn acknowledge(mux: &Mux, channel: u32, record: &mut attempt::Attempt, state: AttemptState) {
    let state = record_end(record, state);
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

/// TERM or KILL to one of this connection's own children.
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

/// `read`, `stat` and `write` under the root.
fn file(worker: &Worker, name: &str, p: &FileParams) -> Result<Value, String> {
    if name == method::READ {
        return read_file(worker, p);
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

    let (file, size, path) = if let Some(identity) = &p.workspace {
        let cwd = p
            .cwd
            .as_deref()
            .ok_or("workspace read needs its working directory")?;
        let directory = workspace::open_verified(&worker.root, identity, Path::new(cwd))?;
        let path = PathBuf::from(&p.path);
        let (file, size) = directory
            .open_file(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        (file, size, path)
    } else {
        let path = worker.confine(&p.path)?;
        let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let size = file.metadata().map_or(0, |m| m.len());
        (file, size, path)
    };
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

/// `~/.ssh/authorized_keys`.
pub(crate) fn authorized_keys() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .map(|h| h.join(".ssh").join("authorized_keys"))
        .ok_or_else(|| "HOME is not set to an absolute path".into())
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

#[cfg(test)]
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
                        None => listener.accept().await,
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
