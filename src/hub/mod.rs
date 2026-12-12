//! The hub (DESIGN 2): start-up in a fixed order, the single-instance lock, the control socket,
//! supervision, liveness and graceful shutdown.
//!
//! Start-up order: directories, hub log, lock, config, store (with migrations), socket, job engine
//! (recovery first), supervised tasks, stall detector, then `READY=1`.

mod avatar;
pub(crate) mod bridge;
pub(crate) mod decisions;
pub(crate) mod dispatch;
#[cfg(test)]
mod maintenance_tests;
mod memory;
pub(crate) mod owner;
mod persona;
mod phone;
pub(crate) mod setup_completion;
pub(crate) mod shell_rule;
pub(crate) mod socket;
#[cfg(test)]
mod stream_cwd_tests;
mod streams;
pub(crate) mod supervisor;
mod timers;
mod to_lead;
mod tool;
mod updater;
#[cfg(feature = "voice")]
pub(crate) mod voice;

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use crate::cli::exit;
use crate::config::session::RuntimeKind;
use crate::config::{self, Config};
use crate::host::headless::Headless;
use crate::host::hosted::Hosted;
use crate::host::lead::{Env as LeadEnv, Events, Lead};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::jobs::{Ctx, Files, Jobs};
use crate::lanes::RestartNotice;
use crate::log;
use crate::omp::Omp;
use crate::proto::{Stats, Status};
use crate::store::Store;
use crate::sys::command::KILL_GRACE;
use crate::sys::fs::{ensure_private_dir, write_atomic};
use crate::sys::install::Layout;
use crate::sys::latency::Latency;
use crate::sys::lock::{self, LockOutcome};
#[cfg(unix)]
use crate::sys::notify::Notifier;
use crate::sys::paths::Paths;
use crate::sys::stall::{self, Heartbeat};
use crate::sys::{host, now_ms};
use dispatch::Dedupe;
use supervisor::{Policy, Supervisor};

/// The main loop must advance within this time (OJ req. 47).
const STALL_LIMIT: Duration = Duration::from_secs(60);
/// First store maintenance after start, then once a day.
const MAINTENANCE_FIRST: Duration = Duration::from_mins(10);
const MAINTENANCE_EVERY: Duration = Duration::from_hours(24);
/// An orderly owner-requested restart. On Windows the sign-in supervisor also uses this
/// exit code to distinguish an immediate restart from a crash or a deliberate stop.
pub(crate) const RESTART: u8 = 75;

/// State shared by the control socket and the dispatcher.
pub(crate) struct Hub {
    paths: Paths,
    started_ms: i64,
    store: Store,
    jobs: Jobs,
    control_latency: Latency,
    dedupe: Dedupe,
    shutdown: watch::Receiver<bool>,
    supervisor: Supervisor,
    lead: Arc<Lead<Hosted>>,
    lanes: Arc<crate::lanes::Lanes<Hosted>>,
    agent_start: Latency,
    pub(crate) discord: Arc<crate::relay::intake::Shared>,
    pub(crate) telegram: Arc<crate::relay::intake::Shared>,
    pub(crate) slack: Arc<crate::relay::intake::Shared>,
    links: Arc<crate::host::bridge::Links>,
    memory: Arc<tokio::sync::Semaphore>,
    workers: Arc<crate::worker::link::Workers>,
    streams: Arc<streams::Streams>,
    timers: Arc<timers::Timers>,
    decisions: Arc<decisions::Decisions>,
    phone: Arc<phone::Phone>,
    #[cfg(feature = "voice")]
    pub(crate) voice: Arc<voice::Voice<Hosted>>,
    /// The one owner-bound op waiting to end the hub (an update, a hub restart).
    ending: owner::Ending,
    /// Do not start another saved reset while OMP is still handling one.
    reset_in_progress: tokio::sync::Mutex<()>,
    setup_completion: setup_completion::Completion,
}

impl Hub {
    async fn setup_completion(&self) {
        if let Err(error) = self
            .setup_completion
            .apply(&self.jobs, &self.paths.state_dir)
            .await
        {
            log::warn("setup completion pending", &[("error", &error)]);
        }
    }

    async fn status(&self, show_people: bool) -> Result<Status, crate::store::StoreError> {
        let last_event_id = self.store.read(crate::store::Reads::last_event_id).await?;
        let now = now_ms();
        let omp = self.jobs.ctx().omp.report().map(|r| (*r).clone());
        let sessions = match &omp {
            Some(r) => r.sessions().err(),
            None => Some("OMP has not been probed yet".into()),
        };
        let config = self.config();
        let workers = self.workers.list();
        let view = if config.lead.is_some() || show_people {
            Some(self.lead.view().await)
        } else {
            None
        };
        let lead = config.lead.as_ref().zip(view.as_ref()).map(|(lead, view)| {
            let phase = match &view.asleep {
                Some(a) => format!("asleep since {}", crate::jobs::instant_text(a.since_ms)),
                None => serde_json::to_value(view.phase)
                    .ok()
                    .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
                    .unwrap_or_default(),
            };
            format!("{}, {phase}", lead.model)
        });
        let summary = if let Some(view) = view.as_ref().filter(|_| show_people) {
            let (people, unanswered) = tokio::join!(
                panel_people(view, &self.lanes, workers.clone(), &self.jobs),
                self.store.read(crate::store::Reads::owed_reply_count),
            );
            Some(crate::jobs::ops::render::people_value(
                &people,
                unanswered.ok(),
                config.hub.language,
            ))
        } else {
            None
        };
        Ok(Status {
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: crate::proto::VERSION,
            pid: std::process::id(),
            started_ms: self.started_ms,
            uptime_s: (now - self.started_ms) / 1000,
            socket: self.paths.socket.display().to_string(),
            state_dir: self.paths.state_dir.display().to_string(),
            config_file: self.paths.config_file.display().to_string(),
            config_error: self.jobs.ctx().config_error(),
            config_digest: self.jobs.ctx().config_digest(),
            jobs: config.jobs.len(),
            jobs_running: self.jobs.running_count(),
            last_event_id,
            task_restarts: self.supervisor.restarts(),
            panics: self.supervisor.panics(),
            omp,
            sessions_refused: sessions,
            lead,
            summary,
            resumed: self.resumed(),
            workers,
            tools: self.links.tool_reports(None),
        })
    }

