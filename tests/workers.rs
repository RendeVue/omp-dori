//! Remote workers (docs/design/workers.md). Phase 1: enrolment in two steps, the pinned host key, the
//! forced command and its marker, `worker list`, `doctor` and `remove`, and worker mode itself.
//! Phase 2: lanes on a worker, opened from an owner's thread message, running in the worker's own
//! worktree with their `command` check there, surviving a dropped connection on the same session,
//! queued while their worker is offline, and bridge channels kept to their own worker's lanes. The
//! worker is a second Cataly home on this machine; `tests/support/fake-ssh` plays its sshd and
//! honours the `authorized_keys` line exactly as sshd applies a forced command, so the real
//! `cataly worker serve` speaks the real stream to the real hub.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

#[path = "workers/checks.rs"]
mod checks;

#[path = "workers/recovery.rs"]
mod recovery;

#[path = "workers/retention.rs"]
mod retention;

#[path = "workers/update.rs"]
mod update;

#[path = "workers/workspace.rs"]
mod workspace;

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use support::discord::FakeDiscord;
use support::panel_models::{ModelPanel, component, target_binding};
use support::{BIN, TestHub, path_without_omp};

const WAIT: Duration = Duration::from_secs(60);
const OWNER: &str = "400000000000000001";
const CH: &str = "600000000000000001";
const THREAD: &str = "600000000000000009";

/// A worker: its own home, config, state and runtime folders, a host key, and a fake OMP.
struct WorkerBox {
    root: PathBuf,
    host: String,
    port: u16,
}

impl WorkerBox {
    /// Sets up a worker the fake `ssh` reaches as `<host>:<port>`.
    fn new(hub: &TestHub, host: &str, port: u16) -> Self {
        let root = hub.root.join(format!("w-{host}"));
        for dir in ["home", "config", "state", "run", "bin/omp-data"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let omp = root.join("bin/omp");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake-omp"),
            &omp,
        )
        .unwrap();
        std::fs::set_permissions(&omp, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let w = Self {
            root,
            host: host.into(),
            port,
        };
        w.new_host_key();
        let path = std::env::join_paths(
            std::iter::once(w.root.join("bin")).chain(std::env::split_paths(&path_without_omp())),
        )
        .unwrap();
        let env = format!(
            "HOME={}\nXDG_CONFIG_HOME={}\nXDG_STATE_HOME={}\nXDG_RUNTIME_DIR={}\nPATH={}\n",
            w.root.join("home").display(),
            w.root.join("config").display(),
            w.root.join("state").display(),
            w.root.join("run").display(),
            path.to_string_lossy()
        );
        std::fs::write(w.data_file(""), env).unwrap();
        // Installing cataly on the worker links its bridge into OMP's extension folder.
        let printed = w.cmd(&["extension"]).output().unwrap();
        let file = w.root.join("bridge/cataly.ts");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &printed.stdout).unwrap();
        let link = w.root.join("home/.omp/agent/extensions/cataly.ts");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        w
    }

    /// `ssh-data/hosts/<host>_<port><suffix>` in the hub's fake `ssh` data.
    fn data_file(&self, suffix: &str) -> PathBuf {
        let dir = self.root.parent().unwrap().join("bin/ssh-data/hosts");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{}_{}{suffix}", self.host, self.port))
    }

    /// A fresh host key, as after reinstalling the worker's sshd.
    fn new_host_key(&self) {
        let key = self.root.join("hostkey");
        let _ = std::fs::remove_file(&key);
        let _ = std::fs::remove_file(self.root.join("hostkey.pub"));
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(made.success());
        std::fs::copy(self.root.join("hostkey.pub"), self.data_file(".pub")).unwrap();
    }

    /// The CLI as the worker's user.
    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        let env = std::fs::read_to_string(self.data_file("")).unwrap_or_default();
        cmd.env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", path_without_omp());
        for line in env.lines() {
            if let Some((k, v)) = line.split_once('=') {
                cmd.env(k, v);
            }
        }
        cmd.args(args).stdin(Stdio::null());
        cmd
    }

    fn authorized_keys(&self) -> PathBuf {
        self.root.join("home/.ssh/authorized_keys")
    }

    /// `worker init` with the hub's key line; returns the fingerprint it printed.
    fn init(&self, hub_key: &str, extra: &[&str]) -> String {
        let key_file = self.root.join("hostkey.pub");
        let mut args = vec![
            "worker",
            "init",
            "--hub-key",
            hub_key,
            "--host-key-file",
            key_file.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let out = self.cmd(&args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{out:?}");
        assert!(
            text.contains("Work sessions from that hub run tools with"),
            "{text}"
        );
        after(&text, "--host-key ")
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    }
}

/// The text after `marker`.
fn after<'a>(text: &'a str, marker: &str) -> &'a str {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker} in {text}"));
    &text[at + marker.len()..]
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A hub with the fake `ssh`, `ssh-keyscan` and `tailscale` first on its `PATH`.
fn hub() -> TestHub {
    let mut hub = TestHub::new("");
    for fake in ["ssh", "ssh-keyscan", "tailscale"] {
        hub.install_fake(fake);
    }
    std::fs::create_dir_all(hub.root.join("bin/ssh-data/hosts")).unwrap();
    let path = std::env::join_paths(
        std::iter::once(hub.root.join("bin")).chain(std::env::split_paths(&path_without_omp())),
    )
    .unwrap();
    hub.env.push(("PATH".into(), PathBuf::from(path)));
    hub
}

/// `worker add` without a host key: the `worker init` line's key.
fn first_add(hub: &TestHub, dest: &str, extra: &[&str]) -> String {
    let mut args = vec!["worker", "add", dest];
    args.extend_from_slice(extra);
    let out = hub.cli(&args);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    after(&text, "--hub-key '")
        .split('\'')
        .next()
        .unwrap()
        .to_string()
}

