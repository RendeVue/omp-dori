#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Mutex as StdMutex;

use super::*;
use crate::config::session::MemoryBackend;
use crate::host::testing::spec;

type Seen = Arc<StdMutex<Vec<Value>>>;

/// What OMP's resolver answers for `selector` with no literal colon IDs in its catalogue: the
/// base model, the suffix level, and `observed` as the level it runs.
fn resolution(selector: &str, observed: Option<&str>) -> Value {
    let levels = crate::config::session::THINKING;
    let (base, level) = match selector.rsplit_once(':') {
        Some((base, level)) if levels.contains(&level) => (base, Some(level)),
        _ => (selector, None),
    };
    let (base, upstream) = base
        .rsplit_once('@')
        .map_or((base, None), |(base, upstream)| (base, Some(upstream)));
    let (provider, id) = base.split_once('/').unwrap();
    json!({ "model_resolution": { "version": 1, "selector": selector, "provider": provider,
        "id": id, "upstream": upstream, "observed_upstream": upstream,
        "thinking": { "requested": level, "observed": observed.or(level) } } })
}

/// A bridge stand-in: records each command and answers it with `answer`; the read-only
/// `model.resolve` is answered as OMP resolves the selector and not recorded.
fn fake_bridge(
    port: &Arc<Port>,
    answer: impl Fn(&Value) -> Value + Send + 'static,
) -> (Seen, mpsc::Sender<Response>) {
    fake_bridge_with_resolver(
        port,
        |cmd| resolution(cmd["selector"].as_str().unwrap(), None),
        answer,
    )
}

fn fake_bridge_with_resolver(
    port: &Arc<Port>,
    resolve: impl Fn(&Value) -> Value + Send + 'static,
    answer: impl Fn(&Value) -> Value + Send + 'static,
) -> (Seen, mpsc::Sender<Response>) {
    let (tx, mut rx) = mpsc::channel::<Response>(64);
    let seen: Seen = Arc::default();
    let (port, log) = (Arc::clone(port), Arc::clone(&seen));
    tokio::spawn(async move {
        while let Some(response) = rx.recv().await {
            let line: Value = serde_json::from_str(response.to_line().trim()).unwrap();
            let cmd = line["item"]["cmd"].clone();
            if cmd.is_null() {
                continue;
            }
            let mut reply = if cmd["op"] == "model.resolve" {
                resolve(&cmd)
            } else {
                log.lock().unwrap().push(cmd.clone());
                answer(&cmd)
            };
            reply["n"] = cmd["n"].clone();
            port.reply(&reply);
        }
    });
    (seen, tx)
}

fn transcript(session: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{session}.jsonl"))
}

fn hello(session: &str, pid: u64) -> Value {
    json!({ "session": session, "file": transcript(session), "pid": pid, "idle": true,
        "model": "fake/primary", "goal": { "status": "active" }, "model_resolution_version": 1,
        "model_change_proof": true })
}

/// The hello of a bridge older than the hub: no model-resolution capability.
fn old_hello(session: &str, pid: u64) -> Value {
    let mut hello = hello(session, pid);
    hello
        .as_object_mut()
        .unwrap()
        .remove("model_resolution_version");
    hello
}

/// A port whose oversized deliveries would spill to the temp folder; tests that spill use
/// `port_in` with a scratch directory.
fn port() -> (Arc<Port>, oneshot::Receiver<()>) {
    port_in(std::env::temp_dir())
}

fn port_in(spill: PathBuf) -> (Arc<Port>, oneshot::Receiver<()>) {
    Port::new(
        &spec("t1", None),
        spill,
        Latency::default(),
        Duration::from_millis(300),
    )
}

async fn bound(answer: impl Fn(&Value) -> Value + Send + 'static) -> (Session, Seen) {
    bound_in(std::env::temp_dir(), answer).await
}

async fn bound_in(
    spill: PathBuf,
    answer: impl Fn(&Value) -> Value + Send + 'static,
) -> (Session, Seen) {
    let (port, attached) = port_in(spill);
    let (seen, tx) = fake_bridge(&port, answer);
    port.attach(&hello("s1", 42), "k1", tx, false).unwrap();
    attached.await.unwrap();
    let started = port.bind(&spec("t1", None)).await.unwrap();
    assert_eq!(
        (started.session_id.as_str(), started.pid, started.held),
        ("s1", Some(42), None)
    );
    // As a hub start does: the bridge's link is accepted and the bound resolution shared.
    let links = Arc::new(super::super::bridge::Links::default());
    links.connect("t1", Role::Lane, "k1", "s1");
    port.share_resolution(&links);
    (Session { port, links }, seen)
}

fn delivery(text: &str, steer: bool) -> Delivery {
    Delivery {
        expected_session: "s1".into(),
        text: text.into(),
        timing: Timing::Any,
        steer,
        fresh: true,
    }
}