    /// The sessions brought back at start, once the lead and the lanes settled, or while the lead
    /// is still recovering, said as not final.
    fn resumed(&self) -> Option<crate::proto::Resumed> {
        let configured = self.config().lead.is_some();
        let recovering = configured && self.lead.recovering();
        let how = match self.lead.settled() {
            Some(how) => how,
            None if recovering => crate::proto::LeadStart::NotRunning,
            None => return None,
        };
        let lead_start = configured.then_some(how);
        let lane_names = self.lanes.resumed.get()?.clone();
        let not_running = lead_start == Some(crate::proto::LeadStart::NotRunning);
        let lead_recovering = recovering && not_running;
        let lead_asleep_ms = self
            .lead
            .asleep()
            .filter(|_| not_running)
            .map(|a| a.since_ms);
        // An older CLI reads only the reason.
        let lead_reason = if lead_recovering {
            Some("it is still recovering its earlier conversation, which is kept".to_string())
        } else {
            self.lead
                .refusal()
                .or_else(|| {
                    lead_asleep_ms.map(|_| "it is asleep and wakes when it is needed".to_string())
                })
                .filter(|_| not_running)
        };
        Some(crate::proto::Resumed {
            lead: lead_start == Some(crate::proto::LeadStart::Resumed),
            lanes: lane_names.len(),
            lead_start,
            lane_names,
            lead_reason,
            lead_asleep_ms,
            lead_recovering,
            lead_held: not_running && !lead_recovering && self.lead.held(),
            ..crate::proto::Resumed::default()
        })
    }

    async fn stats(&self) -> Stats {
        let (lane_turns, lane_spend) = self.lanes.kept();
        let process = host::process_memory().await;
        let cpu = host::cpu().await;
        Stats {
            rss_bytes: process.rss,
            anon_bytes: process.anon,
            private_commit_bytes: process.private_commit,
            tasks: u64::try_from(
                tokio::runtime::Handle::current()
                    .metrics()
                    .num_alive_tasks(),
            )
            .ok(),
            retained: Some(crate::proto::Retained {
                bridge_links: self.links.kept(),
                lane_turns,
                lane_spend,
            }),
            host_memory: host::memory().await.ok().map(Into::into),
            host_load: cpu.load.map(Into::into),
            host_cpu_busy_percent: cpu.busy_percent,
            state_disk: host::disk(&self.paths.state_dir).ok().map(Into::into),
            control_latency: self.control_latency.summary().map(Into::into),
            store_commit_latency: self.store.commit_latency().summary().map(Into::into),
            wake_latency: self.lead.wake_latency.summary().map(Into::into),
            confirm_latency: self.lead.confirm_latency.summary().map(Into::into),
            agent_start_latency: self.agent_start.summary().map(Into::into),
            discord_wake_latency: self.discord.wake_latency.summary().map(Into::into),
            discord_catch_up_latency: self.discord.catch_up_latency.summary().map(Into::into),
            telegram_wake_latency: self.telegram.wake_latency.summary().map(Into::into),
            telegram_receive_lag: self.telegram.receive_lag.summary().map(Into::into),
            slack_wake_latency: self.slack.wake_latency.summary().map(Into::into),
            slack_catch_up_latency: self.slack.catch_up_latency.summary().map(Into::into),
            lane_start_latency: self.lanes.start_latency.summary().map(Into::into),
            discord_answer: self.discord.answer.stats(),
            telegram_answer: self.telegram.answer.stats(),
            slack_answer: self.slack.answer.stats(),
        }
    }

    fn config(&self) -> Arc<Config> {
        Arc::clone(&self.jobs.ctx().config.borrow())
    }

    /// Refuses the orderly stop while a session works or waits on a dialog (IR req. 33); busy
    /// sessions are never stopped. An accepted stop begins with [`Hub::stop`]. The refusal names
    /// the sessions in the owner's language: `cataly update` shows it to him as it is.
    fn may_stop(&self) -> Result<(), String> {
        let language = self.config().hub.language;
        let mut busy: Vec<String> = self
            .lead
            .busy()
            .map(|why| busy_session(language, None, why))
            .into_iter()
            .collect();
        busy.extend(
            self.lanes
                .busy()
                .into_iter()
                .map(|(key, why)| busy_session(language, Some(&key), why)),
        );
        if busy.is_empty() {
            Ok(())
        } else {
            Err(format!("busy: {}", busy.join("; ")))
        }
    }

    /// What an accepted stop tells its caller: how long a running voice call may take to wind
    /// down before the hub ends (`serve` waits for it), so `cataly update` waits that long too.
    #[cfg_attr(not(feature = "voice"), allow(clippy::unused_self))]
    fn stopping(&self) -> crate::proto::Stopping {
        #[cfg(feature = "voice")]
        let voice_wind_down_s = self.voice.wind_down().map(|d| d.as_secs());
        #[cfg(not(feature = "voice"))]
        let voice_wind_down_s = None;
        crate::proto::Stopping { voice_wind_down_s }
    }

    /// Begins the orderly stop `hub.stop` accepted. The control connection calls it only once the
    /// acceptance is written: the hub may end at once, and the caller must still read it.
    fn stop(&self) {
        log::info("orderly stop requested", &[]);
        self.supervisor.request_exit(exit::OK);
    }

    /// The Discord client when a token is set up; `None` otherwise.
    fn discord_rest(&self) -> Option<Arc<crate::relay::discord::Rest>> {
        self.jobs.ctx().discord(&self.config()).ok()
    }
}

/// One session that refuses the orderly stop: the lead (`lane` `None`) or a lane, and why.
fn busy_session(language: config::Language, lane: Option<&str>, why: crate::host::Busy) -> String {
    use crate::host::Busy;
    use config::Language;
    match (language, lane, why) {
        (Language::Korean, None, Busy::Dialog) => "Cataly가 대화 상자의 답을 기다리는 중".into(),
        (Language::Korean, None, Busy::Working) => "Cataly가 작업 중".into(),
        (Language::Korean, Some(key), Busy::Dialog) => {
            format!("작업 세션 {key}이(가) 대화 상자의 답을 기다리는 중")
        }
        (Language::Korean, Some(key), Busy::Working) => format!("작업 세션 {key}이(가) 작업 중"),
        (Language::English, None, Busy::Dialog) => "Cataly waits on a dialog".into(),
        (Language::English, None, Busy::Working) => "Cataly is working".into(),
        (Language::English, Some(key), Busy::Dialog) => {
            format!("work session {key} waits on a dialog")
        }
        (Language::English, Some(key), Busy::Working) => format!("work session {key} is working"),
    }
}

