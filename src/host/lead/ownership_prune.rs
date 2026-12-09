//! Prune settled attempt receipts only after all durable consumers have released their handles. An
//! attempt this hub process still owns is never settled.

use std::io;
use std::path::{Path, PathBuf};

use super::{Evidence, owned_here, reconcile_attempt};
use crate::store::Store;

fn retry_interrupted<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..2 {
        match run() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    run()
}

async fn referenced(store: &Store, handle: &str, evidence: &Evidence) -> Result<bool, String> {
    let handle = handle.to_string();
    let session = evidence.session.clone();
    let created = evidence.created_ms;
    store
        .read(move |reads| reads.startup_referenced(&handle, session.as_deref(), created))
        .await
        .map_err(|e| e.to_string())
}

pub(crate) async fn prune(state: &Path, store: &Store) -> Result<(), String> {
    prune_with(
        state,
        store,
        |dir| std::fs::read_dir(dir).map(|entries| entries.map(|entry| entry.map(|e| e.path()))),
        |path| std::fs::remove_file(path),
    )
    .await
}

async fn prune_with<I>(
    state: &Path,
    store: &Store,
    mut entries: impl FnMut(&Path) -> io::Result<I>,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Result<(), String>
where
    I: IntoIterator<Item = io::Result<PathBuf>>,
{
    // A failed read can end a directory iterator. Restart a transiently interrupted scan before
    // acting on any of its results, rather than trusting it to resume at the interrupted entry.
    let paths = retry_interrupted(|| {
        entries(&state.join("startup"))?
            .into_iter()
            .filter_map(|entry| match entry {
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    crate::log::warn("startup directory entry unreadable", &[("error", &error)]);
                    None
                }
                entry => Some(entry),
            })
            .collect::<io::Result<Vec<_>>>()
    });
    let paths = match paths {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    for path in paths {
        let Some(handle) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
        else {
            continue;
        };
        if owned_here(&path) {
            continue;
        }
        let bytes = match crate::sys::fs::read_private(&path, 4096) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(error) => {
                crate::log::warn(
                    "startup receipt unreadable; retained",
                    &[("handle", &handle), ("error", &error)],
                );
                continue;
            }
        };
        let evidence: Evidence = match serde_json::from_slice(&bytes) {
            Ok(evidence) => evidence,
            Err(error) => {
                crate::log::warn(
                    "startup receipt invalid; retained",
                    &[("handle", &handle), ("error", &error)],
                );
                continue;
            }
        };
        // Legacy records lack the episode coordinate; an absent coordinate is not proof.
        if evidence.created_ms == 0 || referenced(store, handle, &evidence).await? {
            continue;
        }
        let cleanup = match reconcile_attempt(state, handle, evidence.worker.as_deref()).await {
            Ok(cleanup) => cleanup,
            Err(error) => {
                crate::log::warn(
                    "startup receipt retained",
                    &[("handle", &handle), ("error", &error)],
                );
                continue;
            }
        };
        if !cleanup.confirmed() || referenced(store, handle, &evidence).await? {
            continue;
        }
        if let Some(worker) = &evidence.worker {
            let forgotten = match crate::worker::link::connect(worker).await {
                Ok(link) => link.forget_attempts(&[handle]).await,
                Err(error) => Err(error),
            };
            if let Err(error) = forgotten {
                crate::log::warn(
                    "worker receipt retained",
                    &[("handle", &handle), ("error", &error)],
                );
                continue;
            }
        }
        // Handles are one-use; a superseded handle is never installed back into a lane record.
        match retry_interrupted(|| remove(&path)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => crate::log::warn(
                "startup receipt removal failed; retained",
                &[("handle", &handle), ("error", &error)],
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::lead::ownership::{Ownership, recorded};
    use crate::host::startup::Cleanup;

    #[test]
    fn persistent_interruptions_stop_after_three_attempts() {
        let mut attempts = 0;
        let result: io::Result<()> = retry_interrupted(|| {
            attempts += 1;
            Err(io::ErrorKind::Interrupted.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn interrupted_scan_retries_and_retains_only_the_unreadable_entry() {
        let state = crate::sys::fs::tests::scratch("attempt-scan-retry");
        let (store, writer) = Store::open(&state.join("store.db"), &state.join("backup")).unwrap();
        let owner = Ownership::prepare(&state, "settled").unwrap();
        owner.finished(Cleanup::LocalReaped).unwrap();
        drop(owner);
        let mut scans = 0;
        let outcome = prune_with(
            &state,
            &store,
            |dir| {
                scans += 1;
                match scans {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => Ok(vec![Err(io::ErrorKind::Interrupted.into())]),
                    _ => Ok(vec![
                        Err(io::ErrorKind::PermissionDenied.into()),
                        Ok(dir.join("settled.json")),
                    ]),
                }
            },
            |path| std::fs::remove_file(path),
        )
        .await;
        let still_recorded = recorded(&state, "settled").unwrap();
        drop(store);
        writer.join().unwrap().unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(scans, 3);
        assert!(!still_recorded);
    }

    #[tokio::test]
    async fn interrupted_removal_retries_without_stalling_other_receipts() {
        let state = crate::sys::fs::tests::scratch("attempt-remove-retry");
        let (store, writer) = Store::open(&state.join("store.db"), &state.join("backup")).unwrap();
        for name in ["retry", "retained", "later"] {
            let owner = Ownership::prepare(&state, name).unwrap();
            owner.finished(Cleanup::LocalReaped).unwrap();
        }
        let mut retries = 0;
        let outcome = prune_with(
            &state,
            &store,
            |dir| {
                Ok(["retry", "retained", "later"].map(|name| Ok(dir.join(format!("{name}.json")))))
            },
            |path| match path.file_stem().and_then(|s| s.to_str()) {
                Some("retry") if retries == 0 => {
                    retries += 1;
                    Err(io::ErrorKind::Interrupted.into())
                }
                Some("retained") => Err(io::ErrorKind::PermissionDenied.into()),
                _ => std::fs::remove_file(path),
            },
        )
        .await;
        let present = ["retry", "retained", "later"].map(|h| recorded(&state, h).unwrap());
        drop(store);
        writer.join().unwrap().unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(present, [false, true, false]);
    }

    #[tokio::test]
    async fn pruning_keeps_referenced_and_unknown_attempts_without_an_age_cutoff() {
        let state = crate::sys::fs::tests::scratch("attempt-retention");
        let db = state.join("store.db");
        let (store, writer) = Store::open(&db, &state.join("backup")).unwrap();
        for handle in [
            "unused", "lane", "episode", "anchor", "pinned", "unknown", "offline",
        ] {
            let owner = Ownership::prepare(&state, handle).unwrap();
            owner
                .identify(Some(handle), (handle == "offline").then_some("offline"))
                .unwrap();
            if handle != "unknown" && handle != "offline" {
                owner.finished(Cleanup::LocalReaped).unwrap();
            }
            let mut evidence = owner.evidence.lock().unwrap();
            evidence.created_ms = 1;
            owner.save(&evidence).unwrap();
        }
        crate::sys::fs::write_atomic(&state.join("startup/corrupt.json"), b"{").unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        for handle in ["anchor", "pinned"] {
            conn.execute("INSERT INTO sessions(handle,role,runtime,cwd,name,model,mode,state,started_ms,updated_ms) VALUES(?1,'lead','headless','/work','lead','fake/primary','fresh','stopped',0,0)", [handle]).unwrap();
            conn.execute("INSERT INTO lead_bindings(handle,session_id,session_file,cwd,runtime,provenance,bound_ms) VALUES(?1,?1,'/file','/work','headless','test binding',0)", [handle]).unwrap();
        }
        conn.execute(
            "INSERT INTO lanes(key,state,opened_ms,revision,record) VALUES('lane','closed',0,1,?1)",
            [r#"{"handle":"lane"}"#],
        )
        .unwrap();
        conn.execute("INSERT INTO startup_episodes(target,session_id,started_ms,deadline_ms,state) VALUES('lane:episode','episode',0,300000,'held')", []).unwrap();
        prune(&state, &store).await.unwrap();
        assert!(!recorded(&state, "unused").unwrap());
        for handle in ["lane", "episode", "anchor", "pinned", "unknown", "offline"] {
            assert!(recorded(&state, handle).unwrap(), "lost {handle}");
        }
        conn.execute("DELETE FROM lanes", []).unwrap();
        conn.execute("DELETE FROM startup_episodes", []).unwrap();
        conn.execute("DELETE FROM lead_bindings", []).unwrap();
        prune(&state, &store).await.unwrap();
        assert!(!recorded(&state, "lane").unwrap());
        assert!(!recorded(&state, "episode").unwrap());
        assert!(!recorded(&state, "anchor").unwrap());
        assert!(!recorded(&state, "pinned").unwrap());
        assert!(recorded(&state, "unknown").unwrap());
        assert!(recorded(&state, "corrupt").unwrap());
        assert!(recorded(&state, "offline").unwrap());
        drop(conn);
        drop(store);
        writer.join().unwrap().unwrap();
    }

    /// A Tern start between opening its block and the bridge hello is referenced nowhere yet. While
    /// this hub still owns it, retention neither closes its block nor drops its journal; once its
    /// owner is gone, the close settles it as before.
    #[tokio::test]
    async fn pruning_leaves_an_attempt_this_hub_still_owns() {
        let state = crate::sys::fs::tests::scratch("attempt-in-flight");
        let (store, writer) = Store::open(&state.join("store.db"), &state.join("backup")).unwrap();
        let owner = Ownership::prepare(&state, "starting").unwrap();
        // `true close 7` answers as Tern does for a block it closed.
        owner.terminal(Path::new("true"), "7").unwrap();
        prune(&state, &store).await.unwrap();
        assert!(recorded(&state, "starting").unwrap());
        drop(owner);
        prune(&state, &store).await.unwrap();
        assert!(!recorded(&state, "starting").unwrap());
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn duplicate_binding_maintenance_and_restart_keep_current_and_pinned_journals() {
        let state = crate::sys::fs::tests::scratch("binding-receipt-retention");
        let db = state.join("store.db");
        let (store, writer) = Store::open(&db, &state.join("backup")).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        for (handle, id, time) in [
            ("a1", "A", 1),
            ("a2", "A", 2),
            ("a3", "A", 3),
            ("b", "B", 4),
        ] {
            let file = format!("/{id}");
            conn.execute(
                "INSERT INTO sessions(handle,role,runtime,cwd,name,model,mode,state,session_id,session_file,started_ms,updated_ms) \
                 VALUES(?1,'lead','headless','/work','lead','fake/primary','fresh','stopped',?2,?3,?4,?4)",
                rusqlite::params![handle, id, file, time],
            ).unwrap();
            conn.execute(
                "INSERT INTO lead_bindings(handle,session_id,session_file,cwd,runtime,provenance,bound_ms) \
                 VALUES(?1,?2,?3,'/work','headless','test binding',?4)",
                rusqlite::params![handle, id, file, time],
            ).unwrap();
            let owner = Ownership::prepare(&state, handle).unwrap();
            owner.identify(Some(id), None).unwrap();
            owner.finished(Cleanup::LocalReaped).unwrap();
        }
        conn.execute("UPDATE lead_anchor SET handle='b',ever_started=1", [])
            .unwrap();
        store.maintain(10).await.unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM lead_bindings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
        // Simulate a hub exit after the pure binding transaction, before file pruning.
        assert!(recorded(&state, "a1").unwrap());
        drop(conn);
        drop(store);
        writer.join().unwrap().unwrap();
        let (store, writer) = Store::open(&db, &state.join("backup")).unwrap();
        let (anchor, pinned) = store
            .read(|reads| {
                Ok((
                    reads.lead_target(None)?.row.map(|row| row.handle),
                    reads.lead_target(Some("A"))?.row.map(|row| row.handle),
                ))
            })
            .await
            .unwrap();
        assert_eq!(anchor.as_deref(), Some("b"));
        assert_eq!(pinned.as_deref(), Some("a3"));
        prune(&state, &store).await.unwrap();
        for handle in ["a1", "a2"] {
            assert!(!recorded(&state, handle).unwrap());
        }
        for handle in ["a3", "b"] {
            assert!(recorded(&state, handle).unwrap());
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }
}