#[tokio::test]
async fn missing_tern_is_refused_with_an_install_hint() {
    let (store, writer, dir) = crate::store::tests::open_temp("tern-missing");
    let tern = Tern {
        program: None,
        block_session: None,
        omp: "omp".into(),
        state: dir.to_path_buf(),
        store,
        socket: dir.join("hub.sock"),
        spill: dir.join("spill"),
        extra_flags: Vec::new(),
        agent_start: Latency::default(),
        links: Arc::default(),
    };
    let (_keep, cancel) = tokio::sync::watch::channel(false);
    let Err(StartError::Refused(reason)) = tern.start_supervised(spec("t0", None), cancel).await
    else {
        panic!("a start without Tern must be refused");
    };
    assert!(reason.contains("install Tern"), "{reason}");
    drop(tern);
    writer.join().unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_terminal_start_requires_a_confirmed_block_close() {
    use crate::host::startup::Cleanup;
    use std::os::unix::fs::PermissionsExt as _;

    for (exit, expected) in [(0, Cleanup::LocalReaped), (1, Cleanup::Unknown)] {
        let (store, writer, dir) = crate::store::tests::open_temp("tern-cleanup");
        lead_overlay(&dir);
        let program = dir.join("tern");
        let opened = dir.join("opened");
        std::fs::write(&program, format!(
            "#!/bin/sh\ncase \"$1\" in\nnew) touch '{}'; printf '{{\"session\":1,\"tab\":2,\"block\":3}}\\n';;\nclose) exit {exit};;\nesac\n",
            opened.display(),
        )).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tern = Tern {
            program: Some(program),
            block_session: None,
            omp: "omp".into(),
            state: dir.to_path_buf(),
            store,
            socket: dir.join("hub.sock"),
            spill: dir.join("spill"),
            extra_flags: Vec::new(),
            agent_start: Latency::default(),
            links: Arc::default(),
        };
        let (cancel, receive) = watch::channel(false);
        let task = tokio::spawn(async move {
            tern.start_supervised(spec("cancelled", None), receive)
                .await
        });
        timeout(Duration::from_secs(10), async {
            while !opened.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.send_replace(true);
        let Err(error) = task.await.unwrap() else {
            panic!("cancelled startup bound")
        };
        assert!(
            matches!(error, StartError::Startup { cleanup, .. } if cleanup == expected),
            "{error:?}"
        );
        assert_eq!(
            super::super::lead::ownership::reconcile(&dir, "cancelled")
                .await
                .unwrap(),
            expected
        );
        writer.join().unwrap().unwrap();
    }
}

#[test]
fn the_block_runs_omp_with_the_token_and_without_rpc_flags() {
    let (store, writer, state) = crate::store::tests::open_temp("tern-argv");
    let tern = Tern {
        program: Some("/bin/tern".into()),
        block_session: Some("work".into()),
        omp: "/bin/omp".into(),
        state: state.to_path_buf(),
        store,
        socket: "/run/hub.sock".into(),
        spill: "/state/files".into(),
        extra_flags: Vec::new(),
        agent_start: Latency::default(),
        links: Arc::default(),
    };
    let s = spec("t2", None);
    assert!(
        tern.argv(Path::new("/bin/tern"), &s, "tok", None).is_err(),
        "no overlay, no pins: refused"
    );
    let lead = crate::omp::tools::Role::Lead;
    let agent = crate::sys::fs::tests::scratch("tern-memory");
    let memory = agent.join("cataly-worker-memory");
    crate::sys::fs::ensure_private_dir(&memory).unwrap();
    let database = memory.join("mnemopi.db");
    crate::omp::launch::write_overlay(
        &state,
        None,
        lead,
        crate::omp::tools::Eval::Ask,
        MemoryBackend::Mnemopi,
        Some(&database),
    )
    .unwrap();
    let asked = tern.argv(Path::new("/bin/tern"), &s, "tok", None).unwrap();
    let exe = asked.iter().position(|a| a == "/bin/omp").unwrap();
    let end = exe - usize::from(cfg!(windows));
    assert_eq!(asked[end - 5], "CATALY_WORKER_MEMORY_SINK=on");
    assert_eq!(
        asked[end - 4],
        format!("CATALY_WORKER_MEMORY_DB={}", database.display())
    );
    assert_eq!(
        asked[end - 3..end],
        ["PI_PY=1", "PI_JS=1", "CATALY_MANAGED_SUPERKIT=off"],
        "eval = \"ask\", managed Superkit off"
    );
    assert!(!asked[exe + 1..].iter().any(|a| a == "-e"));
    crate::omp::launch::write_overlay(
        &state,
        None,
        lead,
        crate::omp::tools::Eval::Deny,
        MemoryBackend::default(),
        None,
    )
    .unwrap();
    let argv = tern
        .argv(
            Path::new("/bin/tern"),
            &s,
            "tok",
            Some(Path::new("/state/managed runtime")),
        )
        .unwrap();
    let head: Vec<&str> = argv.iter().take(5).map(String::as_str).collect();
    assert_eq!(head, ["/bin/tern", "new", "tab", "work", "--json"]);
    let at = argv.iter().position(|a| a == "--").unwrap();
    #[cfg(unix)]
    assert_eq!(argv[at + 1], "/usr/bin/env");
    #[cfg(windows)]
    {
        assert_eq!(Path::new(&argv[at + 1]), std::env::current_exe().unwrap());
        assert_eq!(argv[at + 2], "--internal-tern");
    }
    let start = at + 2 + usize::from(cfg!(windows));
    assert_eq!(argv[start], "CATALY_LAUNCH=tok");
    assert_eq!(argv[start + 1], "CATALY_SOCKET=/run/hub.sock");
    assert_eq!(argv[start + 2], "PI_NOTIFICATIONS=off");
    let exe = argv.iter().position(|a| a == "/bin/omp").unwrap();
    let end = exe - usize::from(cfg!(windows));
    #[cfg(windows)]
    assert_eq!(argv[end], "--");
    assert!(end > start + 2);
    assert_eq!(argv[end - 5], "CATALY_WORKER_MEMORY_SINK=off");
    assert_eq!(argv[end - 4], "CATALY_WORKER_MEMORY_DB=");
    // Policy pins follow the profile overrides. The tab's inherited PI_PY/PI_JS (or a
    // `.env` one) must not re-enable eval, independently of the managed extension pin.
    assert_eq!(
        argv[end - 3..end],
        ["PI_PY=0", "PI_JS=0", "CATALY_MANAGED_SUPERKIT=on"]
    );
    assert!(!argv.iter().any(|a| a == "rpc-ui" || a == "--approval-mode"));
    assert!(argv[exe + 1..].iter().any(|a| a == "--allow-home"));
    assert!(argv.iter().any(|a| a == "--model=fake/primary"));
    assert!(
        argv[exe + 1..]
            .windows(2)
            .any(|pair| pair == ["-e", "/state/managed runtime"])
    );
    // What Tern 0.9.36 prints for `tern new tab --json`.
    let printed = br#"{"session": 1, "tab": 8589934593, "block": 8589934594}"#;
    assert_eq!(block_id(printed).as_deref(), Some("8589934594"));
    drop(tern);
    writer.join().unwrap().unwrap();
}

#[tokio::test]
async fn deliveries_go_through_the_bridge_and_not_current_keeps_them_pending() {
    let spill = crate::sys::fs::tests::scratch("tern-spill");
    let (session, seen) = bound_in(spill.to_path_buf(), |cmd| match cmd["id"].as_str() {
        Some("busy0001") => json!({ "refused": "not current" }),
        _ => json!({ "sent": true }),
    })
    .await;
    assert_eq!(session.snapshot().status, Status::Idle);
    let out = session
        .deliver(delivery("[cataly:ab12cd34] hello", false))
        .await;
    assert!(matches!(
        out,
        DeliverOutcome::Delivered {
            turn_started: true,
            ..
        }
    ));
    let first = seen.lock().unwrap()[0].clone();
    assert_eq!(
        (
            first["op"].as_str(),
            first["id"].as_str(),
            first["mode"].as_str()
        ),
        (Some("deliver"), Some("ab12cd34"), Some("wake"))
    );
    assert_eq!(first["session"], "s1");
    // OMP stores the delivery before its turn starts: working from the reply on, not idle.
    assert_eq!(session.snapshot().status, Status::Working);
    session.port.event(&json!({ "kind": "agent_start" }));
    session.port.event(&json!({ "kind": "agent_end" }));
    assert_eq!(session.snapshot().status, Status::Idle);
    // A user's switch in progress: refused "not current" and kept pending (check 2).
    let out = session
        .deliver(delivery("[cataly:busy0001] later", false))
        .await;
    assert_eq!(
        out,
        DeliverOutcome::NotReady(Status::Idle, "not current".into())
    );
    // Steering needs a running turn; another session is never written.
    assert!(matches!(
        session.deliver(delivery("x", true)).await,
        DeliverOutcome::Refused(_)
    ));
    // Text over the size limit can never be written: a typed refusal the inbox can fail.
    assert!(matches!(
        session
            .deliver(delivery(&"x".repeat(TEXT_MAX + 1), false))
            .await,
        DeliverOutcome::TooLarge(_)
    ));
    let mut other = delivery("x", false);
    other.expected_session = "s9".into();
    assert!(matches!(
        session.deliver(other).await,
        DeliverOutcome::NotReady(..)
    ));
    // A turn starts and the session is working: a steer goes as a steer.
    session.port.event(&json!({ "kind": "agent_start" }));
    assert_eq!(session.snapshot().status, Status::Working);
    assert!(matches!(
        session
            .deliver(delivery("[cataly:5e5e5e5e] steer", true))
            .await,
        DeliverOutcome::Delivered {
            turn_started: false,
            ..
        }
    ));
    assert_eq!(seen.lock().unwrap().last().unwrap()["mode"], "steer");
    session
        .port
        .event(&json!({ "kind": "agent_end", "will_continue": false }));
    assert_eq!(session.snapshot().status, Status::Idle);
    // Over 64 KiB goes to a file the agent is pointed at.
    let big = format!("[cataly:b16b16b1]\n{}", "y".repeat(70 * 1024));
    let _ = session.deliver(delivery(&big, false)).await;
    let text = seen.lock().unwrap().last().unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.starts_with("[cataly:b16b16b1]") && text.contains("delivery-b16b16b1.txt"));
    assert!(spill.join("delivery-b16b16b1.txt").exists());
}

#[tokio::test]
async fn interrupt_model_goal_and_shutdown_are_bridge_commands() {
    // A create is refused "busy" once (OMP restoring its saved modes), then enters goal mode.
    let refused = AtomicBool::new(false);
    let (session, seen) = bound(move |cmd| match cmd["op"].as_str() {
        Some("interrupt") => json!({ "idle": true }),
        Some("model") => {
            let mut reply = resolution(cmd["model"].as_str().unwrap(), None);
            reply["model"] = json!("fake/second");
            reply
        }
        Some("goal") if cmd["action"] == "enter" => {
            if refused.swap(true, Ordering::SeqCst) {
                json!({ "goal": { "status": "active", "objective": cmd["objective"] } })
            } else {
                json!({ "refused": "busy: The session's saved modes are still being restored" })
            }
        }
        Some("goal") => json!({ "goal": { "status": "paused" } }),
        Some("state") => json!({ "idle": true, "session": "s1", "file": transcript("s1"),
            "goal": { "status": "paused" } }),
        _ => json!({}),
    })
    .await;
    assert_eq!(session.interrupt(None).await.unwrap(), "idle");
    // A named turn is refused before anything is sent: the bridge cannot hold a command to it.
    assert!(
        session
            .interrupt(Some(1))
            .await
            .unwrap_err()
            .contains("cannot be named")
    );
    assert_eq!(
        session.set_model("fake/second:high").await.unwrap().model(),
        "fake/second"
    );
    assert_eq!(session.snapshot().model.as_deref(), Some("fake/second"));
    assert_eq!(session.snapshot().thinking.as_deref(), Some("high"));
    let goal = session.goal("pause", None).await.unwrap();
    assert_eq!(goal.status, GoalStatus::Paused);
    assert_eq!(
        session.goal("get", None).await.unwrap().status,
        GoalStatus::Paused
    );
    let goal = session.goal("create", Some("x")).await.unwrap();
    assert_eq!(
        (goal.status, goal.objective.as_deref()),
        (GoalStatus::Active, Some("x"))
    );
    assert!(session.goal("drop", None).await.is_err());
    let ops: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|c| c["op"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ops, ["interrupt", "model", "goal", "state", "goal", "goal"]);
    // Shutdown: asked, then OMP reports it is going.
    let port = Arc::clone(&session.port);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        port.event(&json!({ "kind": "session_shutdown" }));
    });
    let record = session.close(false).await.unwrap();
    assert_eq!(record.how, "clean");
    assert!(!session.alive());
}