/// Prints a start-up refusal to stderr (the hub log may not exist yet).
fn refuse(message: &str) {
    crate::cli::out::error_line(message);
    log::error(message, &[]);
}

/// `cataly hub`: runs until a signal or a fatal condition; returns the process exit status.
pub(crate) fn run(paths: &Paths) -> ExitCode {
    if let Err(e) = ensure_private_dir(&paths.state_dir) {
        refuse(&format!("cataly hub: {e}"));
        return ExitCode::from(exit::FAILED);
    }
    // Every state path the hub records or hands to OMP is the real one (no symlink on the way).
    let paths = match paths.real_state() {
        Ok(real) => real,
        Err(e) => {
            refuse(&format!(
                "cataly hub: state directory {}: {e}",
                paths.state_dir.display()
            ));
            return ExitCode::from(exit::FAILED);
        }
    };
    match prepare_runtime(&paths) {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(error) => {
            refuse(&format!("cataly hub: {error}"));
            return ExitCode::from(exit::FAILED);
        }
    }
    // A panic is logged with its location; the task's supervisor counts it and restarts the task.
    std::panic::set_hook(Box::new(|info| {
        let at = info
            .location()
            .map_or_else(String::new, |l| format!("{}:{}", l.file(), l.line()));
        log::error(
            "panic",
            &[
                ("at", &at),
                (
                    "message",
                    &info.payload_as_str().unwrap_or("non-text payload"),
                ),
            ],
        );
    }));
    let hub_lock = match lock::acquire(&paths.lock_file()) {
        Ok(LockOutcome::Acquired(lock)) => lock,
        Ok(LockOutcome::Held { pid }) => {
            let who = pid.map_or_else(|| "another process".to_string(), |p| format!("pid {p}"));
            refuse(&format!(
                "cataly hub is already running ({who}, socket {}); stop it first",
                paths.socket.display()
            ));
            return ExitCode::from(exit::ALREADY_RUNNING);
        }
        Err(e) => {
            refuse(&format!("cataly hub: lock: {e}"));
            return ExitCode::from(exit::FAILED);
        }
    };
    let config = match load_locked_config(&paths) {
        Ok(config) => config,
        Err(error) => {
            refuse(&format!("cataly hub: {error}"));
            return ExitCode::from(exit::FAILED);
        }
    };
    log::set_level(config.hub.log_level);
    crate::sys::secrets::learn_env(std::env::vars_os());
    // A voice build's voice task reports this itself, with the missing key named too.
    #[cfg(not(feature = "voice"))]
    if let Some(why) = config.voice.refusal() {
        log::warn("voice is off", &[("reason", &why)]);
    }
    let (store, writer) = match Store::open(&paths.db_file(), &paths.backup_dir) {
        Ok(opened) => opened,
        Err(e) => {
            refuse(&format!("cataly hub: {e}"));
            return ExitCode::from(exit::FAILED);
        }
    };
    if let Err(e) = watch_writer(writer) {
        refuse(&format!("cataly hub: {e}"));
        return ExitCode::from(exit::FAILED);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_name("cataly-hub")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            refuse(&format!("cataly hub: runtime: {e}"));
            return ExitCode::from(exit::FAILED);
        }
    };
    let code = runtime.block_on(serve(&paths, config, store));
    runtime.shutdown_timeout(Duration::from_secs(1));
    if code == RESTART {
        return restart(hub_lock);
    }
    ExitCode::from(code)
}

fn load_locked_config(paths: &Paths) -> Result<Config, String> {
    #[cfg(windows)]
    crate::sys::install::ensure_windows_runtime_active()
        .map_err(|error| format!("install: {error}"))?;
    #[cfg(windows)]
    crate::sys::service::check_activation()?;
    config::session::profile_migration::load(&paths.state_dir, &paths.config_file)
        .map_err(|error| format!("config {error}"))
}

/// Runs this hub again in this process after its orderly stop (the owner's `hub.restart` with no
/// service manager to restart it, `sys::service::restart`). The lock and socket go with the old
/// image's descriptors (all close on exec). Run from the runtime, the hub restarts on the version a
/// switch has since put there. Returns only when the new image cannot start.
#[cfg(unix)]
fn restart(_lock: lock::HubLock) -> ExitCode {
    use std::os::unix::process::CommandExt;
    log::info("hub restarting in place", &[]);
    let error = match crate::sys::install::running_exe() {
        Ok(exe) => std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .exec()
            .to_string(),
        Err(e) => e,
    };
    refuse(&format!("cataly hub: restart: {error}"));
    ExitCode::from(exit::FAILED)
}

#[cfg(windows)]
fn restart(lock: lock::HubLock) -> ExitCode {
    if crate::sys::service::supervised() {
        return ExitCode::from(RESTART);
    }
    // The next process must be able to acquire the single-instance lock before serving clients.
    drop(lock);
    let result = crate::sys::install::restart_exe()
        .and_then(|exe| spawn_successor(&exe, None).map_err(|e| e.to_string()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            refuse(&format!("cataly hub: restart: {error}"));
            ExitCode::from(exit::FAILED)
        }
    }
}

#[cfg(windows)]
fn spawn_successor(exe: &std::path::Path, version: Option<&str>) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(exe);
    if let Some(version) = version {
        command.env(crate::sys::install::RUNTIME_SYNCED, version);
    }
    command
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
}

fn prepare_runtime(paths: &Paths) -> Result<bool, String> {
    for dir in [&paths.logs_dir, &paths.files_dir, &paths.runtime_dir] {
        ensure_private_dir(dir).map_err(|error| error.to_string())?;
    }
    log::to_file(paths.hub_log()).map_err(|error| format!("hub log: {error}"))?;
    catch_up_runtime()
}

