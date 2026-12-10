//! Helpers that run the real `cataly` binary against a temporary home, state directory and socket.
//! Nothing here touches the user's real Cataly state.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub mod discord;
pub mod github;
pub mod model;
pub mod panel_models;
pub mod release;
pub mod slack;
pub mod telegram;
#[path = "../../src/sys/tree.rs"]
pub mod tree;

pub const BIN: &str = env!("CARGO_BIN_EXE_cataly");

/// `limit` stretched by `CATALY_TEST_PATIENCE` (a whole factor, default 1), which CI sets on the
/// slower macOS runners. Only the time a test waits for something to happen grows: what it waits
/// for, and every measured bound a test asserts, stay as they are.
pub fn patience(limit: Duration) -> Duration {
    let factor = std::env::var("CATALY_TEST_PATIENCE")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|f| *f >= 1)
        .unwrap_or(1);
    limit * factor
}

/// Runs `cmd` to its end. Linux refuses to start a program while any process holds it open for
/// writing ("Text file busy"), and a program this test process wrote a moment ago (an installed
/// fake) can be held so by a child another test thread is starting, until that child's exec closes
/// its copy of the descriptor. Such a start is retried for up to 2 s.
pub fn output_of(cmd: &mut Command) -> Output {
    let deadline = Instant::now() + patience(Duration::from_secs(2));
    loop {
        match cmd.output() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            out => return out.unwrap(),
        }
    }
}

/// The disabled pressure fixture in the default hub test configuration.
pub const ADMISSION: &str = "\n[jobs.test-admission]\nkind = \"pressure\"\nenabled = false\n\
    min_free_memory = 0\nmin_free_disk_gb = 0\n";