/// The hub's own interrupt ends a turn that only waited for background work: OMP folds that work's
/// result in without starting a turn, so the session is idle and its inbox goes as a wake (#486).
#[tokio::test]
async fn an_interrupted_turn_awaiting_background_work_is_idle() {
    let (session, seen) = bound(|cmd| match cmd["op"].as_str() {
        Some("deliver") => json!({ "sent": true }),
        _ => json!({}),
    })
    .await;
    session.port.event(&json!({ "kind": "agent_start" }));
    assert_eq!(session.snapshot().status, Status::Working);
    assert_eq!(session.interrupt(None).await.unwrap(), "interrupted");
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    let waiting = session.snapshot();
    assert_eq!(waiting.status, Status::Idle);
    // The job runs on: stop, update, sleep and rollover wait for OMP to settle.
    assert!(waiting.background_pending);
    assert!(waiting.busy().is_some());
    assert!(!waiting.settled_idle());
    // Idle: the message starts a turn rather than a steer of one that never resumes.
    assert!(matches!(
        session
            .deliver(delivery("[cataly:4a4a4a4a] after the interrupt", false))
            .await,
        DeliverOutcome::Delivered {
            turn_started: true,
            ..
        }
    ));
    assert_eq!(seen.lock().unwrap().last().unwrap()["mode"], "wake");
    // A later turn ends settled, as OMP does once the job is done.
    session.port.event(&json!({ "kind": "agent_start" }));
    session.port.event(&json!({ "kind": "agent_end" }));
    let settled = session.snapshot();
    assert!(!settled.background_pending);
    assert_eq!(settled.busy(), None);
    assert!(settled.settled_idle());
}