/// Repair a stale runtime or move a direct macOS launch onto the verified runtime (at the same
/// PID on Unix) before serving.
fn catch_up_runtime() -> Result<bool, String> {
    let Some(behind) = crate::sys::install::runtime_behind()? else {
        return Ok(false);
    };
    log::info(
        "starting the active hub executable",
        &[("version", &behind.version)],
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let error = std::process::Command::new(&behind.run)
            .args(std::env::args_os().skip(1))
            .env(crate::sys::install::RUNTIME_SYNCED, &behind.version)
            .exec();
        Err(format!("verified hub executable did not start: {error}"))
    }
    #[cfg(windows)]
    {
        if crate::sys::service::supervised() {
            return Err("the active service release changed while starting".into());
        }
        spawn_successor(&behind.run, Some(&behind.version))
            .map(|()| true)
            .map_err(|e| format!("verified hub executable did not start: {e}"))
    }
}

/// Signal handlers first (an early TERM is still graceful), then the control socket. `Err` is the
/// exit status after the refusal was reported.
fn open(paths: &Paths) -> Result<(Signals, Arc<socket::Listener>), u8> {
    let signals = Signals::install().map_err(|e| {
        refuse(&format!("cataly hub: signal handlers: {e}"));
        exit::FAILED
    })?;
    match socket::bind(&paths.socket) {
        Ok(l) => Ok((signals, Arc::new(l))),
        Err(socket::BindError::Live) => {
            refuse(&format!(
                "cataly hub is already running (socket {} answers)",
                paths.socket.display()
            ));
            Err(exit::ALREADY_RUNNING)
        }
        Err(e) => {
            refuse(&format!("cataly hub: {e}"));
            Err(exit::FAILED)
        }
    }
}

/// Where the lead's stream jobs run (WS req. 71, the lead's working directory): `[cataly] cwd`, else
/// the folder the lead's anchored session recorded (where it resumes), else the one a new session
/// gets, else `/`.
async fn stream_cwd(config: &Config, store: &Store) -> std::path::PathBuf {
    let lead = config.lead.as_ref();
    if let Some(cwd) = lead.and_then(|l| l.cwd.clone()) {
        return cwd;
    }
    let pin = lead.and_then(|l| l.session_id.clone());
    let recorded = match store.read(move |r| r.lead_target(pin.as_deref())).await {
        Ok(selected) => selected.row.map(|row| std::path::PathBuf::from(row.cwd)),
        Err(e) => {
            log::warn("lead folder for stream jobs", &[("error", &e)]);
            None
        }
    };
    recorded
        .or_else(crate::config::session::default_lead_cwd)
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
}

