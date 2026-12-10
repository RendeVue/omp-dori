//! Real rpc-ui handshake and binding under a paused monotonic clock.

use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Delays {
    factory: u64,
    hook: u64,
    binding: u64,
    change_identity: bool,
}

async fn setup(
    deadline: tokio::time::Instant,
    required_setup: Duration,
    optional_preparation: Duration,
) -> tokio::time::Instant {
    if !required_setup.is_zero() {
        tokio::time::sleep(required_setup).await;
    }
    let (_, deadline) =
        crate::host::startup::outside_stock_budget(deadline, None, optional_preparation, async {
            if !optional_preparation.is_zero() {
                tokio::time::sleep(optional_preparation).await;
            }
            Ok(None::<()>)
        })
        .await
        .unwrap();
    deadline
}

async fn start(
    delays: Delays,
    required_setup: Duration,
    optional_preparation: Duration,
) -> (Result<Started, StartError>, Duration) {
    let (client, server) = tokio::io::duplex(4096);
    let began = tokio::time::Instant::now();
    let deadline = setup(began + STARTUP_BUDGET, required_setup, optional_preparation).await;
    let peer = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server);
        tokio::time::sleep(Duration::from_secs(delays.factory)).await;
        if write
            .write_all(
                b"{\"type\":\"ready\",\"protocolVersion\":1,\"supportedProtocolVersions\":[1,2]}\n",
            )
            .await
            .is_err()
        {
            return;
        }
        let mut lines = BufReader::new(read).lines();
        let mut identities = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            let command: Value = serde_json::from_str(&line).unwrap();
            let kind = command["type"].as_str().unwrap();
            let data = match kind {
                "negotiate_protocol" => {
                    tokio::time::sleep(Duration::from_secs(delays.hook)).await;
                    json!({"protocolVersion":2})
                }
                "get_state" => {
                    if identities == 0 {
                        tokio::time::sleep(Duration::from_secs(delays.binding)).await;
                    }
                    identities += 1;
                    json!({"sessionId": if delays.change_identity && identities == 2 { "B" } else { "A" },
                        "sessionFile":"/tmp/owned-A.jsonl", "isStreaming":false,"isCompacting":false,
                        "queuedMessageCount":0,"isSettled":true,"goal":null,
                        "model":{"provider":"fake","id":"primary"}})
                }
                _ => Value::Null,
            };
            let response = json!({"type":"response","id":command["id"],"command":kind,"success":true,"data":data});
            if write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let (read, write) = tokio::io::split(client);
    let (tx, rx) = mpsc::channel(EVENT_QUEUE);
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    let result = match Rpc::connect(read, write, left, Some(tx)).await {
        Ok(rpc) => {
            let settings = Settings {
                deadline: Some(deadline),
                links: crate::host::testing::bridged("deadline"),
                ..Settings::default()
            };
            match Session::bind(
                rpc,
                rx,
                Proc::Fake,
                crate::host::testing::spec("deadline", None),
                settings,
            )
            .await
            {
                Ok((session, started)) => {
                    session.close(true).await.unwrap();
                    Ok(started)
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => {
            // The in-process peer stands in for the child, as `Proc::Fake` does after binding.
            let failure = local_cleanup::Failure::rpc(&error, false);
            Err(StartError::Startup {
                stage: failure.stage,
                outcome: failure.outcome,
                cleanup: Cleanup::LocalReaped,
                detail: failure.detail,
            })
        }
    };
    let elapsed = began.elapsed();
    peer.abort();
    if let Err(error) = peer.await {
        assert!(error.is_cancelled());
    }
    (result, elapsed)
}

#[tokio::test(start_paused = true)]
async fn factory_hook_and_binding_share_the_same_sixty_second_deadline() {
    for (factory, hook, binding, accepted, seconds) in [
        (59, 0, 0, true, 59),
        (61, 0, 0, false, 60),
        (0, 59, 0, true, 59),
        (0, 60, 0, false, 60),
        (0, 0, 60, false, 60),
        (0, 61, 0, false, 60),
        (30, 29, 0, true, 59),
        (40, 21, 0, false, 60),
        (30, 0, 29, true, 59),
        (30, 0, 31, false, 60),
    ] {
        let (result, elapsed) = start(
            Delays {
                factory,
                hook,
                binding,
                change_identity: false,
            },
            Duration::ZERO,
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            result.is_ok(),
            accepted,
            "factory={factory} hook={hook} binding={binding}: {result:?}"
        );
        assert_eq!(elapsed, Duration::from_secs(seconds));
    }
}

#[tokio::test(start_paused = true)]
async fn slow_optional_preparation_does_not_take_time_from_stock_binding() {
    // Local verification has a short deadline plus cleanup. A worker can need a longer
    // download, after required worker setup has already spent part of its stock deadline.
    for (required, optional) in [(0, 7), (25, 20)] {
        for (stock, accepted) in [(59, true), (61, false)] {
            let (result, elapsed) = start(
                Delays {
                    factory: 15,
                    hook: 5,
                    binding: stock - required - 20,
                    change_identity: false,
                },
                Duration::from_secs(required),
                Duration::from_secs(optional),
            )
            .await;
            assert_eq!(result.is_ok(), accepted, "{result:?}");
            assert_eq!(elapsed, Duration::from_secs(optional + stock.min(60)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn recovery_keeps_stock_time_and_cleanup_before_its_persisted_end() {
    use crate::host::startup::{STARTUP_CLEANUP_BUDGET, outside_stock_budget, stock_deadline};

    for limit in [
        superkit::LOCAL_PREPARE_LIMIT,
        superkit::WORKER_PREPARE_LIMIT,
    ] {
        let began = tokio::time::Instant::now();
        let stock = STARTUP_BUDGET + STARTUP_CLEANUP_BUDGET;
        let insufficient = began + stock - Duration::from_millis(1);
        assert!(matches!(
            stock_deadline(Some(insufficient)),
            Err(StartError::Startup {
                cleanup: Cleanup::NotSpawned,
                ..
            })
        ));
        let near_end = began + stock + limit - Duration::from_millis(1);
        let deadline = stock_deadline(Some(near_end)).unwrap();
        let (package, unchanged) = outside_stock_budget(deadline, Some(near_end), limit, async {
            unreachable!("optional work does not fit beside stock and cleanup")
        })
        .await
        .unwrap();
        assert_eq!(package, None::<()>);
        assert_eq!(unchanged - began, STARTUP_BUDGET);
        assert_eq!(began.elapsed(), Duration::ZERO);

        let end = began + stock + limit;
        let (package, extended) = outside_stock_budget(deadline, Some(end), limit, async {
            tokio::time::sleep(limit).await;
            Ok(Some(()))
        })
        .await
        .unwrap();
        assert_eq!(package, Some(()));
        assert_eq!(extended + STARTUP_CLEANUP_BUDGET, end);
        assert_eq!(
            extended.saturating_duration_since(tokio::time::Instant::now()),
            STARTUP_BUDGET
        );
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_identity_mismatch_holds_without_retry_permission() {
    let (result, _) = start(
        Delays {
            factory: 0,
            hook: 0,
            binding: 0,
            change_identity: true,
        },
        Duration::ZERO,
        Duration::ZERO,
    )
    .await;
    let error = result.unwrap_err();
    assert!(matches!(
        error,
        StartError::Startup {
            stage: StartupStage::Binding,
            outcome: StartupOutcome::Rejected,
            cleanup: Cleanup::LocalReaped,
            ..
        }
    ));
    assert!(!error.retryable());
}

#[tokio::test]
async fn hosted_forwards_cancellation_for_lead_and_lane_before_spawn() {
    let (store, writer, dir) = crate::store::tests::open_temp("hosted-cancel");
    let runtime = crate::host::hosted::Hosted::Headless(Headless {
        exe: dir.join("missing-omp"),
        state: dir.join("state"),
        store,
        socket: dir.join("socket"),
        logs: dir.join("logs"),
        credentials: Vec::new(),
        extra_flags: Vec::new(),
        spend_phrases: Vec::new(),
        agent_start: Latency::default(),
        links: Arc::new(crate::host::bridge::Links::default()),
    });
    for role in [Role::Lead, Role::Lane] {
        let (_keep, cancel) = watch::channel(true);
        let mut spec = crate::host::testing::spec("cancelled", None);
        spec.role = role;
        let Err(error) = runtime.start_supervised(spec, cancel).await else {
            panic!("cancelled start launched a session");
        };
        assert!(
            matches!(
                error,
                StartError::Startup {
                    stage: StartupStage::Spawn,
                    outcome: StartupOutcome::Cancelled,
                    cleanup: Cleanup::NotSpawned,
                    ..
                }
            ),
            "{error:?}"
        );
    }
    assert!(!dir.join("logs").exists());
    drop(runtime);
    writer.join().unwrap().unwrap();
}