fn list(hub: &TestHub) -> Vec<Value> {
    hub.json(&["status", "workers", "--json"])["workers"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn enrol_preserves_unreadable_ssh_files() {
    let hub = hub();
    let w = WorkerBox::new(&hub, "box", 22);
    let key = first_add(&hub, "dev@box", &[]);
    let auth = w.authorized_keys();
    let absent = w
        .cmd(&["worker", "init", "--hub-key", &key, "--remove"])
        .output()
        .unwrap();
    assert!(absent.status.success(), "{absent:?}");
    assert!(stdout(&absent).contains("not in"));
    assert!(!auth.exists());
    let fingerprint = w.init(&key, &[]);

    let bytes = b"# existing comment \xff\n";
    let pins = hub.root.join("config/cataly/known_hosts");
    std::fs::write(&pins, bytes).unwrap();
    let add = hub.cli(&["worker", "add", "dev@box", "--host-key", &fingerprint]);
    assert!(!add.status.success(), "{add:?}");
    assert!(stderr(&add).contains(pins.to_str().unwrap()), "{add:?}");
    assert!(stderr(&add).contains("UTF-8"), "{add:?}");
    assert_eq!(std::fs::read(&pins).unwrap(), bytes);

    std::fs::write(&auth, bytes).unwrap();
    for extra in [None, Some("--remove")] {
        let mut args = vec!["worker", "init", "--hub-key", key.as_str()];
        args.extend(extra);
        let init = w.cmd(&args).output().unwrap();
        assert!(!init.status.success(), "{init:?}");
        assert!(stderr(&init).contains(auth.to_str().unwrap()), "{init:?}");
        assert!(stderr(&init).contains("UTF-8"), "{init:?}");
        assert_eq!(std::fs::read(&auth).unwrap(), bytes);
    }
}

/// Enrolment in two steps, the pin, the forced command, list and doctor over the real stream, a
/// changed host key refused, a missing forced command refused, and removal.
#[test]
#[allow(clippy::too_many_lines)]
fn enrol_check_refuse_and_remove() {
    let mut hub = hub();
    let w = WorkerBox::new(&hub, "box", 22);
    let key = first_add(&hub, "dev@box", &[]);
    assert!(
        key.starts_with("ssh-ed25519 ") && key.contains(" cataly-hub-"),
        "{key}"
    );
    let secret = hub.root.join("config/cataly/secrets/worker-box");
    assert_eq!(
        std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Asking again keeps the same key.
    assert_eq!(first_add(&hub, "dev@box", &[]), key);
    let fingerprint = w.init(&key, &[]);
    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
    let hub_id = after(&key, "cataly-hub-").to_string();
    let line = std::fs::read_to_string(w.authorized_keys()).unwrap();
    assert_eq!(
        line,
        format!("restrict,command=\"{BIN} worker serve --hub {hub_id}\" {key}\n")
    );
    // Running init twice changes nothing.
    w.init(&key, &[]);
    assert_eq!(std::fs::read_to_string(w.authorized_keys()).unwrap(), line);

    // A fingerprint that is not the scanned one pins nothing.
    let wrong = hub.cli(&["worker", "add", "dev@box", "--host-key", "SHA256:not-it"]);
    assert!(!wrong.status.success());
    assert!(stderr(&wrong).contains("nothing was pinned"), "{wrong:?}");
    assert!(!hub.root.join("config/cataly/known_hosts").exists());

    let added = hub.cli(&[
        "worker",
        "add",
        "dev@box",
        "--host-key",
        &fingerprint,
        "--work",
        "2",
        "--repo",
        "git@github.com:vntrevx/cataly-core.git",
    ]);
    assert!(added.status.success(), "{added:?}");
    let text = stdout(&added);
    assert!(text.starts_with("box enrolled · "), "{text}");
    assert!(
        text.contains(&format!(
            "cataly {} (compatible)",
            env!("CARGO_PKG_VERSION")
        )),
        "{text}"
    );
    assert!(
        text.contains("omp/19.1.1") && text.contains("up to 2 work sessions"),
        "{text}"
    );
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let worker = &parsed["workers"]["box"];
    assert_eq!(worker["destination"].as_str(), Some("dev@box"));
    assert_eq!(worker["port"].as_integer(), Some(22));
    assert_eq!(worker["work"].as_integer(), Some(2));
    assert_eq!(
        worker["repos"].as_array().unwrap(),
        &[toml::Value::String("github.com/vntrevx/cataly-core".into())]
    );
    let pins = std::fs::read_to_string(hub.root.join("config/cataly/known_hosts")).unwrap();
    assert!(pins.starts_with("box ssh-ed25519 "), "{pins}");

    hub.start();
    let workers = list(&hub);
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0]["state"], "idle");
    assert_eq!(workers[0]["lanes_max"], 2);
    // Doctor connects; the git access check of the repository would need the network, so the
    // repository is dropped from the config first.
    let without_repo = config.replace("repos = [\"github.com/vntrevx/cataly-core\"]", "repos = []");
    hub.write_config(&without_repo);
    assert!(hub.cli(&["config", "reload"]).status.success());
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    let report = stdout(&doctor);
    assert!(doctor.status.success(), "{doctor:?}");
    for check in [
        "connection",
        "protocols",
        "omp",
        "bridge link",
        "git",
        "disk",
    ] {
        assert!(
            report.contains(&format!("ok   {check}")),
            "{check}: {report}"
        );
    }
    let workers = list(&hub);
    assert_eq!(workers[0]["state"], "online");
    assert_eq!(workers[0]["version"], env!("CARGO_PKG_VERSION"));
    let status = stdout(&hub.cli(&["status"]));
    assert!(
        status.contains("worker   box") && status.contains("online"),
        "{status}"
    );
    // The worker's side: one serve, its bridge socket, its root.
    assert!(
        w.root.join("run/cataly").read_dir().unwrap().any(|e| {
            e.unwrap().file_name().to_string_lossy() == format!("worker-{hub_id}.sock")
        })
    );
    assert!(
        w.root
            .join(format!("state/cataly/worker/{hub_id}/serve.lock"))
            .exists()
    );

    // A changed host key is refused and never accepted on its own.
    hub.stop();
    w.new_host_key();
    hub.start();
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    assert!(!doctor.status.success());
    assert!(stdout(&doctor).contains("host key changed"), "{doctor:?}");
    let workers = list(&hub);
    assert_eq!(workers[0]["state"], "refused");
    assert_eq!(
        std::fs::read_to_string(hub.root.join("config/cataly/known_hosts")).unwrap(),
        pins
    );
    // Pin the new key again, from a line without the forced command: the marker runs and fails.
    let new_fp = w.init(&key, &[]);
    let bare = line.replace(
        &format!("restrict,command=\"{BIN} worker serve --hub {hub_id}\" "),
        "",
    );
    std::fs::write(w.authorized_keys(), &bare).unwrap();
    let refused = hub.cli(&["worker", "add", "dev@box", "--host-key", &new_fp]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("no forced command"),
        "{refused:?}"
    );
    w.init(&key, &[]);
    let readded = hub.cli(&["worker", "add", "dev@box", "--host-key", &new_fp]);
    assert!(readded.status.success(), "{readded:?}");
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    assert!(doctor.status.success(), "{doctor:?}");

    // Remove: the worker forgets the line, the hub its key, pin and section.
    let removed = hub.cli(&["worker", "remove", "box"]);
    assert!(removed.status.success(), "{removed:?}");
    assert_eq!(std::fs::read_to_string(w.authorized_keys()).unwrap(), "");
    assert!(!secret.exists());
    assert!(
        !std::fs::read_to_string(hub.root.join("config/cataly/known_hosts"))
            .unwrap()
            .contains("box ")
    );
    assert!(
        !std::fs::read_to_string(hub.config_path())
            .unwrap()
            .contains("[workers.box]")
    );
    assert_eq!(list(&hub).len(), 0);
}

/// `--tailscale` resolves the machine on the tailnet, limits the key to the hub's tailnet
/// addresses and pins the tailnet IP; an address off the tailnet is refused.
#[test]
fn tailscale_addresses_and_refusals() {
    let hub = hub();
    hub.fixture("tailscale", "self", Some("100.64.1.2\nfd7a:115c:a1e0::2\n"));
    hub.fixture("tailscale", "linux-box", Some("100.101.102.103\n"));
    hub.fixture("tailscale", "lan-box", Some("192.168.1.9\n"));
    let w = WorkerBox::new(&hub, "100.101.102.103", 2222);
    let out = hub.cli(&["worker", "add", "dev@linux-box:2222", "--tailscale"]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("--from 100.64.1.2,fd7a:115c:a1e0::2"),
        "{text}"
    );
    let key = after(&text, "--hub-key '").split('\'').next().unwrap();
    let fp = w.init(key, &["--from", "100.64.1.2,fd7a:115c:a1e0::2"]);
    let line = std::fs::read_to_string(w.authorized_keys()).unwrap();
    assert!(
        line.starts_with("restrict,from=\"100.64.1.2,fd7a:115c:a1e0::2\",command="),
        "{line}"
    );
    let added = hub.cli(&[
        "worker",
        "add",
        "dev@linux-box:2222",
        "--tailscale",
        "--host-key",
        &fp,
    ]);
    assert!(added.status.success(), "{added:?}");
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let worker = &parsed["workers"]["linux-box"];
    assert_eq!(worker["destination"].as_str(), Some("dev@100.101.102.103"));
    assert_eq!(worker["port"].as_integer(), Some(2222));
    assert_eq!(worker["name"].as_str(), Some("linux-box"));
    assert_eq!(worker["tailscale"].as_bool(), Some(true));
    let pins = std::fs::read_to_string(hub.root.join("config/cataly/known_hosts")).unwrap();
    assert!(
        pins.starts_with("[100.101.102.103]:2222 ssh-ed25519 "),
        "{pins}"
    );
    for (dest, why) in [
        ("dev@lan-box", "lan-box is not on the tailnet"),
        ("dev@unknown-box", "unknown-box is not on the tailnet"),
        ("dev@10.0.0.5", "10.0.0.5 is not on the tailnet"),
    ] {
        let out = hub.cli(&["worker", "add", dest, "--tailscale"]);
        assert!(!out.status.success(), "{dest}");
        assert!(stderr(&out).contains(why), "{dest}: {out:?}");
    }
}

/// An unreachable worker is offline, not refused; worker mode refuses to run outside sshd.
#[test]
fn offline_workers_and_serve_refusals() {
    let mut hub = hub();
    hub.write_config("[workers.gone]\ndestination = \"dev@gone\"\n");
    hub.start();
    hub.fixture("ssh", "down", Some(""));
    let doctor = hub.cli(&["worker", "doctor", "gone"]);
    assert!(!doctor.status.success());
    assert!(
        stdout(&doctor).contains("unreachable: ssh: connect to host gone"),
        "{doctor:?}"
    );
    let workers = list(&hub);
    assert_eq!(workers[0]["state"], "offline");
    assert_eq!(
        hub.cli(&["worker", "doctor", "nobody"]).status.code(),
        Some(1)
    );

    let serve = hub.cli(&["worker", "serve", "--hub", "3f2a9c"]);
    assert!(!serve.status.success());
    assert!(
        stderr(&serve).contains("runs only Cataly worker mode"),
        "{serve:?}"
    );
    let mut wrong = hub.command(&["worker", "serve", "--hub", "3f2a9c"]);
    wrong
        .env("SSH_ORIGINAL_COMMAND", "sh -i")
        .stdin(Stdio::null());
    let out = wrong.output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("runs only Cataly worker mode"));
}

/// Worker PCs older than this hub are named once in `cataly status` and `cataly health`, with the
/// command to run there; a current one is not, and an unreachable one is unknown, not outdated.
/// The hub uses only what each worker's `hello` said, also a refused one.
#[test]
fn outdated_worker_pcs_are_named_once() {
    let mut hub = hub();
    let old = WorkerBox::new(&hub, "old", 22);
    let new = WorkerBox::new(&hub, "new", 22);
    enrol(&hub, &old, "dev@old", &[]);
    enrol(&hub, &new, "dev@new", &[]);
    // From now on the old PC answers as 0.2.6 did, in worker protocol 1.
    let mut env = std::fs::OpenOptions::new()
        .append(true)
        .open(old.data_file(""))
        .unwrap();
    writeln!(env, "CATALY_WORKER_AS=1 0.2.6").unwrap();
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}\n[workers.gone]\ndestination = \"dev@gone\"\n"
    ));
    hub.start();
    let doctor = hub.cli(&["worker", "doctor", "old"]);
    assert!(
        stdout(&doctor).contains("speaks worker protocol 1"),
        "{doctor:?}"
    );
    let doctor = hub.cli(&["worker", "doctor", "new"]);
    assert!(doctor.status.success(), "{doctor:?}");
    assert!(!hub.cli(&["worker", "doctor", "gone"]).status.success());

    let named = "다른 PC old는 아직 0.2.6이에요. 그 PC에서 `cataly update`를 실행하세요.";
    let unknown = "다른 PC gone에 연결되지 않아 버전을 알 수 없어요.";
    for args in [&["status"][..], &["health"]] {
        let said = stdout(&hub.cli(args));
        assert_eq!(said.matches(named).count(), 1, "{args:?}: {said}");
        assert_eq!(said.matches(unknown).count(), 1, "{args:?}: {said}");
        assert!(!said.contains("다른 PC new"), "{args:?}: {said}");
    }
}