#[allow(clippy::too_many_lines)]
async fn serve(paths: &Paths, config: Config, store: Store) -> u8 {
    let (signals, listener) = match open(paths) {
        Ok(opened) => opened,
        Err(code) => return code,
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (supervisor, mut exit_rx) = Supervisor::new(Policy::HUB, shutdown_rx.clone());
    let job_count = config.jobs.len();
    let (config_tx, config_rx) = watch::channel(Arc::new(config));
    let omp = Omp::new();
    let files = Files {
        dir: paths.files_dir.clone(),
        update_log: paths.logs_dir.join("update.log"),
        config_file: paths.config_file.clone(),
    };
    let ctx = Ctx::new(
        store.clone(),
        config_tx,
        files,
        Arc::clone(&omp),
        shutdown_rx.clone(),
    );
    let jobs = match Jobs::start(ctx, &supervisor).await {
        Ok(jobs) => jobs,
        Err(e) => {
            refuse(&format!("cataly hub: job recovery: {e}"));
            #[cfg(unix)]
            let _ = std::fs::remove_file(&paths.socket);
            return exit::FAILED;
        }
    };
    let returning = match to_lead::prepare(&store).await {
        Ok(returning) => returning,
        Err(error) => {
            refuse(&format!("cataly hub: event cursor: {error}"));
            return exit::FAILED;
        }
    };
    let release_layout = Layout::of_running().ok();
    let restart_notice = match store
        .lead(crate::store::lead::LeadWrite::DispatchRestartFollowUps)
        .await
    {
        Ok(crate::store::lead::LeadDone::Count(0)) if returning => {
            if crate::jobs::update::version_changed(&jobs, release_layout.as_ref()).await {
                RestartNotice::VersionChange
            } else {
                RestartNotice::Restart
            }
        }
        // A recorded follow-up already wakes the lead and has its own original reply route.
        Ok(_) => RestartNotice::Quiet,
        Err(error) => {
            refuse(&format!("cataly hub: restart follow-ups: {error}"));
            return exit::FAILED;
        }
    };
    // An npm or Bun install has no installer of its own to link the bridge into OMP: the hub
    // links its package's extension before any session starts.
    if let Some(package) = crate::sys::package::Package::of_running()
        && let Err(e) = package.link_extension()
    {
        log::warn("bridge link", &[("error", &e)]);
    }
    let links = Arc::new(crate::host::bridge::Links::default());
    let lead_cwd = stream_cwd(&Arc::clone(&config_rx.borrow()), &store).await;
    let workers = crate::worker::link::Workers::new(
        config_rx.clone(),
        &paths.config_file,
        paths.state_dir.clone(),
        paths.logs_dir.clone(),
        store.clone(),
    );
    {
        let (workers, stop) = (Arc::clone(&workers), shutdown_rx.clone());
        supervisor.spawn("workers", move || Arc::clone(&workers).run(stop.clone()));
    }
    let streams = streams::Streams::new(
        jobs.clone(),
        store.clone(),
        lead_cwd,
        paths.files_dir.clone(),
        shutdown_rx.clone(),
    );
    let timers = timers::Timers::new(jobs.clone(), store.clone());
    {
        let (timers, stop) = (Arc::clone(&timers), shutdown_rx.clone());
        supervisor.spawn("timers", move || Arc::clone(&timers).run(stop.clone()));
    }
    {
        let (store, jobs, stop) = (store.clone(), jobs.clone(), shutdown_rx.clone());
        supervisor.spawn("promises", move || {
            crate::relay::promise::run(store.clone(), jobs.clone(), stop.clone())
        });
    }
    let decisions = decisions::Decisions::new(jobs.clone(), store.clone());
    {
        let (decisions, stop) = (Arc::clone(&decisions), shutdown_rx.clone());
        supervisor.spawn("decisions", move || {
            Arc::clone(&decisions).run(stop.clone())
        });
    }
    release_doubt_holds(&store).await;
    // Debug builds only: the hub wires the panel's people once the panel waits for them, as a
    // loaded host may.
    #[cfg(debug_assertions)]
    if crate::sys::fault::named("people_late") {
        jobs.ctx().ops.asked().await;
    }
    {
        let (jobs, state, stop) = (jobs.clone(), paths.state_dir.clone(), shutdown_rx.clone());
        supervisor.spawn("superkit", move || {
            crate::omp::superkit::run(jobs.clone(), state.clone(), stop.clone())
        });
    }
    let (lead, lanes, agent_start, relays) = sessions(
        paths,
        &jobs,
        &omp,
        &config_rx,
        &store,
        &supervisor,
        &shutdown_rx,
        &links,
        &workers,
        restart_notice,
    );
    let hub = Arc::new(Hub {
        paths: paths.clone(),
        started_ms: now_ms(),
        store: store.clone(),
        jobs: jobs.clone(),
        control_latency: Latency::default(),
        dedupe: Dedupe::new(),
        shutdown: shutdown_rx.clone(),
        supervisor: supervisor.clone(),
        lead: Arc::clone(&lead),
        lanes: Arc::clone(&lanes),
        agent_start,
        discord: relays.discord,
        telegram: relays.telegram,
        slack: relays.slack,
        links,
        memory: Arc::new(tokio::sync::Semaphore::new(1)),
        workers,
        streams: Arc::clone(&streams),
        timers,
        decisions,
        phone: phone::Phone::new(&paths.state_dir),
        #[cfg(feature = "voice")]
        voice: relays.voice,
        ending: owner::Ending::default(),
        reset_in_progress: tokio::sync::Mutex::new(()),
        setup_completion: setup_completion::Completion::default(),
    });
    hub.setup_completion().await;
    {
        // A worker's bridge channels reach the bridge, scoped to that worker's lanes (design 2.5).
        let weak = Arc::downgrade(&hub);
        hub.workers.set_hook(Arc::new(move |worker, accepted| {
            if let Some(hub) = weak.upgrade() {
                tokio::spawn(bridge::from_worker(hub, worker, accepted.stream));
            }
        }));
    }
    {
        let (hub, listener) = (Arc::clone(&hub), Arc::clone(&listener));
        supervisor.spawn("control", move || {
            socket::serve(Arc::clone(&hub), Arc::clone(&listener))
        });
    }
    {
        let (hub, stop) = (Arc::clone(&hub), shutdown_rx.clone());
        supervisor.spawn("phone", move || {
            phone::Phone::run(Arc::clone(&hub), stop.clone())
        });
    }
    spawn_lead_tasks(&hub, &supervisor, &shutdown_rx);
    spawn_release_tasks(&hub, &supervisor, &shutdown_rx, release_layout);
    streams.resume().await;
    let heartbeat = spawn_background(&supervisor, paths, omp, config_rx, &store, &shutdown_rx);
    #[cfg(unix)]
    let notifier = Arc::new(Notifier::from_env());
    let marker = paths.stall_marker();
    if let Err(e) = start_detector(
        heartbeat,
        #[cfg(unix)]
        Arc::clone(&notifier),
        marker.clone(),
    ) {
        log::warn("stall detector not started", &[("error", &e)]);
    }
    announce(&jobs, &marker, job_count).await;
    #[cfg(unix)]
    notifier.ready();
    log::info(
        "hub ready",
        &[("socket", &paths.socket.display()), ("jobs", &job_count)],
    );

    let code = wait_for_stop(&hub, signals, &mut exit_rx).await;
    #[cfg(unix)]
    notifier.stopping();
    log::info("hub stopping", &[("status", &code)]);
    let _ = shutdown_tx.send(true);
    // The lead closes cleanly so the next start resumes the same session (check 12). Beside it,
    // each relay's part try under way ends with its outcome stored.
    tokio::join!(lead.shutdown(), tries_ended(&hub));
    // Lanes end their input; the next hub brings them back on their files (decision 9).
    lanes.shutdown().await;
    // Then the worker connections: a worker closes what is left of its lanes when its stream ends.
    hub.workers.shutdown().await;
    // Running job children get TERM, then KILL after the grace; their real end is recorded.
    jobs.drain(KILL_GRACE * 2 + Duration::from_secs(2)).await;
    // A voice call, told to stop with the rest, finishes its accounting while the store is open.
    #[cfg(feature = "voice")]
    hub.voice.wound_down().await;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&paths.socket);
    code
}

/// Waits, within the lead's close budget, for each relay's part try under way, so the exit cuts
/// none (DISC-OUT req. 27); one still going then stays in doubt, as after a crash.
async fn tries_ended(hub: &Hub) {
    let relays = [
        (crate::relay::discord::intake::NAME, &hub.discord),
        (crate::relay::telegram::NAME, &hub.telegram),
        (crate::relay::slack::NAME, &hub.slack),
    ];
    let ended = async {
        for (name, relay) in relays {
            relay.tries_ended(name).await;
        }
    };
    if tokio::time::timeout(crate::host::lead::STOP_BUDGET, ended)
        .await
        .is_err()
    {
        log::warn(
            "the stop cut an answer part being posted; it stays in doubt",
            &[],
        );
    }
}

/// The intake state of each relay.
pub(crate) struct RelayShares {
    discord: Arc<crate::relay::intake::Shared>,
    telegram: Arc<crate::relay::intake::Shared>,
    slack: Arc<crate::relay::intake::Shared>,
    #[cfg(feature = "voice")]
    voice: Arc<voice::Voice<Hosted>>,
}

/// What `sessions` starts: the lead, the lanes, the `agent_start` ring and the relays' shared state.
type Sessions = (
    Arc<Lead<Hosted>>,
    Arc<crate::lanes::Lanes<Hosted>>,
    Latency,
    RelayShares,
);