/// A fresh path `/tmp/<prefix>-<pid>-<n>`, short because socket paths have a 103-byte limit on
/// macOS. Whatever an earlier process of the same PID left there is removed.
pub fn unique_root(prefix: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let root = PathBuf::from(format!(
        "/tmp/{prefix}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    tree::make_writable_and_remove(&root).unwrap();
    root
}

/// A `unique_root` directory, created owner-only and released when the guard drops.
pub struct TempRoot(PathBuf);

impl TempRoot {
    pub fn new(prefix: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = unique_root(prefix);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        Self(root)
    }
}

impl std::ops::Deref for TempRoot {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        tree::release(&self.0);
    }
}

/// A hub sandbox under a `unique_root`. Dropping it stops the hub and every block it left, then
/// releases the root.
pub struct TestHub {
    pub root: PathBuf,
    pub child: Option<Child>,
    /// Extra environment for the hub and CLI processes.
    pub env: Vec<(String, PathBuf)>,
}

impl TestHub {
    /// Makes the lead answer only with its tool (`[lead] answers = "tool"`) in the written config.
    pub fn tool_answers(&self) {
        let config = std::fs::read_to_string(self.config_path()).unwrap();
        self.write_config(&config.replace("[lead]\n", "[lead]\nanswers = \"tool\"\n"));
    }

    pub fn new(config: &str) -> Self {
        let root = unique_root("cy");
        for dir in ["home", "config/cataly", "state", "run"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let hub = Self {
            root,
            child: None,
            env: Vec::new(),
        };
        hub.write_config(config);
        hub
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config/cataly/config.toml")
    }

    pub fn socket(&self) -> PathBuf {
        self.root.join("run/cataly/hub.sock")
    }

    pub fn state(&self) -> PathBuf {
        self.root.join("state/cataly")
    }

    /// Writes the config file with mode 0600, replacing it. Unless the test names its own
    /// pressure job, keep the default disabled pressure fixture.
    pub fn write_config(&self, text: &str) {
        let path = self.config_path();
        let _ = std::fs::remove_file(&path);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(Self::sandbox_config(text).as_bytes()).unwrap();
    }

    /// The exact bytes the fixture writes, also used by rollback's simulated earlier reader.
    pub fn sandbox_config(text: &str) -> String {
        // Keep release calls out of the loopback suites, including stock OMP tests in release builds.
        let mut config = if text.contains("superkit_auto_update") {
            text.to_string()
        } else if let Some((before, after)) = text.split_once("[sessions]")
            && let Some((header_tail, settings)) = after.split_once('\n')
        {
            format!("{before}[sessions]{header_tail}\nsuperkit_auto_update = false\n{settings}")
        } else {
            format!("{text}\n[sessions]\nsuperkit_auto_update = false\n")
        };
        if !text.contains("kind = \"pressure\"") {
            config.push_str(ADMISSION);
        }
        config
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = self.sandboxed(BIN);
        cmd.args(args);
        cmd
    }

    /// `program` with the sandbox's environment.
    fn sandboxed(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", path_without_omp())
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"));
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
        cmd
    }

    /// Links this binary's bridge into the sandbox's OMP agent directory, as an install does: the
    /// file `cataly extension` prints, under `<root>/bridge`, linked from `extensions/cataly.ts`.
    /// Returns the link.
    pub fn link_bridge(&self) -> PathBuf {
        let printed = self.command(&["extension"]).output().unwrap();
        assert!(printed.status.success(), "{printed:?}");
        let file = self.root.join("bridge/cataly.ts");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &printed.stdout).unwrap();
        let agent = self
            .env
            .iter()
            .find(|(k, _)| k == "PI_CODING_AGENT_DIR")
            .map_or_else(|| self.root.join("home/.omp/agent"), |(_, v)| v.clone());
        let link = agent.join("extensions/cataly.ts");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        // An installed link (`cataly install` made it) is the real thing; it stays. A link left
        // dangling by an earlier hub of the same agent directory, whose root is gone, is replaced.
        if std::fs::metadata(&link).is_err() {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&file, &link).unwrap();
        }
        link
    }

    /// Starts the hub process after linking the bridge into the sandbox's OMP agent directory
    /// (DESIGN 12.2 C19: sessions start only with the link in place). A killed test runs no `Drop`,
    /// so the hub is started by a shell that leaves a poller behind and execs it (same PID): the
    /// poller sends the hub TERM once this test process is gone, and ends with the hub.
    pub fn spawn_hub(&self) -> Child {
        self.link_bridge();
        let watch = "t=$PPID h=$$; (while kill -0 $t && kill -0 $h; do sleep 1; done; kill -TERM $h) \
                     >/dev/null 2>&1 & exec \"$0\" \"$@\"";
        self.sandboxed("/bin/sh")
            .args(["-c", watch, BIN, "hub"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Starts the hub and waits until `status` answers; returns the time that took.
    pub fn start(&mut self) -> Duration {
        let started = Instant::now();
        self.child = Some(self.spawn_hub());
        self.wait_ready();
        started.elapsed()
    }

    pub fn wait_ready(&self) {
        let limit = patience(Duration::from_secs(10));
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if self
                .try_request(r#"{"v":1,"id":1,"method":"status"}"#)
                .is_some_and(|r| r.contains("\"ok\""))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("hub did not answer within {limit:?}");
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    pub fn cli(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    /// Runs the CLI and parses its `--json` stdout.
    pub fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    pub fn try_request(&self, line: &str) -> Option<String> {
        let mut stream = UnixStream::connect(self.socket()).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        stream.write_all(line.as_bytes()).ok()?;
        stream.write_all(b"\n").ok()?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).ok()?;
        Some(reply)
    }

    /// One raw request line, one parsed reply.
    pub fn request(&self, line: &str) -> serde_json::Value {
        serde_json::from_str(&self.try_request(line).expect("no reply")).unwrap()
    }

    /// Calls the owner protocol, including operations that wait for a session to start. A hub that
    /// closes the connection without a reply (a crash point fired) is an error, as the CLI reports it.
    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut stream = UnixStream::connect(self.socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(240)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = json!({"v": 1, "id": 1, "method": method});
        request["params"] = params;
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        match BufReader::new(stream).read_line(&mut line) {
            Ok(0) => return Err("the hub closed the connection without a reply".into()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                return Err(format!(
                    "the hub closed the connection without a reply: {e}"
                ));
            }
            Err(e) => panic!("no reply from the hub: {e}"),
        }
        let response: Value = serde_json::from_str(&line).unwrap();
        match response.get("ok") {
            Some(value) => Ok(value.clone()),
            None => Err(response["err"]["message"].as_str().unwrap().to_owned()),
        }
    }

    pub fn signal(&self, sig: &str) {
        let status = Command::new("kill")
            .args([sig, &self.pid().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Sends TERM and waits for the exit status.
    pub fn stop(&mut self) -> std::process::ExitStatus {
        self.signal("-TERM");
        self.wait_exit(Duration::from_secs(20))
    }

    /// Kills the hub with SIGKILL: no clean-up runs.
    pub fn crash(&mut self) {
        self.signal("-KILL");
        self.wait_exit(Duration::from_secs(5));
    }

    pub fn wait_exit(&mut self, limit: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().unwrap();
        let deadline = Instant::now() + patience(limit);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                self.child = None;
                return status;
            }
            assert!(Instant::now() < deadline, "hub did not exit in time");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Polls `f` every 20 ms until it returns `Some`, for at most `limit`.
    #[track_caller]
    #[allow(clippy::unused_self)]
    pub fn until<T>(&self, limit: Duration, mut f: impl FnMut() -> Option<T>) -> T {
        let limit = patience(limit);
        let deadline = Instant::now() + limit;
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(
                Instant::now() < deadline,
                "condition not met within {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Every stored event, oldest first (`events --json` prints one JSON object per line).
    pub fn events(&self) -> Vec<serde_json::Value> {
        let out = self.cli(&["events", "--after", "0", "--limit", "1000", "--json"]);
        assert!(
            out.status.success(),
            "events failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    pub fn event_kinds(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }

    pub fn job(&self, name: &str) -> serde_json::Value {
        let list = self.json(&["status", "jobs", "--json"]);
        list["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == name)
            .cloned()
            .expect("job listed")
    }

    /// Copies `tests/support/fake-<name>` to `<root>/bin/<name>` with its data directory
    /// `<root>/bin/<name>-data`, which holds only `owner`: this test process's PID, which work a fake
    /// leaves running (the Tern stand-in's blocks) must not outlive. Returns the executable's path.
    pub fn install_fake(&self, name: &str) -> PathBuf {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/support")
            .join(format!("fake-{name}"));
        let bin = self.root.join("bin");
        let data = bin.join(format!("{name}-data"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("owner"), std::process::id().to_string()).unwrap();
        let target = bin.join(name);
        std::fs::copy(&source, &target).unwrap();
        std::fs::set_permissions(&target, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        target
    }

    /// Writes (or with `None` removes) a fixture file of an installed fake.
    pub fn fixture(&self, fake: &str, file: &str, text: Option<&str>) {
        let path = self
            .root
            .join("bin")
            .join(format!("{fake}-data"))
            .join(file);
        match text {
            Some(t) => std::fs::write(path, t).unwrap(),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Writes an owner-only file (a token file, for example).
    pub fn private_file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.root.join(name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
        path
    }

    /// The CLI with `args`, started by a shell that sets `umask` first.
    pub fn umask_command(&self, umask: &str, args: &[&str]) -> Command {
        let mut cmd = self.sandboxed("/bin/sh");
        cmd.arg("-c")
            .arg(format!("umask {umask}; exec \"$0\" \"$@\""))
            .arg(BIN)
            .args(args);
        cmd
    }

    /// Runs the CLI with `args` and `umask 0002` on a pseudo-terminal, as the owner does. Each step
    /// waits for its text in the output since the previous step, then runs its action, whose
    /// answer (if any) is typed. Returns the exit status and everything the terminal showed.
    pub fn pty(
        &self,
        args: &[&str],
        steps: Vec<Step<'_>>,
        limit: Duration,
    ) -> (Option<i32>, String) {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use std::io::Read as _;
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        let mut cmd = self.umask_command("0002", args);
        cmd.stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        let mut child = cmd.spawn().unwrap();
        // The terminal reads end once the child and every copy of its side are gone.
        drop(cmd);
        let mut writer = std::fs::File::from(master);
        let mut reader = writer.try_clone().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut steps = steps.into_iter();
        let mut next = steps.next();
        let mut shown = String::new();
        let mut from = 0;
        let deadline = Instant::now() + patience(limit);
        loop {
            let done = child.try_wait().unwrap();
            while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(30)) {
                shown.push_str(&String::from_utf8_lossy(&chunk));
            }
            while let Some((expect, act)) = next.as_mut() {
                let Some(at) = shown[from..].find(*expect) else {
                    break;
                };
                from += at + expect.len();
                if let Some(answer) = act() {
                    writer.write_all(answer.as_bytes()).unwrap();
                }
                next = steps.next();
            }
            if let Some(status) = done {
                return (status.code(), shown);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("no exit within {limit:?}:\n{shown}");
            }
        }
    }

    /// One dry tick of a job: the reply's events.
    pub fn run_job(&self, name: &str) -> Vec<serde_json::Value> {
        self.json(&["job", "run", name, "--json"])["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// One dry tick of a job: the kinds of its events.
    pub fn tick(&self, name: &str) -> Vec<String> {
        self.run_job(name)
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }

    /// The process groups the Tern stand-in recorded for its blocks: each wrapper's and its
    /// program's.
    fn block_groups(&self) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir(self.root.join("bin/tern-data")) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let block = p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("block-"));
                block && p.extension().is_some_and(|x| x == "pid" || x == "omp")
            })
            .filter_map(|p| std::fs::read_to_string(p).ok()?.trim().parse().ok())
            .collect()
    }

    /// Every process whose command line names this sandbox, as `PID command line`.
    fn sandbox_processes(&self) -> Vec<(u32, String)> {
        let mark = format!("{}/", self.root.display());
        let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,args="]).output() else {
            eprintln!("ps did not run: processes of {mark} not checked");
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains(&mark))
            .filter_map(|l| {
                let (pid, args) = l.trim_start().split_once(' ')?;
                Some((pid.parse().ok()?, args.trim().to_string()))
            })
            .collect()
    }

    /// Ends the Tern stand-in's blocks (TERM to each recorded process group, KILL after 5 s); then
    /// whatever still runs with this sandbox on its command line 2 s later is killed, waited for
    /// (the sandbox is removed next) and returned.
    fn end_blocks(&self) -> Vec<String> {
        let groups = self.block_groups();
        let signal = |sig: &str| {
            for g in &groups {
                let _ = Command::new("kill")
                    .args([sig, "--", &format!("-{g}"), &g.to_string()])
                    .stderr(Stdio::null())
                    .status();
            }
        };
        let alive = |g: &u32| {
            Command::new("kill")
                .args(["-0", "--", &format!("-{g}")])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        signal("-TERM");
        let deadline = Instant::now() + Duration::from_secs(5);
        while groups.iter().any(alive) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        signal("-KILL");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut left = self.sandbox_processes();
        while !left.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            left = self.sandbox_processes();
        }
        if !left.is_empty() {
            for (pid, _) in &left {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while !self.sandbox_processes().is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        left.into_iter().map(|(p, a)| format!("{p} {a}")).collect()
    }
}

/// Stops a still-running hub with TERM first so it closes its OMP children (a KILL would orphan them
/// with the sandbox as their home), then KILL after 10 s; ends the Tern stand-in's blocks, which
/// outlive a hub as Tern's do; then removes the whole sandbox, including any OMP agent directory
/// under it. Runs on test failure too, and then first prints the end of the hub log, so a failure on
/// CI shows what the hub did. A process still running with the sandbox on its command line fails the
/// test (it is killed first).
impl Drop for TestHub {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let left = self.end_blocks();
        if std::thread::panicking() {
            let log =
                std::fs::read_to_string(self.state().join("logs/hub.log")).unwrap_or_default();
            let lines: Vec<&str> = log.lines().collect();
            let tail = &lines[lines.len().saturating_sub(200)..];
            eprintln!(
                "---- hub.log (last {} lines)\n{}",
                tail.len(),
                tail.join("\n")
            );
            // What each Tern stand-in block showed: its terminal output, escapes dropped.
            let blocks = std::fs::read_dir(self.root.join("bin/tern-data"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "out"));
            for block in blocks {
                let raw = std::fs::read(&block).unwrap_or_default();
                let text = plain_screen(&String::from_utf8_lossy(&raw));
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                let tail = &lines[lines.len().saturating_sub(40)..];
                eprintln!(
                    "---- {} (last {} lines)\n{}",
                    block.display(),
                    tail.len(),
                    tail.join("\n")
                );
            }
            // Each OMP process's own warnings and errors (`~/.omp/logs` under the sandbox home).
            let logs = std::fs::read_dir(self.root.join("home/.omp/logs"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|e| e.path());
            for log in logs {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                let lines: Vec<&str> = text
                    .lines()
                    .filter(|l| {
                        l.contains("\"level\":\"error\"") || l.contains("\"level\":\"warn\"")
                    })
                    .filter(|l| !l.contains("model discovery failed"))
                    .collect();
                let tail = &lines[lines.len().saturating_sub(20)..];
                eprintln!(
                    "---- {} (last {} problems)\n{}",
                    log.display(),
                    tail.len(),
                    tail.join("\n")
                );
            }
        }
        tree::release(&self.root);
        if !left.is_empty() {
            let text = format!("left running after the hub was dropped (killed): {left:?}");
            if std::thread::panicking() {
                eprintln!("{text}");
            } else {
                panic!("{text}");
            }
        }
    }
}

/// Terminal output as plain lines: CSI and OSC escapes dropped, cursor positioning and carriage
/// returns read as line breaks.
fn plain_screen(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for f in chars.by_ref() {
                        if ('@'..='~').contains(&f) {
                            if matches!(f, 'H' | 'f') {
                                out.push('\n');
                            }
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(f) = chars.next() {
                        if f == '\u{7}' || (f == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => out.push('\n'),
            c if c.is_control() && c != '\n' => {}
            c => out.push(c),
        }
    }
    out
}

/// The test's PATH without any directory holding an `omp`: a hub whose config names no OMP must not
/// find and run the user's installed one (it would probe it, unpack its native module into the
/// sandbox home and fetch model lists from the network). Contract tests name stock OMP by its full
/// path in `[omp] path`.
pub fn path_without_omp() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::env::split_paths(&path).filter(|dir| !dir.join("omp").exists()))
        .unwrap_or_default()
}

/// What every suite that runs stock OMP starts from (`contract_*.rs`).
pub mod contract {
    use std::path::PathBuf;

    /// Whether the suite runs: only with `CATALY_CONTRACT_OMP=1`, and it says so when it does not.
    pub fn enabled() -> bool {
        let on = std::env::var("CATALY_CONTRACT_OMP").as_deref() == Ok("1");
        if !on {
            eprintln!("skipped: set CATALY_CONTRACT_OMP=1 to run the OMP contract suite");
        }
        on
    }

    /// The stock OMP under test: `CATALY_CONTRACT_OMP_PATH`, else the first `omp` on PATH.
    pub fn installed_omp() -> PathBuf {
        if let Some(path) = std::env::var_os("CATALY_CONTRACT_OMP_PATH") {
            return PathBuf::from(path);
        }
        let path = std::env::var_os("PATH").expect("PATH");
        std::env::split_paths(&path)
            .map(|dir| dir.join("omp"))
            .find(|p| p.is_file())
            .expect("omp on PATH")
    }
}

/// One pseudo-terminal step: the text to wait for, and what to do then (the answer to type).
pub type Step<'a> = (&'a str, Box<dyn FnMut() -> Option<String> + 'a>);
/// A probe job section.
pub fn probe(name: &str, argv: &str, extra: &str) -> String {
    format!(
        "[jobs.{name}]\nkind = \"probe\"\nevery = \"1h\"\nargv = {argv}\ncwd = \"/\"\n{extra}\n"
    )
}

pub fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// The lead's side of the bridge, as its OMP extension speaks it, for calls of its tool.
pub struct LeadBridge {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    session: Value,
    next: u64,
}

impl LeadBridge {
    /// Connects as the live lead with the reconnect key its fake bridge got (that bridge's own
    /// hello used the launch token); also returns the hello answer.
    pub fn connect(hub: &TestHub) -> (Self, Value) {
        let session = hub.until(Duration::from_secs(30), || {
            let v = hub.json(&["chat", "status", "--json"]);
            (v["phase"] == "live").then(|| v["session"]["session_id"].clone())
        });
        let file = hub
            .root
            .join(format!("bin/omp-data/bridge-{}", session.as_str().unwrap()));
        let key = hub.until(Duration::from_secs(30), || {
            std::fs::read_to_string(&file).ok()
        });
        let writer = UnixStream::connect(hub.socket()).unwrap();
        writer
            .set_read_timeout(Some(Duration::from_secs(180)))
            .unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        let mut bridge = Self {
            reader,
            writer,
            session: session.clone(),
            next: 1,
        };
        let hello = bridge.call(
            "bridge.hello",
            &json!({ "ext": 1, "key": key, "session": session, "agent": "main", "renamed_tools": true }),
        );
        (bridge, hello)
    }

    pub fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send(method, params);
        loop {
            let mut reply = String::new();
            self.reader.read_line(&mut reply).unwrap();
            let v: Value = serde_json::from_str(&reply).unwrap();
            if v["id"] == id {
                return v["ok"].clone();
            }
        }
    }

    /// Sends a request and leaves its answer unread, as a bridge that stopped waiting for it.
    pub fn send(&mut self, method: &str, params: &Value) -> u64 {
        let id = self.next;
        self.next += 1;
        let line = json!({ "v": 1, "id": id, "method": method, "params": params });
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        id
    }

    /// The `bridge.tool` parameters of one `cataly_lead` call with this tool call ID.
    pub fn tool_call(&self, call: &str, input: &Value) -> Value {
        json!({ "call": call, "tool": "cataly_lead", "session": self.session, "input": input })
    }

    /// One `cataly_lead` call: its text and whether it is an error.
    pub fn tool(&mut self, input: &Value) -> (String, bool) {
        let call = format!("call-{}", self.next);
        self.tool_as(&call, input)
    }

    /// [`LeadBridge::tool`] with a given tool call ID.
    pub fn tool_as(&mut self, call: &str, input: &Value) -> (String, bool) {
        let params = self.tool_call(call, input);
        let v = self.call("bridge.tool", &params);
        (
            v["text"].as_str().unwrap_or_default().to_string(),
            v["error"] == true,
        )
    }
}