// Phase 2: lanes on workers.

impl WorkerBox {
    /// The worker's fake OMP runs rpc-ui sessions with turns, as a logged-in OMP would.
    fn runs_lanes(&self) {
        for f in ["rpc", "turns"] {
            std::fs::write(self.root.join("bin/omp-data").join(f), "").unwrap();
        }
    }

    /// The bridge socket `serve` opens for the hub's sessions.
    fn socket(&self, hub_id: &str) -> PathBuf {
        self.root.join(format!("run/cataly/worker-{hub_id}.sock"))
    }

    /// The launch token the worker's fake OMP recorded for `session`, and how many starts did.
    fn tokens(&self, session: &Value) -> Vec<String> {
        let text =
            std::fs::read_to_string(self.root.join("bin/omp-data/launch")).unwrap_or_default();
        text.lines()
            .filter(|l| l.split(' ').nth(1) == session.as_str())
            .filter_map(|l| l.split(' ').next())
            .map(str::to_string)
            .collect()
    }

    /// The reconnect key the worker's fake bridge got for `session` (its hello used the token).
    fn bridge_key(&self, session: &Value) -> String {
        bridge_key(&self.root, session)
    }

    /// The PID of the `serve` that holds this hub's connection now.
    fn serve_pid(&self, hub_id: &str) -> Option<i32> {
        let lock = self
            .root
            .join(format!("state/cataly/worker/{hub_id}/serve.lock"));
        std::fs::read_to_string(lock).ok()?.trim().parse().ok()
    }
}

/// Enrols `w` as `dest` in both steps; returns the hub ID of the key's line.
fn enrol(hub: &TestHub, w: &WorkerBox, dest: &str, extra: &[&str]) -> String {
    let key = first_add(hub, dest, extra);
    let fingerprint = w.init(&key, &[]);
    let mut args = vec!["worker", "add", dest, "--host-key", &fingerprint];
    args.extend_from_slice(extra);
    let added = hub.cli(&args);
    assert!(added.status.success(), "{added:?}");
    w.runs_lanes();
    after(&key, "cataly-hub-").to_string()
}

/// A hub that runs lanes (the fake OMP here too, for its lead), with a repository whose origin is
/// a bare repository on this machine, its commit pushed. Returns the checkout.
fn lane_hub(extra: &str) -> (TestHub, PathBuf) {
    let hub = hub();
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns"] {
        hub.fixture("omp", f, Some(""));
    }
    let work = hub.root.join("work");
    let repo = work.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let origin = work.join("origin.git");
    git(&work, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "one"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\nobjection = \"2s\"\n{extra}",
        omp.display(),
        work.display()
    ));
    (hub, repo)
}

/// `lane_hub` with new sessions configured for the terminal runtime. The fake OMP can therefore
/// run TUI blocks, and its account-limit answer lets a local tern lane through the spend fence.
fn mixed_lane_hub() -> (TestHub, PathBuf) {
    let (hub, repo) = lane_hub("");
    let tern = hub.install_fake("tern");
    hub.fixture("omp", "tui", Some(""));
    let usage = json!({
        "generatedAt": 1,
        "reports": [{ "provider": "fake", "limits": [{
            "id": "fake:5h", "label": "5h",
            "scope": { "provider": "fake", "windowId": "5h" },
            "amount": { "used": 1, "limit": 100, "unit": "percent" }
        }]}],
        "accountsWithoutUsage": [], "disabledCredentials": [], "capacity": {}
    });
    hub.fixture("omp", "usage.json", Some(&usage.to_string()));
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}\n[sessions]\nruntime = \"tern\"\ntern = \"{}\"\n",
        tern.display()
    ));
    (hub, repo)
}

/// What one fake OMP TUI process in a Tern block presented, plus the transcript identity the test
/// gives it. The fake records its launch but does not implement OMP's terminal bridge.
#[derive(Clone, Debug)]
struct TernBlock {
    index: usize,
    token: String,
    socket: PathBuf,
    pid: u64,
    tty: String,
    args: String,
    session: String,
    file: PathBuf,
}

impl TernBlock {
    fn new(index: usize, raw: &Value) -> Result<Self, String> {
        let text = |key| {
            raw[key]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("tern block {index} has no {key}: {raw}"))
        };
        let pid = raw["pid"]
            .as_u64()
            .ok_or_else(|| format!("tern block {index} has no pid: {raw}"))?;
        let cwd = PathBuf::from(text("cwd")?);
        let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        let args = text("args")?;
        let (session, file) = tern_identity(index, &args, pid, &cwd)?;
        Ok(Self {
            index,
            token: text("token")?,
            socket: PathBuf::from(text("socket")?),
            pid,
            tty: text("tty")?,
            args,
            session,
            file,
        })
    }
}

/// The identity a real OMP TUI would write for this launch. A resume names its transcript and
/// must continue that exact session; a fresh launch gets a valid OMP transcript name and header.
fn tern_identity(
    index: usize,
    args: &str,
    pid: u64,
    cwd: &Path,
) -> Result<(String, PathBuf), String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    if let Some(file) = words.iter().find_map(|word| word.strip_prefix("--resume=")) {
        let file = PathBuf::from(file);
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let header: Value = serde_json::from_str(text.lines().next().unwrap_or_default())
            .map_err(|e| format!("{}: session header: {e}", file.display()))?;
        let session = header["id"]
            .as_str()
            .ok_or_else(|| format!("{}: session header has no id", file.display()))?;
        return Ok((session.to_string(), file));
    }
    let dir = words
        .iter()
        .find_map(|word| word.strip_prefix("--session-dir="))
        .ok_or_else(|| format!("tern block {index} names no session directory: {args}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
    let unique = pid.wrapping_mul(256).wrapping_add(index as u64) & 0xffff_ffff_ffff;
    let session = format!("00000000-0000-4000-8000-{unique:012x}");
    let file = dir.join(format!("2026-12-05T00-00-00-000Z_{session}.jsonl"));
    let header = json!({
        "type": "session", "version": 3, "id": session, "cwd": cwd.display().to_string()
    });
    std::fs::write(&file, format!("{header}\n")).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok((session, file))
}

fn tern_facts(
    cmd: &Value,
    session: &str,
    file: &Path,
    idle: bool,
    status: &str,
    objective: &str,
) -> Value {
    json!({
        "n": cmd["n"],
        "idle": idle,
        "session": session,
        "file": file.display().to_string(),
        "model": "fake/primary",
        "goal": { "status": status, "objective": objective }
    })
}

/// The fake provider's answer to the read-only model query, as stock OMP resolves its selectors.
fn fake_resolution(selector: &str) -> Value {
    let Some((provider, ident)) = selector.split_once('/') else {
        return json!({ "model_unverified": format!("OMP does not know the model {selector}") });
    };
    let levels = [
        "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
    ];
    let (mut id, mut requested) = (ident, None);
    if let Some((base, suffix)) = ident.rsplit_once(':')
        && levels.contains(&suffix)
    {
        (id, requested) = (base, Some(suffix));
    }
    json!({
        "model_resolution": {
            "version": 1,
            "selector": selector,
            "provider": provider,
            "id": id,
            "thinking": { "requested": requested, "observed": "high" }
        }
    })
}

fn send_tern(
    writer: &mut UnixStream,
    next: &mut u64,
    method: &str,
    params: &Value,
) -> Result<(), String> {
    *next += 1;
    let line = json!({ "v": 1, "id": *next, "method": method, "params": params });
    writeln!(writer, "{line}").map_err(|e| format!("tern bridge write: {e}"))
}

/// Plays the OMP side of one terminal-runtime block: hello, model resolution, goal commands,
/// deliveries confirmed in the transcript, turn events, and shutdown. This is the terminal
/// consumer the TUI fixture intentionally does not implement.
#[allow(clippy::too_many_lines)]
fn consume_tern(block: &TernBlock, data: &Path) -> Result<(), String> {
    let mut writer = UnixStream::connect(&block.socket)
        .map_err(|e| format!("{}: {e}", block.socket.display()))?;
    let mut reader = BufReader::new(
        writer
            .try_clone()
            .map_err(|e| format!("clone tern bridge: {e}"))?,
    );
    let hello = json!({
        "v": 1, "id": 1, "method": "bridge.hello", "params": {
            "ext": 1,
            "token": block.token.as_str(),
            "session": block.session.as_str(),
            "file": block.file.display().to_string(),
            "pid": block.pid,
            "agent": "main",
            "idle": true,
            "model": "fake/primary",
            "model_resolution_version": 1,
            "model_change_proof": true
        }
    });
    writeln!(writer, "{hello}").map_err(|e| format!("tern hello write: {e}"))?;
    let mut next = 1;
    let idle = true;
    let mut status = "none";
    let mut objective = String::new();
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("tern bridge read: {e}"))?;
        if read == 0 {
            return Ok(());
        }
        let response: Value = serde_json::from_str(&line)
            .map_err(|e| format!("tern bridge line is not JSON: {e}: {line}"))?;
        if response["id"] == 1
            && let Some(key) = response["ok"]["key"].as_str()
        {
            std::fs::write(data.join(format!("bridge-{}", block.session)), key)
                .map_err(|e| format!("tern bridge key: {e}"))?;
        }
        let cmd = response["item"]["cmd"].clone();
        let Some(op) = cmd["op"].as_str() else {
            continue;
        };
        let mut fields = tern_facts(&cmd, &block.session, &block.file, idle, status, &objective);
        match op {
            "model.resolve" => {
                for (key, value) in fake_resolution(cmd["selector"].as_str().unwrap_or_default())
                    .as_object()
                    .unwrap()
                {
                    fields[key.as_str()] = value.clone();
                }
            }
            "goal" => match cmd["action"].as_str().unwrap_or_default() {
                "pause" => status = "paused",
                "drop" => status = "none",
                action => {
                    if action == "enter"
                        && let Some(text) = cmd["objective"].as_str()
                    {
                        objective = text.to_string();
                    }
                    status = "active";
                }
            },
            "deliver" => {
                let entry = json!({
                    "type": "custom_message",
                    "customType": "cataly-delivery",
                    "content": cmd["text"],
                    "display": true,
                    "details": { "delivery": cmd["id"] }
                });
                let mut transcript = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&block.file)
                    .map_err(|e| format!("{}: {e}", block.file.display()))?;
                writeln!(transcript, "{entry}")
                    .map_err(|e| format!("{}: {e}", block.file.display()))?;
                fields["sent"] = true.into();
                send_tern(&mut writer, &mut next, "bridge.reply", &fields)?;
                send_tern(
                    &mut writer,
                    &mut next,
                    "bridge.event",
                    &json!({ "session": block.session.as_str(), "kind": "agent_start" }),
                )?;
                send_tern(
                    &mut writer,
                    &mut next,
                    "bridge.event",
                    &json!({
                        "session": block.session.as_str(),
                        "kind": "agent_end",
                        "will_continue": false
                    }),
                )?;
                continue;
            }
            "shutdown" => {
                send_tern(&mut writer, &mut next, "bridge.reply", &fields)?;
                send_tern(
                    &mut writer,
                    &mut next,
                    "bridge.event",
                    &json!({ "session": block.session.as_str(), "kind": "session_shutdown" }),
                )?;
                let _ = Command::new("kill").arg(block.pid.to_string()).status();
                return Ok(());
            }
            "state" | "interrupt" | "form" => {}
            other => {
                fields["refused"] = format!("the fake terminal cannot {other}").into();
                send_tern(&mut writer, &mut next, "bridge.reply", &fields)?;
                return Err(format!("unexpected terminal command {other}: {cmd}"));
            }
        }
        if op == "goal" {
            fields = tern_facts(&cmd, &block.session, &block.file, idle, status, &objective);
        }
        send_tern(&mut writer, &mut next, "bridge.reply", &fields)?;
    }
}