/// The lead, the lanes and Discord intake, each under its supervised task; returns the lead, the
/// lanes, the `agent_start` latency ring and intake's shared state.
#[allow(clippy::too_many_arguments)]
fn sessions(
    paths: &Paths,
    jobs: &Jobs,
    omp: &Arc<Omp>,
    config: &watch::Receiver<Arc<Config>>,
    store: &Store,
    supervisor: &Supervisor,
    shutdown: &watch::Receiver<bool>,
    links: &Arc<crate::host::bridge::Links>,
    workers: &Arc<crate::worker::link::Workers>,
    restart_notice: RestartNotice,
) -> Sessions {
    let agent_start = Latency::default();
    let events = hub_events(jobs);
    workers.set_events(Arc::clone(&events));
    let lead = Lead::new(LeadEnv {
        config: config.clone(),
        omp: Arc::clone(omp),
        bridge_link: Arc::new(crate::omp::extension::check),
        events: Arc::clone(&events),
        store: store.clone(),
        state_dir: paths.state_dir.clone(),
        make: runtime(paths, &agent_start, links, store),
    });
    {
        let (lead, stop) = (Arc::clone(&lead), shutdown.clone());
        supervisor.spawn("lead", move || Arc::clone(&lead).run(stop.clone()));
    }
    let lanes = lanes(
        paths,
        jobs,
        omp,
        config,
        store,
        &agent_start,
        &events,
        links,
        &lead,
    );
    {
        let (lanes, stop) = (Arc::clone(&lanes), shutdown.clone());
        supervisor.spawn("lanes", move || {
            Arc::clone(&lanes).run(stop.clone(), restart_notice)
        });
    }
    #[cfg(feature = "voice")]
    let (voice, tap) = voice_task(
        paths,
        jobs,
        (&lead, &lanes),
        config,
        store,
        supervisor,
        shutdown,
    );
    #[cfg(not(feature = "voice"))]
    let tap = None;
    // The panel's last fact: its first pass waits for these, after the voice's.
    ops_people(jobs, &lead, &lanes, workers);
    let discord = discord(
        paths,
        jobs,
        (&lead, &lanes),
        &events,
        config,
        store,
        (supervisor, tap),
        shutdown,
    );
    let env = Arc::new(crate::relay::intake::Env {
        config: config.clone(),
        store: store.clone(),
        lead: Arc::clone(&lead),
        lanes: Arc::clone(&lanes),
        events: Arc::clone(&events),
        spill_dir: paths.files_dir.join("relay"),
        config_file: paths.config_file.clone(),
    });
    let telegram = Arc::new(crate::relay::intake::Shared::default());
    {
        let (task, env, stop) = (Arc::clone(&telegram), Arc::clone(&env), shutdown.clone());
        supervisor.spawn("telegram", move || {
            crate::relay::telegram::run(Arc::clone(&task), Arc::clone(&env), stop.clone())
        });
    }
    let slack = Arc::new(crate::relay::intake::Shared::default());
    {
        let (task, stop) = (Arc::clone(&slack), shutdown.clone());
        supervisor.spawn("slack", move || {
            crate::relay::slack::run(Arc::clone(&task), Arc::clone(&env), stop.clone())
        });
    }
    (
        lead,
        lanes,
        agent_start,
        RelayShares {
            discord,
            telegram,
            slack,
            #[cfg(feature = "voice")]
            voice,
        },
    )
}

/// The voice task and its tap on the Discord Gateway connection (DESIGN 5.2).
#[cfg(feature = "voice")]
fn voice_task(
    paths: &Paths,
    jobs: &Jobs,
    (lead, lanes): (&Arc<Lead<Hosted>>, &Arc<crate::lanes::Lanes<Hosted>>),
    config: &watch::Receiver<Arc<Config>>,
    store: &Store,
    supervisor: &Supervisor,
    shutdown: &watch::Receiver<bool>,
) -> (
    Arc<voice::Voice<Hosted>>,
    Option<Arc<crate::relay::discord::tap::Tap>>,
) {
    let (ops_tx, ops) = mpsc::channel(16);
    let (rest_jobs, rest_config) = (jobs.clone(), config.clone());
    let voice = voice::Voice::new(
        config.clone(),
        paths.config_file.clone(),
        crate::host::voice::HubVoice {
            store: store.clone(),
            lead: Arc::clone(lead),
            lanes: Arc::clone(lanes),
            config: config.clone(),
            rest: Arc::new(move || rest_jobs.ctx().discord(&rest_config.borrow())),
            ops: ops_tx,
            codex_call: None,
        },
    );
    let tap = voice.tap(ops);
    let panel_voice = Arc::clone(&voice);
    jobs.ctx().ops.set_voice(Arc::new(move || {
        let voice = Arc::clone(&panel_voice);
        Box::pin(async move { voice.summary().await })
    }));
    let (task, stop) = (Arc::clone(&voice), shutdown.clone());
    supervisor.spawn("voice", move || Arc::clone(&task).run(stop.clone()));
    (voice, Some(tap))
}

/// How the hub starts a session (DESIGN 4.1-4.3); the lead and every lane use it. A new session
/// runs on the config's runtime, a resumed one on the runtime it was started with (HOST req. 91).
fn runtime(
    paths: &Paths,
    agent_start: &Latency,
    links: &Arc<crate::host::bridge::Links>,
    store: &Store,
) -> crate::host::lead::Factory<Hosted> {
    let (state, socket, logs, spill) = (
        paths.state_dir.clone(),
        paths.socket.clone(),
        paths.logs_dir.join("sessions"),
        paths.files_dir.join("tern"),
    );
    let agent_start = agent_start.clone();
    let links = Arc::clone(links);
    let store = store.clone();
    Box::new(move |config: &Config, exe: &Path, kind: RuntimeKind| {
        if kind == RuntimeKind::Tern {
            return Hosted::Tern(crate::host::tern::Tern {
                program: crate::omp::resolve(&config.sessions.tern),
                block_session: config.sessions.tern_session.clone(),
                omp: exe.to_path_buf(),
                state: state.clone(),
                socket: socket.clone(),
                spill: spill.clone(),
                extra_flags: config.sessions.extra_flags.clone(),
                agent_start: agent_start.clone(),
                links: Arc::clone(&links),
                store: store.clone(),
            });
        }
        Hosted::Headless(Headless {
            exe: exe.to_path_buf(),
            state: state.clone(),
            socket: socket.clone(),
            logs: logs.clone(),
            credentials: config.sessions.credentials.clone(),
            extra_flags: config.sessions.extra_flags.clone(),
            spend_phrases: config.sessions.spend_phrases.clone(),
            agent_start: agent_start.clone(),
            links: Arc::clone(&links),
            store: store.clone(),
        })
    })
}