/// A turn that ends awaiting background work without the hub's interrupt stays working: OMP starts
/// its run when the work completes, and the inbox sends a follow-up it will take (#434).
#[tokio::test]
async fn an_awaiting_turn_the_hub_did_not_interrupt_stays_working() {
    let (session, _seen) = bound(|_| json!({})).await;
    session.port.event(&json!({ "kind": "agent_start" }));
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    assert_eq!(session.snapshot().status, Status::Working);
}

/// An interrupt that finds the bridge idle clears the working state the hub still held, instead of
/// leaving it working with nothing to interrupt (#486).
#[tokio::test]
async fn an_interrupt_that_finds_the_bridge_idle_clears_the_working_state() {
    let (session, _seen) = bound(|cmd| match cmd["op"].as_str() {
        Some("interrupt") => json!({ "idle": true }),
        _ => json!({}),
    })
    .await;
    // The hub saw a turn start and never read its end.
    session.port.event(&json!({ "kind": "agent_start" }));
    assert_eq!(session.snapshot().status, Status::Working);
    assert_eq!(session.interrupt(None).await.unwrap(), "idle");
    assert_eq!(session.snapshot().status, Status::Idle);
}

/// #486: the bridge reports whether background work is still pending, so the hub releases the
/// session when the job ends without a turn (OMP folds its result in silently).
#[tokio::test]
async fn an_interrupted_turn_awaiting_background_work_settles_when_the_bridge_reports_it() {
    let pending = Arc::new(AtomicBool::new(true));
    let ask = Arc::clone(&pending);
    let (session, _seen) = bound(move |cmd| match cmd["op"].as_str() {
        Some("state") => json!({ "idle": true, "async_pending": ask.load(Ordering::SeqCst),
            "session": "s1", "file": transcript("s1") }),
        _ => json!({}),
    })
    .await;
    session.port.event(&json!({ "kind": "agent_start" }));
    session.interrupt(None).await.unwrap();
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    let waiting = session.snapshot();
    assert_eq!(waiting.status, Status::Idle);
    assert!(waiting.background_pending);
    assert!(waiting.busy().is_some());
    // Still pending: a state answer that says so changes nothing.
    session.refresh().await.unwrap();
    assert!(session.snapshot().background_pending);
    // The job ends with no turn: the bridge reports it gone, and the hub lets go.
    pending.store(false, Ordering::SeqCst);
    session.refresh().await.unwrap();
    let settled = session.snapshot();
    assert!(!settled.background_pending, "{settled:?}");
    assert_eq!(settled.status, Status::Idle);
    assert_eq!(settled.busy(), None);
    assert!(settled.settled_idle());
}

/// A bridge that reconnects while the interrupted turn's job runs keeps the session busy; only a
/// hello that says the work is gone releases it (#486).
#[tokio::test]
async fn a_reconnect_keeps_the_wait_until_the_hello_says_the_work_is_gone() {
    let (session, _seen) = bound(|_| json!({})).await;
    session.port.event(&json!({ "kind": "agent_start" }));
    session.interrupt(None).await.unwrap();
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    assert!(session.snapshot().background_pending);
    let reconnect = |from: &str, key: &str, pending: Option<bool>| {
        session.port.detach(from);
        let (tx, _rx) = mpsc::channel::<Response>(8);
        let mut hello = hello("s1", 42);
        if let Some(pending) = pending {
            hello["async_pending"] = json!(pending);
        }
        session.port.attach(&hello, key, tx, false).unwrap();
        session.snapshot()
    };
    for (from, key, pending) in [("k1", "k2", Some(true)), ("k2", "k3", None)] {
        let after = reconnect(from, key, pending);
        assert_eq!(after.status, Status::Idle, "{pending:?}: {after:?}");
        assert!(after.background_pending, "{pending:?}: {after:?}");
        assert!(after.busy().is_some(), "{pending:?}: {after:?}");
    }
    let released = reconnect("k3", "k4", Some(false));
    assert!(!released.background_pending, "{released:?}");
    assert_eq!(released.busy(), None);
    assert!(released.settled_idle());
}