/// Watches the fake OMP's TUI record and drives every block Tern opens. Green tests stop the hub
/// before `finish`, so the consumer connections have already closed and can be joined here.
struct TernRuntime {
    stop: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
    blocks: Arc<Mutex<Vec<TernBlock>>>,
    consumers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl TernRuntime {
    fn start(hub: &TestHub) -> Self {
        let mut this = Self {
            stop: Arc::new(AtomicBool::new(false)),
            watcher: None,
            blocks: Arc::new(Mutex::new(Vec::new())),
            consumers: Arc::new(Mutex::new(Vec::new())),
            errors: Arc::new(Mutex::new(Vec::new())),
        };
        let root = hub.root.clone();
        let (stop, blocks, consumers, errors) = (
            Arc::clone(&this.stop),
            Arc::clone(&this.blocks),
            Arc::clone(&this.consumers),
            Arc::clone(&this.errors),
        );
        this.watcher = Some(std::thread::spawn(move || {
            let data = root.join("bin/omp-data");
            let record = data.join("tui.jsonl");
            let mut next = 0;
            while !stop.load(Ordering::Relaxed) {
                if let Ok(text) = std::fs::read_to_string(&record) {
                    while !stop.load(Ordering::Relaxed) {
                        let Some(line) = text.lines().nth(next) else {
                            break;
                        };
                        let Ok(raw) = serde_json::from_str::<Value>(line) else {
                            break;
                        };
                        next += 1;
                        match TernBlock::new(next - 1, &raw) {
                            Ok(block) => {
                                let consumer_data = data.clone();
                                let consumer_errors = Arc::clone(&errors);
                                let consumer_block = block.clone();
                                blocks.lock().unwrap().push(block);
                                let consumer = std::thread::spawn(move || {
                                    if let Err(error) =
                                        consume_tern(&consumer_block, &consumer_data)
                                    {
                                        consumer_errors.lock().unwrap().push(format!(
                                            "tern block {} ({}): {error}",
                                            consumer_block.index, consumer_block.session
                                        ));
                                    }
                                });
                                consumers.lock().unwrap().push(consumer);
                            }
                            Err(error) => errors.lock().unwrap().push(error),
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }));
        this
    }

    /// The blocks seen so far, in launch order.
    fn blocks(&self) -> Vec<TernBlock> {
        self.blocks.lock().unwrap().clone()
    }

    fn stop_scan(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take()
            && watcher.join().is_err()
        {
            self.errors
                .lock()
                .unwrap()
                .push("tern watcher panicked".into());
        }
    }

    /// Stops the scanner and joins the consumers after the hub closed their connections.
    fn finish(mut self) {
        self.stop_scan();
        let consumers = std::mem::take(&mut *self.consumers.lock().unwrap());
        for consumer in consumers {
            if consumer.join().is_err() {
                self.errors
                    .lock()
                    .unwrap()
                    .push("tern consumer panicked".into());
            }
        }
        let errors = self.errors.lock().unwrap().clone();
        assert!(errors.is_empty(), "{errors:?}");
    }
}

impl Drop for TernRuntime {
    fn drop(&mut self) {
        // Never join consumers here: a failing test can drop this before its hub, and their
        // connections close when the hub drops. The scanner itself never blocks in a read.
        self.stop_scan();
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Starts the hub and waits until the OMP probe finished (starts need it).
fn start(hub: &mut TestHub) {
    hub.start();
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
}

/// One lane operation as the owner; `Err` is the refusal.
fn lane(hub: &TestHub, op: &str, params: &Value) -> Result<Value, String> {
    let mut params = params.clone();
    params["op"] = op.into();
    hub.call("lane", params)
}

fn record(hub: &TestHub, key: &str) -> Value {
    lane(hub, "status", &json!({ "all": true }))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["key"] == key)
        .cloned()
        .unwrap_or(Value::Null)
}

/// The persisted lane record, including fields the operational status projection omits.
fn stored_lane(hub: &TestHub, key: &str) -> Value {
    let raw: String = rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .query_row("SELECT record FROM lanes WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// The worker's OMP process for `key` really launched as an rpc-ui session there. The fake only
/// starts its automatic bridge in that mode, so this line witnesses the mode the consumer runs.
fn assert_worker_headless_launch(w: &WorkerBox, key: &str) {
    let argv = std::fs::read_to_string(w.root.join("bin/omp-data/argv")).unwrap_or_default();
    let lines: Vec<&str> = argv
        .lines()
        .filter(|line| line.contains(&format!("/sessions/{key}")))
        .collect();
    assert!(!lines.is_empty(), "no worker launch for {key}: {argv}");
    assert!(
        lines.iter().all(|line| line.contains("--mode rpc-ui")),
        "worker launches for {key} are not all headless: {lines:?}"
    );
}

/// The session file a worker lane recorded (`worker:<name>:/path`), read on this machine.
fn remote_text(rec: &Value) -> String {
    let file = rec["session_file"].as_str().unwrap_or_default();
    let path = file.splitn(3, ':').nth(2).unwrap_or_default();
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A test-side bridge connection on a socket.
struct Bridge {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Bridge {
    fn connect(socket: &Path, params: Value) -> (Self, Value) {
        let writer = UnixStream::connect(socket).unwrap();
        writer
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        let mut b = Self {
            reader,
            writer,
            next: 1,
        };
        let answer = b.call("bridge.hello", params);
        (b, answer)
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let mut line = json!({ "v": 1, "id": id, "method": method });
        line["params"] = params;
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        loop {
            let mut reply = String::new();
            self.reader.read_line(&mut reply).unwrap();
            let v: Value = serde_json::from_str(&reply).unwrap();
            if v["id"] == id {
                return v["ok"].clone();
            }
        }
    }

    fn tool(&mut self, call: &str, tool: &str, session: &Value, input: Value) -> Value {
        let mut params = json!({ "call": call, "tool": tool, "session": session });
        params["input"] = input;
        self.call("bridge.tool", params)
    }
}

/// The reconnect key the fake bridge of `session` under `root` got; its own hello used the launch
/// token, so a test speaks for the session as a reconnect.
fn bridge_key(root: &Path, session: &Value) -> String {
    let file = root.join(format!("bin/omp-data/bridge-{}", session.as_str().unwrap()));
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Ok(key) = std::fs::read_to_string(&file) {
            return key;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no bridge key in {}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The lead's bridge, reconnected with its fake bridge's key, and its session.
fn lead_bridge(hub: &TestHub) -> (Bridge, Value) {
    let live = hub.until(WAIT, || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live").then(|| v["session"].clone())
    });
    let session = live["session_id"].clone();
    let key = bridge_key(&hub.root, &session);
    // A terminal port admits a reconnect only from the same OMP process and transcript; headless
    // sessions accept the same identity fields as the ordinary bridge hello carries.
    let hello = json!({
        "ext": 1,
        "key": key,
        "session": session,
        "file": live["session_file"],
        "pid": live["pid"],
        "agent": "main",
        "idle": true,
        "model": "fake/primary",
        "model_resolution_version": 1,
        "renamed_tools": true
    });
    let (bridge, answer) = Bridge::connect(&hub.socket(), hello);
    assert_eq!(answer["role"], "lead", "{answer}");
    (
        bridge,
        json!({ "session": session, "tools": answer["tools"] }),
    )
}

/// The input a model following the registered schema would send: every field it gives must be
/// declared by the tool, with the JSON type the schema states.
fn from_schema(meta: &Value, tool: &str, fields: &[(&str, Value)]) -> Value {
    let tools = meta["tools"].as_array().unwrap();
    let found = tools
        .iter()
        .find(|t| t["name"] == tool)
        .unwrap_or_else(|| panic!("{tool} is not registered: {tools:?}"));
    let properties = found["parameters"]["properties"].as_object().unwrap();
    let mut input = serde_json::Map::new();
    for (name, value) in fields {
        let schema = properties
            .get(*name)
            .unwrap_or_else(|| panic!("{tool} does not declare `{name}`: {properties:?}"));
        check_type(schema, name, value);
        input.insert((*name).to_string(), value.clone());
    }
    Value::Object(input)
}

/// A value is what its schema declares: its type, its choices, its fields and its items.
fn check_type(schema: &Value, name: &str, value: &Value) {
    let kind = schema["type"]
        .as_str()
        .unwrap_or_else(|| panic!("`{name}` declares no single type: {schema}"));
    let ok = match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("`{name}` has type {other}"),
    };
    assert!(ok, "`{name}` is {kind} in the schema, sent {value}");
    if let Some(choices) = schema["enum"].as_array() {
        assert!(
            choices.iter().any(|c| c == value),
            "`{name}` is one of {choices:?}, sent {value}"
        );
    }
    match kind {
        "array" => {
            for item in value.as_array().unwrap() {
                check_type(&schema["items"], &format!("{name}[]"), item);
            }
        }
        "object" => {
            let declared = schema["properties"].as_object().unwrap();
            for (k, v) in value.as_object().unwrap() {
                let field = declared
                    .get(k)
                    .unwrap_or_else(|| panic!("`{name}` does not declare `{k}`: {schema}"));
                check_type(field, &format!("{name}.{k}"), v);
            }
        }
        _ => {}
    }
}

fn lead_tool(b: &mut Bridge, session: &Value, call: &str, input: Value) -> (String, bool) {
    let v = b.tool(call, "cataly", session, input);
    (
        v["text"].as_str().unwrap_or_default().to_string(),
        v["error"] == true,
    )
}

#[test]
fn worker_open_warns_when_local_git_status_fails() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    std::fs::write(repo.join("a.txt"), "edited here").unwrap();
    let git_bin = Command::new("which").arg("git").output().unwrap();
    assert!(git_bin.status.success(), "{git_bin:?}");
    let git_bin = String::from_utf8(git_bin.stdout).unwrap();
    let wrapper = hub.root.join("bin/git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1 $2\" = 'status --porcelain' ]; then exit 1; fi\nexec \"{}\" \"$@\"\n",
            git_bin.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    start(&mut hub);
    let opened = lane(
        &hub,
        "open",
        &json!({
            "key": "status-failed", "title": "Work on box", "brief": "Work.",
            "checks": [{"kind": "command", "argv": ["true"]}],
            "cwd": repo, "worker": "box"
        }),
    )
    .unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");
    assert!(
        opened["worker"].as_str().unwrap().contains(
            "could not inspect local edits on the hub; uncommitted edits are never carried"
        ),
        "{opened}"
    );
    let rec = record(&hub, "status-failed");
    let tree = Path::new(rec["cwd"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(tree.join("a.txt")).unwrap(), "1");
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "edited here"
    );
    hub.stop();
}

/// A worker lane opened by the lead from the owner's message: its thread with the kickoff saying
/// where it runs, its session in the worker's own worktree at the pushed commit, a report through
/// the worker's bridge socket reaching the thread, an owner reply in the thread reaching the lane,
/// its submitted proof run on the worker, and automatic completion removing the worker's worktree.
#[test]
#[allow(clippy::too_many_lines)]
fn a_worker_lane_runs_from_a_thread_and_checks_there() {
    let fake = FakeDiscord::start();
    let (mut hub, repo) = lane_hub("");
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{}",
        repo.display(),
        fake.config(&token, OWNER, &[CH])
    ));
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    // An uncommitted edit here stays behind; the open says so.
    std::fs::write(repo.join("a.txt"), "edited here").unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let (mut b, meta) = lead_bridge(&hub);
    let s = meta["session"].clone();
    let (listed, _) = lead_tool(&mut b, &s, "w0", json!({ "op": "work.workers" }));
    assert!(listed.starts_with("- box: "), "{listed}");
    let asked = 800_000_000_000_000_101u64;
    fake.say(FakeDiscord::message(
        CH,
        asked,
        OWNER,
        "run the tests on box",
    ));
    // Exactly what a model that read the registered schema sends: typed objects and arrays.
    let open = from_schema(
        &meta,
        "cataly",
        &[
            ("op", json!("work.open")),
            ("key", json!("box-test")),
            ("title", json!("Test on box")),
            ("request", json!("Run the tests.")),
            (
                "checks",
                json!([{
                    "kind": "command",
                    "argv": ["sh", "-c", "test \"$(cat a.txt)\" = 1 && pwd -P | grep -q /cataly/worker/ && printf worker-ready && exit 7"],
                    "expected_exit": 7,
                    "pattern": "^worker-ready$",
                    "timeout": 10
                }]),
            ),
            ("thread_from", json!(format!("discord:{CH}/{asked}"))),
            (
                "kickoff",
                json!("Testing on box; done when the check passes."),
            ),
            ("cwd", json!(repo)),
            ("worker", json!("box")),
        ],
    );
    let (text, err) = lead_tool(&mut b, &s, "l1", open);
    assert!(!err && text.contains("started"), "{text}");
    assert!(
        text.contains("uncommitted edits are not on the worker"),
        "{text}"
    );
    let rec = record(&hub, "box-test");
    assert_eq!(rec["worker"], "box", "{rec}");
    // The worker records its worktree resolved (macOS: /tmp is /private/tmp).
    let root = w
        .root
        .join(format!("state/cataly/worker/{hub_id}"))
        .canonicalize()
        .unwrap();
    let cwd = rec["cwd"].as_str().unwrap();
    assert!(
        Path::new(cwd).starts_with(root.join("lanes")),
        "the lane works in the worker's worktree: {rec}"
    );
    assert!(
        rec["session_file"]
            .as_str()
            .unwrap()
            .starts_with("worker:box:"),
        "{rec}"
    );
    let header: Value = serde_json::from_str(remote_text(&rec).lines().next().unwrap()).unwrap();
    assert_eq!(header["cwd"], cwd, "OMP runs in the worktree");
    assert_eq!(
        std::fs::read_to_string(Path::new(cwd).join("a.txt")).unwrap(),
        "1",
        "the worktree holds the pushed commit, not the edit"
    );
    // The thread under the owner's message, its kickoff naming the machine and the commit. The
    // lane's last words of its first turn may reach the thread too.
    let thread = asked.to_string();
    let kickoff = fake.wait(WAIT, |f| {
        f.bot_messages(&thread)
            .into_iter()
            .find(|m| m["content"].as_str().unwrap().starts_with("Testing on box"))
    });
    let first = kickoff["content"].as_str().unwrap();
    let os = if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    assert!(first.contains(&format!("box ({os}")), "{first}");

    // A report through the worker's bridge socket reaches the thread.
    let key = w.bridge_key(&rec["session_id"]);
    let hello = json!({ "ext": 1, "key": key, "session": rec["session_id"], "agent": "main", "renamed_tools": true });
    let (mut lb, welcome) = Bridge::connect(&w.socket(&hub_id), hello);
    assert_eq!(welcome["role"], "lane", "{welcome}");
    lb.tool(
        "r1",
        "cataly_work",
        &rec["session_id"],
        json!({ "op": "report", "text": "the box needs a fixture" }),
    );
    fake.wait(WAIT, |f| {
        f.bot_messages(&thread)
            .iter()
            .any(|m| m["content"] == "작업 세션 소식: the box needs a fixture")
            .then_some(())
    });
    // An owner message in the thread reaches the lane on the worker.
    fake.say(FakeDiscord::message(
        &thread,
        800_000_000_000_000_102,
        OWNER,
        "also check logout",
    ));
    hub.until(WAIT, || {
        remote_text(&rec)
            .contains("also check logout")
            .then_some(())
    });
    let submitted = lb.tool(
        "proof",
        "cataly_work",
        &rec["session_id"],
        json!({ "op": "submit", "evidence": "tests ran on box" }),
    );
    assert_ne!(submitted["error"], true, "{submitted}");
    let rec = hub.until(WAIT, || {
        let rec = record(&hub, "box-test");
        (rec["state"] == "closed").then_some(rec)
    });
    let receipt = rec["receipt"].to_string();
    assert!(
        receipt.contains("pass command sh (box): exit 7: worker-ready"),
        "{receipt}"
    );
    assert!(!Path::new(cwd).exists(), "{receipt}");
    drop((b, lb));
    hub.stop();
}

/// The worker's `serve` dies mid-lane (as when the machine or its network drops): the lane is lost,
/// its thread hears it in the owner's language, `worker.offline` and `worker.online` come once each,
/// and the lane comes back by itself on the same session file and takes messages.
#[test]
fn a_dropped_worker_lane_resumes_on_its_session() {
    dropped_worker_lane_resumes_on_its_session(false);
}

/// With new local sessions configured for Tern, the same worker recovery is still headless.
#[test]
fn mixed_runtime_dropped_worker_lane_resumes_headless_on_its_session() {
    dropped_worker_lane_resumes_on_its_session(true);
}

#[allow(clippy::too_many_lines)]
fn dropped_worker_lane_resumes_on_its_session(mixed: bool) {
    let fake = FakeDiscord::start();
    let (mut hub, repo) = if mixed {
        mixed_lane_hub()
    } else {
        lane_hub("")
    };
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    fake.thread(THREAD, CH);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!("{config}{}", fake.config(&token, OWNER, &[CH])));
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    let open = json!({
        "key": "drop", "title": "Survive a drop", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box", "thread": format!("discord:{THREAD}"),
    });
    let opened = lane(&hub, "open", &open).unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");
    let rec = record(&hub, "drop");
    if mixed {
        assert_eq!(stored_lane(&hub, "drop")["runtime"], "headless");
        assert_worker_headless_launch(&w, "drop");
    }
    let pid = w.serve_pid(&hub_id).unwrap();
    rustix_kill(pid);
    // Back on the same session: a second start of that session on the worker, the lane live.
    hub.until(WAIT, || {
        (w.tokens(&rec["session_id"]).len() >= 2).then_some(())
    });
    let back = hub.until(WAIT, || {
        let r = record(&hub, "drop");
        (r["live"] == true && r["lost"].is_null()).then_some(r)
    });
    assert_eq!(back["session_id"], rec["session_id"]);
    assert_eq!(back["session_file"], rec["session_file"]);
    assert_ne!(w.serve_pid(&hub_id), Some(pid), "a new serve took over");
    if mixed {
        assert_eq!(stored_lane(&hub, "drop")["runtime"], "headless");
        let tui =
            std::fs::read_to_string(hub.root.join("bin/omp-data/tui.jsonl")).unwrap_or_default();
        assert!(
            tui.is_empty(),
            "a worker lane opened a terminal block: {tui}"
        );
    }
    let lost = hub.events().into_iter().any(|e| {
        e["kind"] == "work.ended"
            && e.to_string().contains("drop")
            && e.to_string().contains("process gone")
    });
    assert!(lost, "{:?}", hub.event_kinds());
    let count = |kind: &str| hub.event_kinds().iter().filter(|k| *k == kind).count();
    assert_eq!(count("worker.offline"), 1);
    assert_eq!(count("worker.online"), 1);
    let notes = fake.wait(WAIT, |f| {
        let texts: Vec<String> = f
            .bot_messages(THREAD)
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .collect();
        texts
            .iter()
            .any(|t| t == "다시 연결돼서 이어서 해요")
            .then_some(texts)
    });
    assert!(
        notes.contains(&"작업 PC box 연결이 끊겼어요. 다시 연결되면 이어서 해요".to_string()),
        "{notes:?}"
    );
    lane(
        &hub,
        "send",
        &json!({ "key": "drop", "text": "after the drop" }),
    )
    .unwrap();
    hub.until(WAIT, || {
        remote_text(&back).contains("after the drop").then_some(())
    });
    hub.stop();
}

/// An unconfirmed remote write stays uncertain and is never repeated. Later messages still
/// reach the same conversation without a manual release.
#[test]
fn a_delivery_in_flight_at_a_drop_ends_in_doubt() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    let open = json!({
        "key": "flight", "title": "In flight", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    assert_eq!(lane(&hub, "open", &open).unwrap()["outcome"], "started");
    let rec = record(&hub, "flight");
    hub.until(WAIT, || {
        remote_text(&rec)
            .contains("Work session instructions")
            .then_some(())
    });
    // The worker's OMP takes the message, and the drop comes before its entry is written.
    let data = w.root.join("bin/omp-data");
    std::fs::write(data.join("noentry-once"), "").unwrap();
    lane(
        &hub,
        "send",
        &json!({ "key": "flight", "text": "in flight" }),
    )
    .unwrap();
    let written = || {
        std::fs::read_to_string(data.join("prompts"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("in flight"))
            .count()
    };
    // The prompt log precedes the fake OMP's decision to skip the session entry.
    // Wait until that decision is made; killing serve alone does not stop OMP at once.
    hub.until(WAIT, || {
        (written() == 1 && data.join("noentry-once.used").is_file()).then_some(())
    });
    rustix_kill(w.serve_pid(&hub_id).unwrap());
    // Back on the same session, the file without the entry: in doubt, told once, not resent.
    let doubt = hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "delivery.in_doubt" && e.to_string().contains("flight"))
    });
    assert!(doubt.to_string().contains("not resent"), "{doubt}");
    let back = record(&hub, "flight");
    assert_eq!(back["session_file"], rec["session_file"]);
    assert!(back["live"] == true && back["lost"].is_null(), "{back}");
    assert!(back["doubt"].is_string(), "{back}");
    let told = || {
        hub.events()
            .into_iter()
            .filter(|e| {
                e["kind"] == "work.alert"
                    && e["subject"] == "flight"
                    && e["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("닿았는지 확실하지 않아"))
            })
            .count()
    };
    hub.until(WAIT, || (told() > 0).then_some(()));
    // The next message goes without a release; the uncertain one is never sent again.
    lane(
        &hub,
        "send",
        &json!({ "key": "flight", "text": "after uncertainty" }),
    )
    .unwrap();
    hub.until(WAIT, || {
        remote_text(&back)
            .contains("after uncertainty")
            .then_some(())
    });
    assert_eq!(written(), 1, "the message in doubt was written again");
    assert!(!remote_text(&back).contains("in flight"));
    assert_eq!(told(), 1, "the lead hears it once: {:?}", hub.event_kinds());
    hub.stop();
}

/// SIGKILL, as a crash or a reboot ends the process.
fn rustix_kill(pid: i32) {
    let killed = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
}

/// A lane for a worker that is offline is queued, and starts by itself once the worker answers.
#[test]
fn a_lane_for_an_offline_worker_waits_and_starts() {
    lane_for_an_offline_worker_waits_and_starts(false);
}

#[test]
fn offline_workflow_launch_does_not_become_an_ordinary_brief_on_rollback() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &["--work", "2"]);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    let configured = format!(
        "{config}\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        repo.display()
    );
    hub.write_config(&format!(
        "{configured}\n[sessions]\nsuperkit_auto_update = false\n"
    ));
    hub.fixture("omp", "bridge", Some(""));
    hub.fixture("ssh", "down", Some(""));
    start(&mut hub);
    rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .execute("INSERT INTO meta VALUES ('superkit.enabled', 'on')", [])
        .unwrap();
    let open = |key, brief| {
        json!({
            "op": "work.open", "key": key, "title": "Wait for box", "request": brief,
            "checks": [{ "kind": "command", "argv": ["true"] }],
            "cwd": repo, "worker": "box"
        })
    };
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let mut managed = open("managed", "Plan this, do not implement it.");
    managed["workflow"] = json!("super-plan");
    for queued in [managed, open("ordinary", "Ordinary queued work.")] {
        let (result, error) = lead.tool(&queued);
        assert!(!error && result.contains("queued"), "{error}: {result}");
    }
    drop(lead);
    assert!(hub.stop().success());

    let prior = std::env::var("CATALY_PRIOR_WORKFLOW_READER").ok();
    if let Some(prior) = &prior {
        hub.write_config(&configured);
        hub.start_as(prior);
    } else {
        hub.start();
    }
    let queued = lane(&hub, "queued", &json!({})).unwrap();
    let held = |key: &str| {
        queued["queued"]
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["key"] == key)
            .unwrap()["held"]
            .as_str()
            .unwrap()
    };
    assert!(held("ordinary").contains("offline"), "{queued}");
    if prior.is_some() {
        assert!(
            held("managed").contains("unknown field `workflow`"),
            "{queued}"
        );
        eprintln!("prior reader held managed: {}", held("managed"));
    } else {
        assert!(held("managed").contains("offline"), "{queued}");
    }
    std::fs::remove_file(hub.root.join("bin/ssh-data/down")).unwrap();
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    assert!(doctor.status.success(), "{doctor:?}");
    let ordinary = hub.until(Duration::from_secs(8), || {
        let row = record(&hub, "ordinary");
        (row["live"] == true && row["state"] == "running").then_some(row)
    });
    assert!(remote_text(&ordinary).contains("Ordinary queued work."));
    if prior.is_some() {
        let refused = lane(&hub, "start", &json!({"key": "managed"})).unwrap_err();
        assert!(refused.contains("unknown field `workflow`"), "{refused}");
        assert!(record(&hub, "managed").is_null());
        eprintln!("prior reader delivered only the ordinary queued brief");
    } else {
        let managed = hub.until(Duration::from_secs(8), || {
            let row = record(&hub, "managed");
            (row["state"] == "held").then_some(row)
        });
        assert!(
            managed["reason"]
                .as_str()
                .unwrap()
                .contains("does not advertise managed super-plan")
        );
        assert!(!remote_text(&managed).contains("Plan this, do not implement it."));
    }
    assert!(hub.stop().success());
}

/// The same offline queue drains headless when new local sessions are configured for Tern.
#[test]
fn mixed_runtime_lane_for_an_offline_worker_waits_and_starts_headless() {
    lane_for_an_offline_worker_waits_and_starts(true);
}

fn lane_for_an_offline_worker_waits_and_starts(mixed: bool) {
    let (mut hub, repo) = if mixed {
        mixed_lane_hub()
    } else {
        lane_hub("")
    };
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    hub.fixture("ssh", "down", Some(""));
    let open = json!({
        "key": "later", "title": "Wait for box", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    let queued = lane(&hub, "open", &open).unwrap();
    let outcome = queued["outcome"].as_str().unwrap();
    assert!(outcome.starts_with("queued: box is offline"), "{queued}");
    assert!(record(&hub, "later").is_null());
    let listed = lane(&hub, "queued", &json!({})).unwrap();
    assert_eq!(listed["queued"][0]["key"], "later", "{listed}");
    // The worker comes back; the owner's doctor reaches it, and the lane starts there.
    std::fs::remove_file(hub.root.join("bin/ssh-data/down")).unwrap();
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    assert!(doctor.status.success(), "{doctor:?}");
    let rec = hub.until(WAIT, || {
        let r = record(&hub, "later");
        (r["live"] == true && r["state"] == "running").then_some(r)
    });
    assert_eq!(rec["worker"], "box");
    if mixed {
        assert_eq!(stored_lane(&hub, "later")["runtime"], "headless");
        assert_worker_headless_launch(&w, "later");
        let tui =
            std::fs::read_to_string(hub.root.join("bin/omp-data/tui.jsonl")).unwrap_or_default();
        assert!(
            tui.is_empty(),
            "a worker lane opened a terminal block: {tui}"
        );
    }
    assert!(
        remote_text(&rec).contains("Work session instructions"),
        "{rec}"
    );
    hub.stop();
}

/// Bridge channels stay with their worker: a lane's reconnect key works through its own worker's
/// socket only, never another worker's nor this machine's, and no worker can say hello as the lead.
#[test]
fn a_worker_bridge_reaches_only_its_own_lanes() {
    worker_bridge_reaches_only_its_own_lanes(false);
}

/// Worker-channel isolation is unchanged when the local lead uses Tern and worker lanes headless.
#[test]
fn mixed_runtime_worker_bridge_reaches_only_its_own_lanes() {
    worker_bridge_reaches_only_its_own_lanes(true);
}

fn worker_bridge_reaches_only_its_own_lanes(mixed: bool) {
    let (mut hub, repo) = if mixed {
        mixed_lane_hub()
    } else {
        lane_hub("")
    };
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        repo.display()
    ));
    let terns = mixed.then(|| TernRuntime::start(&hub));
    let w = WorkerBox::new(&hub, "box", 22);
    let other = WorkerBox::new(&hub, "other", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    enrol(&hub, &other, "dev@other", &[]);
    start(&mut hub);
    let open = json!({
        "key": "mine", "title": "Mine", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    assert_eq!(lane(&hub, "open", &open).unwrap()["outcome"], "started");
    let rec = record(&hub, "mine");
    let own = w.bridge_key(&rec["session_id"]);
    let hello = json!({ "ext": 1, "key": own, "session": rec["session_id"], "agent": "main" });
    let (_own, welcome) = Bridge::connect(&w.socket(&hub_id), hello);
    assert_eq!(welcome["role"], "lane", "{welcome}");
    let key = welcome["key"].clone();
    // The other worker is connected too, its socket open.
    assert!(hub.cli(&["worker", "doctor", "other"]).status.success());
    let again = json!({ "ext": 1, "key": key, "session": rec["session_id"], "agent": "main" });
    let (_x, through_other) = Bridge::connect(&other.socket(&hub_id), again.clone());
    assert_eq!(through_other["role"], "none", "{through_other}");
    assert!(
        through_other["reason"]
            .as_str()
            .unwrap()
            .contains("not a work session that runs on other"),
        "{through_other}"
    );
    let (_y, through_hub) = Bridge::connect(&hub.socket(), again);
    assert_eq!(through_hub["role"], "none", "{through_hub}");
    // The lead's session identity gets nothing through a worker.
    let lead_status = hub.until(WAIT, || {
        let v = hub.json(&["chat", "status", "--json"]);
        (v["phase"] == "live").then(|| v["session"].clone())
    });
    let lead = lead_status["session_id"].clone();
    if mixed {
        assert!(
            lead_status["reason"].is_null(),
            "the local Tern lead is held or faulted: {lead_status}"
        );
        assert_eq!(stored_lane(&hub, "mine")["runtime"], "headless");
        assert_worker_headless_launch(&w, "mine");
        let blocks = terns.as_ref().unwrap().blocks();
        assert_eq!(blocks.len(), 1, "only the local lead uses Tern: {blocks:?}");
        assert_eq!(blocks[0].tty, "yes", "{blocks:?}");
        assert!(!blocks[0].args.contains("rpc-ui"), "{blocks:?}");
    }
    let marker = json!({ "ext": 1, "marker": true, "session": lead, "agent": "main" });
    let (_z, as_lead) = Bridge::connect(&w.socket(&hub_id), marker);
    assert_eq!(as_lead["role"], "none", "{as_lead}");
    // A worker channel speaks only the bridge.
    let mut raw = UnixStream::connect(w.socket(&hub_id)).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    raw.write_all(b"{\"v\":1,\"id\":1,\"method\":\"lane.list\",\"params\":{}}\n")
        .unwrap();
    let mut reply = String::new();
    BufReader::new(raw).read_line(&mut reply).unwrap();
    assert!(reply.contains("carries only the bridge"), "{reply}");
    hub.stop();
    if let Some(terns) = terns {
        terns.finish();
    }
}

/// Placement guardrails still own the worker boundary under a terminal local runtime: an unknown
/// worker names that worker, and the enrolled per-worker lane cap refuses a second start before
/// anything is launched there.
#[test]
fn mixed_runtime_unknown_worker_and_worker_cap_are_enforced() {
    let (mut hub, repo) = mixed_lane_hub();
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &["--work", "1"]);
    start(&mut hub);
    let open = |key: &str, worker: &str| {
        json!({
            "key": key, "title": format!("Run {key}"), "brief": "Work.",
            "checks": [{
                "kind": "command",
                "argv": ["sh", "-c", "test \"$(cat a.txt)\" = 1 && pwd -P | grep -q /cataly/worker/ && printf worker-ready && exit 7"],
                "expected_exit": 7,
                "pattern": "^worker-ready$",
                "timeout": 10
            }],
            "cwd": repo, "worker": worker,
        })
    };
    let unknown = lane(&hub, "open", &open("missing-target", "missing")).unwrap_err();
    assert!(unknown.contains("no worker named missing"), "{unknown}");
    assert!(record(&hub, "missing-target").is_null());
    let opened = lane(&hub, "open", &open("cap-one", "box")).unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");
    assert!(
        opened["worker"]
            .as_str()
            .unwrap()
            .ends_with("uncommitted edits on the hub are never carried"),
        "{opened}"
    );
    assert_eq!(stored_lane(&hub, "cap-one")["runtime"], "headless");
    assert_worker_headless_launch(&w, "cap-one");
    let rec = record(&hub, "cap-one");
    let cwd = rec["cwd"].as_str().unwrap();
    let tree = PathBuf::from(cwd);
    let worker_root = w
        .root
        .join(format!("state/cataly/worker/{hub_id}"))
        .canonicalize()
        .unwrap();
    assert!(
        tree.starts_with(worker_root.join("lanes")),
        "the checkout is not a worker lane worktree: {rec}"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).unwrap(),
        "1",
        "the worker checkout does not hold the pushed commit: {rec}"
    );
    let refused = lane(&hub, "open", &open("cap-two", "box")).unwrap_err();
    assert!(
        refused.contains("its maximum of 1"),
        "the worker cap did not refuse the second lane: {refused}"
    );
    assert!(record(&hub, "cap-two").is_null());
    let argv = std::fs::read_to_string(w.root.join("bin/omp-data/argv")).unwrap_or_default();
    assert!(
        !argv.contains("/sessions/cap-two"),
        "the refused worker lane launched: {argv}"
    );
    let close = json!({ "key": "cap-one", "note": "done" });
    hub.until(WAIT, || match lane(&hub, "close", &close) {
        Ok(result) => Some(result),
        Err(why) if why.contains("undelivered or the work session is busy") => None,
        Err(why) => panic!("close failed: {why}"),
    });
    let closed = record(&hub, "cap-one");
    assert_eq!(closed["outcome"], "completed", "{closed}");
    let receipt = closed["receipt"].to_string();
    assert!(
        receipt.contains("pass command sh (box): exit 7: worker-ready"),
        "{receipt}"
    );
    assert!(
        !tree.exists(),
        "the worker worktree was not reaped: {receipt}"
    );
    let tui = std::fs::read_to_string(hub.root.join("bin/omp-data/tui.jsonl")).unwrap_or_default();
    assert!(
        tui.is_empty(),
        "a worker lane opened a terminal block: {tui}"
    );
    hub.stop();
}

#[test]
fn model_picker_uses_omp_settings_from_the_chosen_host() {
    let fake = FakeDiscord::start();
    let (mut hub, repo) = lane_hub("");
    fake.channel(CH, 0, None);
    let token = hub.private_file("token", "fake-token");
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&format!(
        "{config}[hub]\nlanguage = \"en\"\n[lead]\nmodel = \"fake/primary:low\"\nthinking = \"high\"\ncwd = \"{}\"\n\
         [fallback.chains]\nslow = [\"fake/backup:low\"]\n{}guild = \"{}\"\n\
         [destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{CH}\"\n",
        repo.display(),
        fake.config(&token, OWNER, &[CH]),
        support::discord::GUILD,
    ));
    hub.fixture(
        "omp",
        "model-roles.json",
        Some(r#"{"value":{"default":"fake/hub-only"}}"#),
    );
    let worker = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &worker, "dev@box", &[]);
    let worker_roles = worker.root.join("bin/omp-data/model-roles.json");
    std::fs::write(&worker_roles, r#"{"value":{"default":"fake/worker-only"}}"#).unwrap();
    // The worker registers the same spelling as a literal ID. Its own resolver must win.
    std::fs::write(
        worker.root.join("bin/omp-data/literal"),
        "fake/primary:low\n",
    )
    .unwrap();
    start(&mut hub);
    let open = json!({
        "key": "box-model", "title": "Model on box", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    assert_eq!(lane(&hub, "open", &open).unwrap()["outcome"], "started");
    hub.until(WAIT, || {
        (hub.json(&["chat", "status", "--json"])["phase"] == "live"
            && hub.json(&["status", "discord", "--json"])["healthy"] == true)
            .then_some(())
    });
    let panel_id = fake.wait(WAIT, |f| {
        f.bot_messages(CH).into_iter().find_map(|message| {
            (message["flags"] == 1 << 15).then(|| message["id"].as_str().unwrap().to_string())
        })
    });
    let panel = ModelPanel::new(&fake, CH, OWNER);
    let targets = panel.targets(&panel_id);
    for (label, configured, discovered) in [
        ("Cataly", "fake/primary:high", Some("fake/hub-only")),
        (
            "Work session box-model",
            "fake/primary:low:high",
            Some("fake/worker-only"),
        ),
        ("Work session box-model", "fake/primary:low:high", None),
    ] {
        if discovered.is_none() {
            std::fs::remove_file(&worker_roles).unwrap();
        }
        let binding = target_binding(&targets, label);
        let menu = panel.choices(&targets, binding);
        let picker = component(&menu, &format!("ops:model:pick:{binding}"));
        let options: Vec<_> = picker["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["value"].as_str().unwrap())
            .collect();
        let mut expected = vec![configured, "fake/primary"];
        expected.extend(discovered);
        assert_eq!(options, expected, "{label}: {menu}");
    }
    assert!(hub.stop().success());
}

/// A worker that failed is asked again only after a minute, by itself: still down at the first
/// retry, up at the next, and the queued lane starts then. Its state changes are told once each.
#[test]
fn an_offline_worker_is_tried_again_each_minute() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    hub.fixture("ssh", "down", Some(""));
    let open = json!({
        "key": "retry", "title": "Retry box", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    let queued = lane(&hub, "open", &open).unwrap();
    assert!(
        queued["outcome"].as_str().unwrap().starts_with("queued: "),
        "{queued}"
    );
    let log = hub.root.join("bin/ssh-data/log");
    let tries = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "dev@box:22")
            .count()
    };
    let first = tries();
    let failed_at = std::time::Instant::now();
    hub.until(Duration::from_secs(120), || (tries() > first).then_some(()));
    let waited = failed_at.elapsed();
    assert!(
        waited >= Duration::from_secs(55),
        "the retry waited a minute: {waited:?}"
    );
    // Still down at the first retry; up for the next.
    std::fs::remove_file(hub.root.join("bin/ssh-data/down")).unwrap();
    let rec = hub.until(Duration::from_secs(120), || {
        let r = record(&hub, "retry");
        (r["live"] == true).then_some(r)
    });
    assert_eq!(rec["worker"], "box");
    let kinds = hub.event_kinds();
    let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
    assert_eq!(count("worker.offline"), 1, "{kinds:?}");
    assert_eq!(count("worker.online"), 1, "{kinds:?}");
    hub.stop();
}

fn worker_resume_preserves_work(kind: &str) {
    let (mut hub, repo) = lane_hub("");
    std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-qm", "ignore fixture"]);
    git(&repo, &["push", "-q", "origin", "HEAD:main"]);
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    lane(
        &hub,
        "open",
        &json!({
            "key":"preserve", "title":"Preserve worker work", "brief":"Work.",
            "checks":[{"kind":"command","argv":["true"]}], "cwd":repo, "worker":"box"
        }),
    )
    .unwrap();
    let before = record(&hub, "preserve");
    let tree = PathBuf::from(before["cwd"].as_str().unwrap());
    let files: &[(&str, &str)] = match kind {
        "dirty" => &[("a.txt", "tracked work"), ("new.txt", "untracked work")],
        "commit" => &[("a.txt", "unpushed work")],
        "ignored" => &[("ignored.txt", "unique ignored work")],
        _ => panic!("unknown case"),
    };
    for (file, text) in files {
        std::fs::write(tree.join(file), text).unwrap();
    }
    if kind == "commit" {
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "-qm", "unpublished"]);
    }
    let bin = w.root.join("bin");
    std::fs::rename(bin.join("omp"), bin.join("omp-real")).unwrap();
    std::fs::write(bin.join("omp"),
        "#!/bin/sh\nfor arg do\n case \"$arg\" in --resume=*) cat >/dev/null; exit 1;; esac\ndone\nexec \"$(dirname \"$0\")/omp-real\" \"$@\"\n").unwrap();
    std::fs::set_permissions(bin.join("omp"), std::fs::Permissions::from_mode(0o700)).unwrap();
    rustix_kill(w.serve_pid(&hub_id).unwrap());
    // The failed resume holds the work session with the timeout as its reason.
    let after = hub.until(Duration::from_secs(400), || {
        let r = record(&hub, "preserve");
        r["lost"]
            .as_str()
            .is_some_and(|lost| lost.contains("Timeout"))
            .then_some(r)
    });
    assert_eq!(after["state"], "held", "{after}");
    assert!(
        after["lost"].as_str().unwrap().contains("Timeout"),
        "{after}"
    );
    assert_eq!(after["worktrees"], json!([tree]));
    for field in [
        "session_id",
        "session_file",
        "cwd",
        "worktrees",
        "thread",
        "run_id",
    ] {
        assert_eq!(after[field], before[field], "{field}: {after}");
    }
    assert_eq!(after["live"], false);
    for (file, text) in files {
        assert_eq!(std::fs::read_to_string(tree.join(file)).unwrap(), *text);
    }
    hub.stop();
}

#[test]
fn worker_resume_timeout_keeps_dirty_worktree() {
    worker_resume_preserves_work("dirty");
}

#[test]
fn worker_resume_timeout_keeps_unpushed_worktree() {
    worker_resume_preserves_work("commit");
}

#[test]
fn worker_resume_timeout_keeps_ignored_worktree() {
    worker_resume_preserves_work("ignored");
}

#[test]
fn worker_close_without_durable_reap_keeps_worktree() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    hub.env.push((
        "CATALY_FAULT".into(),
        PathBuf::from("lane_after_close_intent"),
    ));
    start(&mut hub);
    lane(
        &hub,
        "open",
        &json!({
            "key":"close-crash", "title":"Keep unknown writers", "brief":"Work.",
            "checks":[{"kind":"command","argv":["true"]}], "cwd":repo, "worker":"box"
        }),
    )
    .unwrap();
    let before = record(&hub, "close-crash");
    let tree = PathBuf::from(before["cwd"].as_str().unwrap());
    let _ = lane(&hub, "close", &json!({"key":"close-crash","note":"done"}));
    hub.wait_exit(WAIT);
    hub.env.retain(|(key, _)| key != "CATALY_FAULT");
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "close-crash");
        (rec["state"] == "closed").then_some(rec)
    });
    assert!(tree.is_dir(), "{after}");
    assert_eq!(after["run_id"], before["run_id"]);
    assert!(
        after["receipt"]
            .to_string()
            .contains("writer exit is unconfirmed"),
        "{after}"
    );
    hub.stop();
}