/// The lanes (milestone 3a) with their oversight task.
#[allow(clippy::too_many_arguments)]
fn lanes(
    paths: &Paths,
    jobs: &Jobs,
    omp: &Arc<Omp>,
    config: &watch::Receiver<Arc<Config>>,
    store: &Store,
    agent_start: &Latency,
    events: &Events,
    links: &Arc<crate::host::bridge::Links>,
    lead: &Arc<Lead<Hosted>>,
) -> Arc<crate::lanes::Lanes<Hosted>> {
    let (rest, lead, nudged) = (jobs.clone(), Arc::clone(lead), Arc::clone(lead));
    crate::lanes::Lanes::new(crate::lanes::Env {
        config: config.clone(),
        omp: Arc::clone(omp),
        store: store.clone(),
        state_dir: paths.state_dir.clone(),
        events: Arc::clone(events),
        event_stream: jobs.stream().clone(),
        make: runtime(paths, agent_start, links, store),
        bridge_link: Arc::new(crate::omp::extension::check),
        lead_live: Arc::new(move || lead.snapshot().is_some()),
        lead_nudge: Arc::new(move || nudged.nudge()),
        threads: Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(move |config: &Config| rest.ctx().discord(config)),
        )),
    })
}

/// The lead and the lanes as the ops panel shows them.
fn ops_people(
    jobs: &Jobs,
    lead: &Arc<Lead<Hosted>>,
    lanes: &Arc<crate::lanes::Lanes<Hosted>>,
    workers: &Arc<crate::worker::link::Workers>,
) {
    let (lead, lanes, workers) = (Arc::clone(lead), Arc::clone(lanes), Arc::clone(workers));
    let wired = jobs.clone();
    jobs.ctx().ops.set_people(Arc::new(move || {
        let (lead, lanes, jobs) = (Arc::clone(&lead), Arc::clone(&lanes), wired.clone());
        let views = workers.list();
        Box::pin(async move { panel_people(&lead.view().await, &lanes, views, &jobs).await })
    }));
}

/// People facts rendered by both the panel and the unified status.
async fn panel_people(
    view: &crate::host::lead::View,
    lanes: &crate::lanes::Lanes<Hosted>,
    workers: Vec<crate::worker::link::View>,
    jobs: &Jobs,
) -> crate::jobs::ops::render::People {
    use crate::jobs::ops::render::{LeadState, People, WorkerLine};
    let counts = lanes.ops_counts().await;
    let board = jobs.ctx().config.borrow().decisions.is_some();
    let decisions = if board {
        decisions::Decisions::count(&jobs.ctx().store).await
    } else {
        None
    };
    // A worker's lanes are its open lane records, lost ones included.
    let workers = workers
        .into_iter()
        .map(|view| {
            let (lanes, lost) = counts.workers.get(&view.name).copied().unwrap_or_default();
            WorkerLine { view, lanes, lost }
        })
        .collect();
    let state = LeadState::of(view.session.as_ref(), view.phase, view.recovering);
    // The lead counts as live exactly as the lanes' session cap counts it.
    let mut models: Vec<String> = view
        .session
        .as_ref()
        .map(|s| s.model.clone().unwrap_or_else(|| s.requested_model.clone()))
        .into_iter()
        .collect();
    models.extend(counts.models);
    // On a fallback the panel names the configured model first, then the fallback.
    let fallback = view.session.as_ref().and_then(|s| s.fallback.clone());
    let model = view.session.as_ref().and_then(|s| {
        if fallback.is_some() {
            Some(s.requested_model.clone())
        } else {
            s.model.clone()
        }
    });
    People {
        lead: state,
        model,
        fallback,
        running: counts.running,
        waiting: counts.waiting,
        models,
        workers,
        work: counts.work,
        work_error: counts.work_error,
        decisions,
    }
}

/// Events to the lead, a supervised task.
fn spawn_lead_tasks(hub: &Arc<Hub>, supervisor: &Supervisor, shutdown: &watch::Receiver<bool>) {
    let (hub, stop) = (Arc::clone(hub), shutdown.clone());
    supervisor.spawn("to-lead", move || {
        to_lead::route(Arc::clone(&hub), stop.clone())
    });
}

/// Events of the lead and the relays, recorded one at a time in the order they were emitted (a task
/// per event could commit `session.stopped` after the `lead.started` that followed it).
fn hub_events(jobs: &Jobs) -> Events {
    let (tx, mut rx) = mpsc::unbounded_channel::<Emit>();
    let jobs = jobs.clone();
    tokio::spawn(async move {
        while let Some(emit) = rx.recv().await {
            if let Err(e) = jobs.hub_event(emit).await {
                log::warn("hub event not recorded", &[("error", &e)]);
            }
        }
    });
    Arc::new(move |emit: Emit| {
        // Closed only when the runtime shuts down.
        let _ = tx.send(emit);
    })
}

/// A hand-off in doubt no longer holds its room: rooms an earlier version held for one are released
/// before intake starts ([`crate::store::relay::RelayWrite::ReleaseDoubts`]); nothing is resent.
async fn release_doubt_holds(store: &Store) {
    use crate::store::relay::{RelayDone, RelayWrite};
    match store.relay(RelayWrite::ReleaseDoubts { only: None }).await {
        Ok(RelayDone::Released(rooms)) => {
            for (relay, room) in rooms {
                log::info(
                    "room held for a hand-off in doubt released",
                    &[("relay", &relay), ("room", &room)],
                );
            }
        }
        Ok(_) => {}
        Err(e) => log::warn("held rooms not released", &[("error", &e)]),
    }
}

/// Discord intake and replies (DESIGN 5.1), a supervised task that idles until the config names the
/// owner and channels.
#[allow(clippy::too_many_arguments)]
fn discord(
    paths: &Paths,
    jobs: &Jobs,
    (lead, lanes): (&Arc<Lead<Hosted>>, &Arc<crate::lanes::Lanes<Hosted>>),
    events: &Events,
    config: &watch::Receiver<Arc<Config>>,
    store: &Store,
    (supervisor, tap): (&Supervisor, Option<Arc<crate::relay::discord::tap::Tap>>),
    shutdown: &watch::Receiver<bool>,
) -> Arc<crate::relay::intake::Shared> {
    use crate::relay::discord::intake::{Env, Shared, run};
    let shared = Arc::new(Shared::default());
    let rest = jobs.clone();
    let env = Arc::new(Env {
        config: config.clone(),
        store: store.clone(),
        lead: Arc::clone(lead),
        lanes: Arc::clone(lanes),
        events: Arc::clone(events),
        rest: Arc::new(move |config: &Config| rest.ctx().discord(config)),
        jobs: jobs.clone(),
        spill_dir: paths.files_dir.join("relay"),
        tap,
    });
    let (task, stop) = (Arc::clone(&shared), shutdown.clone());
    supervisor.spawn("discord", move || {
        run(Arc::clone(&task), Arc::clone(&env), stop.clone())
    });
    shared
}