/// A second interrupt that aborts nothing must not drop the first one's mark: the turn it stopped
/// still awaits its background work, so the session stays idle for input and busy for stop (#486).
#[tokio::test]
async fn a_second_interrupt_answered_idle_keeps_the_first_ones_mark() {
    let calls = Arc::new(StdMutex::new(0u32));
    let seen_calls = Arc::clone(&calls);
    let (session, _seen) = bound(move |cmd| match cmd["op"].as_str() {
        Some("interrupt") => {
            let mut n = seen_calls.lock().unwrap();
            *n += 1;
            if *n == 1 {
                json!({})
            } else {
                json!({ "idle": true })
            }
        }
        Some("state") => json!({ "idle": true, "session": "s1", "file": transcript("s1") }),
        _ => json!({}),
    })
    .await;
    session.port.event(&json!({ "kind": "agent_start" }));
    assert_eq!(session.interrupt(None).await.unwrap(), "interrupted");
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    assert_eq!(session.interrupt(None).await.unwrap(), "idle");
    let after = session.snapshot();
    assert_eq!(after.status, Status::Idle, "{after:?}");
    assert!(after.background_pending, "{after:?}");
    assert!(after.busy().is_some(), "{after:?}");
    // And a refresh that reports the bridge idle does not release it either.
    session.refresh().await.unwrap();
    assert_eq!(session.snapshot().status, Status::Idle);
    assert!(session.snapshot().background_pending);
}

/// The bridge answers `interrupt` with `idle` when OMP is not streaming, which is also true for a
/// turn that only awaits background work the hub did NOT interrupt: OMP starts a turn for that work
/// when it completes, so the hub keeps it working (#434, #486).
#[tokio::test]
async fn an_interrupt_answered_idle_keeps_an_awaiting_turn_working() {
    let (session, _seen) = bound(|cmd| match cmd["op"].as_str() {
        Some("interrupt") => json!({ "idle": true }),
        Some("state") => json!({ "idle": true, "session": "s1", "file": transcript("s1") }),
        _ => json!({}),
    })
    .await;
    session.port.event(&json!({ "kind": "agent_start" }));
    session.port.event(&json!({
        "kind": "agent_end", "will_continue": true, "awaiting": true
    }));
    assert_eq!(session.snapshot().status, Status::Working);
    assert_eq!(session.interrupt(None).await.unwrap(), "idle");
    assert_eq!(
        session.snapshot().status,
        Status::Working,
        "the work still runs"
    );
    assert!(!session.snapshot().background_pending);
    // A refresh reporting the bridge idle keeps it working too: its idle is OMP's `isIdle`.
    session.refresh().await.unwrap();
    assert_eq!(session.snapshot().status, Status::Working);
}

#[tokio::test]
async fn approvals_block_and_are_never_answered_but_mirrored_forms_are() {
    let (session, seen) = bound(|_| json!({})).await;
    session
        .port
        .event(&json!({ "kind": "tool_approval_requested", "call": "c1", "tool": "bash" }));
    let snap = session.snapshot();
    assert_eq!(snap.status, Status::Blocked);
    let err = session
        .answer("s1", "c1", &json!({ "value": "Approve once" }))
        .await
        .unwrap_err();
    assert!(err.contains("person at the terminal"), "{err}");
    session
        .port
        .event(&json!({ "kind": "tool_approval_resolved", "call": "c1" }));
    assert_eq!(session.snapshot().status, Status::Idle);
    // A form the bridge offers becomes an ask dialog the relays may post (check 4).
    let input = json!({ "questions": [{ "id": "q", "question": "Color?",
        "options": [{ "label": "Red" }, { "label": "Blue" }] }] });
    let offer = session.port.form(&json!({ "call": "f1", "input": input }));
    assert_eq!(offer, json!({ "mirrored": true }));
    let snap = session.snapshot();
    assert_eq!(snap.dialogs[0].kind, DialogKind::Ask);
    assert_eq!(
        session
            .port
            .form(&json!({ "call": "f2", "input": { "questions": [] } })),
        json!({ "mirrored": false })
    );
    let answer = json!({ "answers": [{ "id": "q", "selectedOptions": ["Red"] }] });
    session.answer("s1", "f1", &answer).await.unwrap();
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (last["op"].as_str(), last["call"].as_str()),
        (Some("form"), Some("f1"))
    );
    assert_eq!(session.snapshot().dialogs, Vec::<Dialog>::new());
    // The local answer won another form: the bridge reports it closed.
    session.port.form(&json!({ "call": "f3", "input": input }));
    session
        .port
        .event(&json!({ "kind": "form_closed", "call": "f3", "by": "the terminal" }));
    assert_eq!(session.snapshot().dialogs, Vec::<Dialog>::new());
}

/// A terminal session's words are masked whole before they are clipped: a private key whose header
/// lies before the clip never reaches the kept words.
#[tokio::test]
async fn a_clipped_terminal_message_never_keeps_a_key_body() {
    let (session, _) = bound(|_| json!({})).await;
    let mut events = session.subscribe();
    let (begin, end, kind) = ("-----BEGIN ", "-----END ", "PRIVATE KEY-----");
    let text = format!(
        "here:\n{begin}{kind}\n{}\n{end}{kind}\ndone",
        "QUJD".repeat(MESSAGE_CUT)
    );
    session
        .port
        .event(&json!({ "kind": "message_end", "role": "assistant", "text": text }));
    let (_, said) = events.recv().await.unwrap();
    let SessionEvent::Message { text, .. } = said else {
        panic!("{said:?}");
    };
    assert_eq!(text, "here:\n[masked]\ndone");
}