/// The OMP probe, the heartbeat and store maintenance; returns the heartbeat the stall detector reads.
fn spawn_background(
    supervisor: &Supervisor,
    paths: &Paths,
    omp: Arc<Omp>,
    config: watch::Receiver<Arc<Config>>,
    store: &Store,
    shutdown: &watch::Receiver<bool>,
) -> Heartbeat {
    {
        // The probe runs after the socket answers, off the start-up path (DESIGN 2.3).
        let stop = shutdown.clone();
        let stderr_log = paths.logs_dir.join("omp-probe.err");
        supervisor.spawn("omp", move || {
            Arc::clone(&omp).watch(config.clone(), stderr_log.clone(), stop.clone())
        });
    }
    let heartbeat = Heartbeat::default();
    {
        let (beat, stop) = (heartbeat.clone(), shutdown.clone());
        supervisor.spawn("heartbeat", move || beat_loop(beat.clone(), stop.clone()));
    }
    {
        let (store, stop) = (store.clone(), shutdown.clone());
        supervisor.spawn("maintenance", move || {
            maintenance(store.clone(), stop.clone())
        });
    }
    heartbeat
}

/// The daily release notice.
fn spawn_release_tasks(
    hub: &Arc<Hub>,
    supervisor: &Supervisor,
    shutdown: &watch::Receiver<bool>,
    layout: Option<Layout>,
) {
    let jobs = hub.jobs.clone();
    let stop = shutdown.clone();
    let hub = Arc::clone(hub);
    let resumed: crate::jobs::update::ResumedView = Arc::new(move || hub.resumed());
    supervisor.spawn("update", move || {
        crate::jobs::update::run(
            jobs.clone(),
            layout.clone(),
            Arc::clone(&resumed),
            stop.clone(),
        )
    });
}

async fn announce(jobs: &Jobs, marker: &Path, job_count: usize) {
    if let Ok(Some(bytes)) = crate::sys::fs::read_private(marker, 256) {
        let at = String::from_utf8_lossy(&bytes).trim().to_string();
        let emit = Emit::new(EventKind::HubStalled, Severity::Warning, false, "hub").with("at", at);
        if jobs.hub_event(emit).await.is_ok() {
            let _ = std::fs::remove_file(marker);
        }
    }
    let emit = Emit::new(EventKind::HubStarted, Severity::Info, false, "hub")
        .with("version", env!("CARGO_PKG_VERSION"))
        .with("jobs", job_count);
    if let Err(e) = jobs.hub_event(emit).await {
        log::warn("start event not recorded", &[("error", &e)]);
    }
}

/// Any failure of the store-writer thread ends the hub with status 70 (DESIGN 2.2).
fn watch_writer(writer: crate::store::WriterHandle) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("cataly-store-watch".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let failure = match writer.join() {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "store writer panicked".to_string(),
            };
            log::error("store writer failed; the hub exits", &[("error", &failure)]);
            std::process::exit(i32::from(exit::INTERNAL));
        })
        .map(drop)
}

fn start_detector(
    heartbeat: Heartbeat,
    #[cfg(unix)] notifier: Arc<Notifier>,
    marker: std::path::PathBuf,
) -> std::io::Result<()> {
    stall::spawn_detector(
        heartbeat,
        #[cfg(unix)]
        notifier,
        STALL_LIMIT,
        Duration::from_secs(1),
        move || {
            log::error(
                "main loop stalled; exiting so the service manager restarts the hub",
                &[],
            );
            let _ = write_atomic(&marker, jiff::Timestamp::now().to_string().as_bytes());
            std::process::exit(i32::from(exit::INTERNAL));
        },
    )
    .map(drop)
}

async fn beat_loop(beat: Heartbeat, mut stop: watch::Receiver<bool>) -> Result<(), String> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tick.tick() => beat.beat(),
            _ = stop.changed() => return Ok(()),
        }
    }
}

async fn maintenance(store: Store, mut stop: watch::Receiver<bool>) -> Result<(), String> {
    let mut wait = MAINTENANCE_FIRST;
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = stop.changed() => return Ok(()),
        }
        let files = store.maintain(now_ms()).await.map_err(|e| e.to_string())?;
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        log::info("store maintenance done", &[("files_removed", &files.len())]);
        wait = MAINTENANCE_EVERY;
    }
}

/// The signals the hub handles, installed before the socket answers so an early TERM is graceful.
struct Signals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hup: tokio::signal::unix::Signal,
    #[cfg(windows)]
    int: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
}

impl Signals {
    #[cfg(unix)]
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    #[cfg(windows)]
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            int: tokio::signal::windows::ctrl_c()?,
            close: tokio::signal::windows::ctrl_close()?,
        })
    }
}

/// Waits for a stop signal, a reload signal (handled in place), or an exit request from the supervisor.
#[cfg(unix)]
async fn wait_for_stop(
    hub: &Hub,
    signals: Signals,
    exit_rx: &mut watch::Receiver<Option<u8>>,
) -> u8 {
    let Signals {
        mut term,
        mut int,
        mut hup,
    } = signals;
    loop {
        tokio::select! {
            _ = term.recv() => return exit::OK,
            _ = int.recv() => return exit::OK,
            _ = hup.recv() => {
                match hub.jobs.reload().await {
                    Ok(_) => hub.setup_completion().await,
                    Err(error) => log::warn("config reload failed", &[("error", &error)]),
                }
            }
            changed = exit_rx.changed() => {
                if changed.is_err() {
                    return exit::INTERNAL;
                }
                if let Some(code) = *exit_rx.borrow() {
                    return code;
                }
            }
        }
    }
}

#[cfg(windows)]
async fn wait_for_stop(
    _hub: &Hub,
    Signals { mut int, mut close }: Signals,
    exit_rx: &mut watch::Receiver<Option<u8>>,
) -> u8 {
    loop {
        tokio::select! {
            _ = int.recv() => return exit::OK,
            _ = close.recv() => return exit::OK,
            changed = exit_rx.changed() => {
                if changed.is_err() {
                    return exit::INTERNAL;
                }
                if let Some(code) = *exit_rx.borrow() {
                    return code;
                }
            }
        }
    }
}