#[tokio::test]
async fn a_silent_link_is_lost_after_45_s_and_the_same_process_restores_it() {
    let (session, _) = bound(|_| json!({})).await;
    let mut events = session.subscribe();
    session.port.detach("k1");
    assert_eq!(session.snapshot().status, Status::Unknown);
    assert!(matches!(
        session.deliver(delivery("x", false)).await,
        DeliverOutcome::NotReady(Status::Unknown, _)
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (_, lost) = events.recv().await.unwrap();
    assert_eq!(lost, SessionEvent::LinkLost);
    assert!(session.snapshot().reason.clone().unwrap().contains("lost"));
    // Another process with the same token's session is refused.
    let (tx, _rx) = mpsc::channel(4);
    assert!(
        session
            .port
            .attach(&hello("s1", 99), "k2", tx, false)
            .is_err()
    );
    // The same process with the same session restores it (check 5).
    let (_, tx) = fake_bridge(&session.port, |_| json!({}));
    session
        .port
        .attach(&hello("s1", 42), "k3", tx, false)
        .unwrap();
    let (_, restored) = events.recv().await.unwrap();
    assert_eq!(restored, SessionEvent::LinkRestored);
    assert_eq!(session.snapshot().status, Status::Idle);
    assert!(session.snapshot().reason.is_none());
    // The same process back with another session: a new identity, the old one is ended.
    session.port.detach("k3");
    let (tx, _rx) = mpsc::channel(4);
    assert!(
        session
            .port
            .attach(&hello("s2", 42), "k4", tx, false)
            .is_err()
    );
    assert!(!session.alive());
}

#[tokio::test]
async fn a_reconnect_without_idle_waits_for_fresh_state() {
    let (session, _) = bound(|_| json!({})).await;
    let before = session.snapshot();
    assert_eq!(before.status, Status::Idle);
    assert!(before.fresh);
    session.port.detach("k1");
    assert!(!session.snapshot().fresh);

    let (tx, _rx) = mpsc::channel(4);
    let mut reconnect = hello("s1", 42);
    reconnect.as_object_mut().unwrap().remove("idle");
    session.port.attach(&reconnect, "k2", tx, false).unwrap();
    let unknown = session.snapshot();
    assert_eq!(unknown.status, Status::Unknown);
    assert_eq!(unknown.role, before.role);
    assert_eq!(unknown.session_id, before.session_id);
    assert!(!unknown.fresh);
    assert!(!unknown.takes_input());
    assert!(matches!(
        session.deliver(delivery("x", false)).await,
        DeliverOutcome::NotReady(Status::Unknown, _)
    ));

    session
        .port
        .event(&json!({ "kind": "snapshot", "session": "s1", "idle": false }));
    let working = session.snapshot();
    assert_eq!(working.status, Status::Working);
    assert!(working.fresh);
    assert!(working.takes_input());

    // Losing the link again also invalidates a working state; a state reply can restore it.
    session.port.detach("k2");
    let (_, tx) = fake_bridge(
        &session.port,
        |_| json!({ "session": "s1", "file": transcript("s1"), "idle": true }),
    );
    session.port.attach(&reconnect, "k3", tx, false).unwrap();
    assert_eq!(session.snapshot().status, Status::Unknown);
    assert!(!session.snapshot().fresh);
    session.refresh().await.unwrap();
    let idle = session.snapshot();
    assert_eq!(idle.status, Status::Idle);
    assert!(idle.fresh);
    assert!(idle.takes_input());
}

#[tokio::test]
async fn a_current_state_without_a_model_clears_the_previous_model() {
    let (session, _) =
        bound(|_| json!({ "session": "s1", "file": transcript("s1"), "idle": true })).await;
    assert_eq!(session.snapshot().model.as_deref(), Some("fake/primary"));
    session.port.event(&json!({
        "kind": "snapshot", "session": "s1", "model": "openrouter/base", "upstream": "vendor"
    }));
    assert_eq!(
        session.snapshot().routed_model().as_deref(),
        Some("openrouter/base@vendor")
    );
    session.refresh().await.unwrap();
    assert_eq!(session.snapshot().model, None);
    assert_eq!(session.snapshot().upstream, None);
}

#[tokio::test]
async fn a_user_switch_moves_the_current_session_and_deliveries_follow_it() {
    let (session, _) = bound(|_| json!({ "sent": true })).await;
    session
        .port
        .event(&json!({ "kind": "session_switch", "session": "s2", "file": transcript("s2") }));
    let snap = session.snapshot();
    assert_eq!(snap.session_id.as_deref(), Some("s2"));
    assert_eq!(snap.model, None);
    // A delivery recorded for s1 is not written into s2 (PATCH-01 rule 2).
    assert!(matches!(
        session.deliver(delivery("[cataly:aa] x", false)).await,
        DeliverOutcome::NotReady(..)
    ));
}

#[tokio::test]
async fn a_panel_model_change_refuses_the_old_conversation_in_the_same_process() {
    let (session, seen) = bound(|cmd| {
        let mut reply = resolution(cmd["model"].as_str().unwrap(), None);
        reply["model"] = json!("fake/second");
        reply
    })
    .await;
    let selected = session.snapshot();
    session
        .port
        .event(&json!({ "kind": "session_branch", "session": "s2", "file": transcript("s2") }));
    let current = session.snapshot();
    assert_eq!(current.handle, selected.handle);
    assert_eq!(current.session_id.as_deref(), Some("s2"));

    let target = ChangeTarget {
        session_id: selected.session_id.as_deref().unwrap(),
        authorized: &|| true,
    };
    let result = session.set_model_for("fake/second", Some(target)).await;

    assert_eq!(result.unwrap_err(), "the session changed");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_late_panel_model_reply_cannot_update_a_new_conversations_facts_or_pin() {
    let (port, attached) = port();
    let bridge = Arc::clone(&port);
    let (_, tx) = fake_bridge(&port, move |cmd| {
        bridge
            .event(&json!({ "kind": "session_branch", "session": "s2", "file": transcript("s2") }));
        bridge.event(&json!({ "kind": "snapshot", "session": "s2", "idle": true,
            "model": "fake/other", "thinking": "medium" }));
        let mut reply = resolution(cmd["model"].as_str().unwrap(), None);
        reply["model"] = json!("fake/second");
        reply
    });
    port.attach(&hello("s1", 42), "k1", tx, false).unwrap();
    attached.await.unwrap();
    port.bind(&spec("t1", None)).await.unwrap();
    let links = Arc::new(super::super::bridge::Links::default());
    links.connect("t1", Role::Lane, "k1", "s1");
    port.share_resolution(&links);
    let session = Session { port, links };
    let target = ChangeTarget {
        session_id: "s1",
        authorized: &|| true,
    };

    let result = session
        .set_model_for("fake/second:high", Some(target))
        .await;

    assert_eq!(result.unwrap_err(), "the session changed");
    let current = session.snapshot();
    assert_eq!(current.session_id.as_deref(), Some("s2"));
    assert_eq!(current.model.as_deref(), Some("fake/other"));
    assert_eq!(current.thinking.as_deref(), Some("medium"));
    assert_eq!(
        session.links.resolution("t1").unwrap().model(),
        "fake/primary"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_detached_terminal_process_exit_emits_a_confirmed_stop() {
    use crate::host::lead::ownership::Ownership;
    use crate::host::startup::Cleanup;
    let dir = crate::sys::fs::tests::scratch("tern-exited");
    let argv = ["sh".into(), "-c".into(), "read line".into()];
    let child = command::attach(&argv, Some(&dir), &[], None, 4096).unwrap();
    let owner = Arc::new(Ownership::prepare(&dir, "t1").unwrap());
    owner.spawned(child.pid()).await.unwrap();
    let (port, attached) = port();
    *port.ownership.lock().unwrap() = Some(owner);
    let (_seen, tx) = fake_bridge(&port, |_| json!({}));
    port.attach(
        &hello("s1", u64::from(child.pid().unwrap())),
        "owned",
        tx,
        false,
    )
    .unwrap();
    attached.await.unwrap();
    port.bind(&spec("t1", None)).await.unwrap();
    let mut states = port.snapshot.subscribe();
    let (exit, _) = child
        .close(Duration::from_secs(1), Duration::from_secs(1))
        .await;
    assert_ne!(exit, command::Exit::Unknown);
    port.detach("owned");
    let stopped = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(stop) = states.borrow_and_update().stop.clone() {
                break stop;
            }
            states.changed().await.unwrap();
        }
    })
    .await
    .expect("a proven process exit must end the session, not leave it lost");
    assert_eq!(stopped.cleanup, Cleanup::LocalReaped);
    assert_eq!(stopped.how, "exited");
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_terminal_open_does_not_claim_no_writer_was_spawned() {
    use std::os::unix::fs::PermissionsExt as _;
    let (store, writer, dir) = crate::store::tests::open_temp("tern-open-failed");
    lead_overlay(&dir);
    let program = dir.join("tern");
    std::fs::write(&program, "#!/bin/sh\nexit 7\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let tern = Tern {
        program: Some(program),
        block_session: None,
        omp: "omp".into(),
        state: dir.to_path_buf(),
        store,
        socket: dir.join("hub.sock"),
        spill: dir.join("spill"),
        extra_flags: Vec::new(),
        agent_start: Latency::default(),
        links: Arc::default(),
    };
    let (_keep, cancel) = watch::channel(false);
    let Err(error) = tern
        .start_supervised(spec("failed-open", None), cancel)
        .await
    else {
        panic!("the terminal open failed");
    };
    assert!(
        matches!(
            error,
            StartError::Startup {
                cleanup: super::super::startup::Cleanup::Unknown,
                ..
            }
        ),
        "{error:?}"
    );
    drop(tern);
    writer.join().unwrap().unwrap();
}

/// A start with a thinking suffix binds the base model at that level (HOST req. 27); a bridge
/// older than the hub leaves the model unverified at once, without a query, and the owner may
/// accept it; no model change is asked of such a bridge.
#[tokio::test]
async fn a_suffixed_selector_verifies_and_an_old_bridge_is_unverified_at_once() {
    let (current, attached) = port();
    let (_seen, tx) = fake_bridge(&current, |_| json!({}));
    current.attach(&hello("s1", 42), "k1", tx, false).unwrap();
    attached.await.unwrap();
    let mut high = spec("t1", None);
    high.model = "fake/primary:high".into();
    let started = current.bind(&high).await.unwrap();
    assert_eq!(started.held, None);

    let (old, attached) = port();
    let (seen, tx) = fake_bridge(&old, |_| json!({}));
    old.attach(&old_hello("s1", 42), "k1", tx, false).unwrap();
    attached.await.unwrap();
    let held = old.bind(&high).await.unwrap().held.unwrap();
    assert!(
        held.starts_with("model unverified") && held.contains("older than the hub"),
        "{held}"
    );
    let session = Session {
        port: old,
        links: Arc::default(),
    };
    assert!(session.snapshot().input_blocked);
    session.accept_model().unwrap();
    assert!(!session.snapshot().input_blocked);
    let refused = session.set_model("fake/second").await.unwrap_err();
    assert!(refused.contains("model unverified"), "{refused}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
}

/// `set_model` judges OMP's resolution, not the selector's text: a literal colon ID matches
/// whole, and a level OMP clamped is a mismatch.
#[tokio::test]
async fn a_model_change_keeps_literal_ids_and_reports_a_clamped_level() {
    let (session, _) = bound(|cmd| match cmd["model"].as_str() {
        Some("ollama/qwen:14b") => json!({ "model": "ollama/qwen:14b", "model_resolution": {
            "version": 1, "selector": "ollama/qwen:14b", "provider": "ollama", "id": "qwen:14b",
            "thinking": { "requested": null, "observed": "high" } } }),
        Some(selector) => {
            let mut reply = resolution(selector, Some("medium"));
            reply["model"] = json!("fake/plain");
            reply
        }
        None => json!({}),
    })
    .await;
    assert_eq!(
        session.set_model("ollama/qwen:14b").await.unwrap().model(),
        "ollama/qwen:14b"
    );
    let clamped = session.set_model("fake/plain:high").await.unwrap_err();
    assert!(
        clamped.contains("thinking high requested, OMP reports medium"),
        "{clamped}"
    );
}

#[tokio::test]
async fn a_model_change_uses_the_observed_upstream_and_configured_auto() {
    let (session, _) = bound(|cmd| {
        let selector = cmd["model"].as_str().unwrap();
        let reached = if selector.contains("@other") {
            "other"
        } else {
            "first"
        };
        let requested = if selector.contains("@wrong") {
            "wrong"
        } else {
            reached
        };
        json!({ "model": "openrouter/base", "model_resolution": {
            "version": 1, "selector": selector, "provider": "openrouter", "id": "base",
            "upstream": requested, "observed_upstream": reached,
            "thinking": { "requested": "auto", "observed": "medium", "configured": "auto" } } })
    })
    .await;
    let target = ChangeTarget {
        session_id: "s1",
        authorized: &|| true,
    };
    let confirmed = session
        .set_model_for("openrouter/base@other:auto", Some(target))
        .await
        .unwrap();
    assert_eq!(confirmed.model(), "openrouter/base@other");
    assert_eq!(confirmed.configured.as_deref(), Some("auto"));
    assert_eq!(session.snapshot().upstream.as_deref(), Some("other"));
    assert_eq!(session.snapshot().thinking.as_deref(), Some("medium"));
    let refused = session
        .set_model_for("openrouter/base@wrong:auto", Some(target))
        .await
        .unwrap_err();
    assert!(refused.contains("openrouter/base@first"), "{refused}");
    assert_eq!(session.snapshot().upstream.as_deref(), Some("first"));
    assert_eq!(
        session.links.resolution("t1").unwrap().model(),
        "openrouter/base@other"
    );
}

#[tokio::test]
async fn current_terminal_preflight_refuses_lost_tags_and_unknown_auto_before_writing() {
    let (port, attached) = port();
    let (seen, tx) = fake_bridge_with_resolver(
        &port,
        |cmd| {
            let id = match cmd["selector"].as_str().unwrap() {
                "fake/primary" => "primary",
                "fake/second:missing:high" | "fake/second:auto" => "second",
                "fake/second:14b:tag:high" => "second:14b:tag",
                other => panic!("unexpected selector {other}"),
            };
            json!({ "model": "fake/primary", "thinking": "medium", "thinking_journal": { "launch": true },
            "model_resolution": { "version": 2, "provider": "fake", "id": id, "upstream": null } })
        },
        |_| json!({ "model": "fake/second:14b:tag", "thinking": "high", "thinking_journal": { "changed_auto": false } }),
    );
    let mut startup = hello("s1", 42);
    startup["model_resolution_version"] = json!(2);
    port.attach(&startup, "k1", tx, false).unwrap();
    attached.await.unwrap();
    assert!(port.bind(&spec("t1", None)).await.unwrap().held.is_none());
    let session = Session {
        port,
        links: Arc::default(),
    };

    let lost = session
        .set_model("fake/second:missing:high")
        .await
        .unwrap_err();
    assert!(lost.contains("exact model or upstream"), "{lost}");
    let auto = session.set_model("fake/second:auto").await.unwrap_err();
    assert!(auto.contains("configured thinking setting"), "{auto}");
    assert!(seen.lock().unwrap().is_empty());

    let selected = session.set_model("fake/second:14b:tag:high").await.unwrap();
    assert_eq!(selected.model(), "fake/second:14b:tag");
    assert_eq!(selected.configured.as_deref(), Some("high"));
    let writes = seen.lock().unwrap();
    let [command] = writes.as_slice() else {
        panic!("{writes:?}")
    };
    assert_eq!(command["id"], "second:14b:tag");
    assert_eq!(command["thinking"], "high");
    assert_eq!(command["file"], json!(transcript("s1")));
}

#[tokio::test]
async fn a_legacy_terminal_bridge_keeps_plain_cli_changes_and_refuses_unprovable_ones() {
    let (port, attached) = port();
    let (seen, tx) = fake_bridge(&port, |cmd| {
        let mut reply = resolution(cmd["model"].as_str().unwrap(), Some("high"));
        reply["model"] = json!("fake/second");
        reply
    });
    let mut legacy = hello("s1", 42);
    legacy.as_object_mut().unwrap().remove("model_change_proof");
    port.attach(&legacy, "k1", tx, false).unwrap();
    attached.await.unwrap();
    assert_eq!(port.bind(&spec("t1", None)).await.unwrap().held, None);
    let session = Session {
        port,
        links: Arc::default(),
    };
    let target = ChangeTarget {
        session_id: "s1",
        authorized: &|| true,
    };
    assert!(
        session
            .set_model_for("fake/second:high", Some(target))
            .await
            .is_err()
    );
    assert!(session.set_model("openrouter/base@other").await.is_err());
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(
        session.set_model("fake/second:high").await.unwrap().model(),
        "fake/second"
    );
}

/// The lane model barrier pins what the registry holds: a confirmed change moves it there, so
/// turns on the new model flow; a refused or mismatched change leaves the old model the pin.
#[tokio::test]
async fn only_a_confirmed_model_change_moves_the_barrier_pin() {
    let (session, _) = bound(|cmd| match cmd["model"].as_str() {
        Some("fake/busy") => json!({ "refused": "busy" }),
        Some(selector) if selector.starts_with("fake/plain") => {
            let mut reply = resolution(selector, Some("medium"));
            reply["model"] = json!("fake/plain");
            reply
        }
        Some(selector) => {
            let mut reply = resolution(selector, None);
            reply["model"] = json!(selector.split(':').next().unwrap());
            reply
        }
        None => json!({}),
    })
    .await;
    let pin = |session: &Session| {
        let r = session.links.resolution("t1").unwrap();
        (r.model(), r.requested)
    };
    assert_eq!(pin(&session), ("fake/primary".into(), None));
    session.set_model("fake/second:high").await.unwrap();
    assert_eq!(
        pin(&session),
        ("fake/second".into(), Some("high".into())),
        "turns on the confirmed model flow"
    );
    session.set_model("fake/busy").await.unwrap_err();
    session.set_model("fake/plain:high").await.unwrap_err();
    assert_eq!(
        pin(&session),
        ("fake/second".into(), Some("high".into())),
        "a refused or mismatched change keeps the old model flowing"
    );
}

/// The lead's overlay in `state`, as the hub writes it before any start.
#[cfg(unix)]
fn lead_overlay(state: &Path) {
    crate::omp::launch::write_overlay(
        state,
        None,
        crate::omp::tools::Role::Lead,
        crate::omp::tools::Eval::default(),
        MemoryBackend::default(),
        None,
    )
    .unwrap();
}
