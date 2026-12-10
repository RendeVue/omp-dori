//! Embedded, ordered migrations (DESIGN 7.2). `PRAGMA user_version` is the schema version; before
//! migrating an existing store the hub writes `VACUUM INTO <backup>/cataly-v<N>.db`. Each migration
//! says whether it is additive; a non-additive one raises the lowest schema a binary must know to open
//! the store (`meta.min_reader`). No down-migrations.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use super::StoreError;

struct Migration {
    sql: &'static str,
    additive: bool,
}

const MIGRATIONS: [Migration; 19] = [
    Migration {
        sql: include_str!("migrations/0001_init.sql"),
        additive: false,
    },
    Migration {
        sql: include_str!("migrations/0002_sessions.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0003_relay.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0004_lead.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0005_lanes.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0006_coord.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0007_relays.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0008_event_fields.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0009_receipt_sessions.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0010_outbox_destinations.sql"),
        // Old readers do not honor destination pins or in-flight uncertainty.
        additive: false,
    },
    Migration {
        sql: include_str!("migrations/0011_lead_anchor.sql"),
        additive: false,
    },
    Migration {
        sql: include_str!("migrations/0012_outbox_turns.sql"),
        // An old reader posts a later turn's parts like answer parts after the answer; the reader
        // floor stays at 11.
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0013_lead_anchor_history.sql"),
        // Clears or rewords an 0011 ambiguity hold only; old readers see a plain anchor.
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0014_outbox_files.sql"),
        // An old reader posts a files part's line without its files.
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0015_lane_run_index.sql"),
        // Indexes only; SQLite keeps them current for old writers too.
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0016_delivery_retry.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0017_restart_follow_ups.sql"),
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0018_arrival_queue_bytes.sql"),
        // Index only; SQLite keeps it current for old writers too.
        additive: true,
    },
    Migration {
        sql: include_str!("migrations/0019_superkit_owner_proof.sql"),
        // Old writers name the reply columns and leave proof NULL.
        additive: true,
    },
];

/// The newest schema this binary knows.
pub(crate) fn latest() -> i64 {
    i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX)
}

pub(crate) fn migrate(conn: &mut Connection, backup_dir: &Path) -> Result<(), StoreError> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let latest = latest();
    if current >= latest {
        return check_reader(conn, current, latest, backup_dir);
    }
    if current > 0 {
        backup(conn, current, backup_dir)?;
    }
    for (index, migration) in MIGRATIONS.iter().enumerate() {
        let version = i64::try_from(index).unwrap_or(i64::MAX) + 1;
        if version <= current {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        if !migration.additive {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('min_reader', ?1) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [version.to_string()],
            )?;
        }
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
        tx.commit()?;
    }
    Ok(())
}

fn check_reader(
    conn: &Connection,
    current: i64,
    latest: i64,
    backup_dir: &Path,
) -> Result<(), StoreError> {
    let min_reader: i64 = conn
        .query_row("SELECT value FROM meta WHERE key = 'min_reader'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(current);
    if min_reader > latest {
        return Err(StoreError::TooNew {
            found: current,
            known: latest,
            backup: backup_dir.join(format!("cataly-v{latest}.db")),
        });
    }
    Ok(())
}

fn backup(conn: &Connection, version: i64, backup_dir: &Path) -> Result<(), StoreError> {
    crate::sys::fs::ensure_private_dir(backup_dir).map_err(|e| StoreError::Io(e.to_string()))?;
    let target = backup_dir.join(format!("cataly-v{version}.db"));
    if target.exists() {
        return Ok(());
    }
    let text = target
        .to_str()
        .ok_or_else(|| StoreError::Io("backup path is not UTF-8".into()))?;
    conn.execute("VACUUM INTO ?1", [text])?;
    crate::sys::fs::set_owner_only(&target).map_err(|e| StoreError::Io(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;

    #[test]
    fn fresh_store_reaches_latest_and_reopens() {
        let dir = scratch("schema");
        let path = dir.join("s.db");
        let mut conn = Connection::open(&path).unwrap();
        migrate(&mut conn, &dir.join("backup")).unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, latest());
        migrate(&mut conn, &dir.join("backup")).unwrap();
        assert!(!dir.join("backup").exists(), "no backup for a fresh store");
    }

    #[test]
    fn the_additive_later_migrations_keep_the_reader_floor_at_the_lead_anchor() {
        let dir = scratch("schema-floor");
        let mut conn = Connection::open(dir.join("s.db")).unwrap();
        migrate(&mut conn, &dir.join("backup")).unwrap();
        let floor: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'min_reader'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!((latest(), floor.as_str()), (19, "11"));
    }

    #[test]
    fn superkit_upgrade_does_not_turn_legacy_owed_words_into_proof() {
        use crate::host::inbox::LEAD;
        use crate::store::{Reads, lead::SuperkitSource};

        let dir = scratch("schema-superkit-owner");
        let mut conn = Connection::open(dir.join("s.db")).unwrap();
        for migration in MIGRATIONS.iter().take(18) {
            conn.execute_batch(migration.sql).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 18;
             INSERT INTO meta (key, value) VALUES ('min_reader', '11');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO handoffs (relay, room, message, seq, target, request_id, digest, state, \
             answer, created_ms, updated_ms) VALUES ('slack', 'room', 'original', 1, ?1, 'r1', \
             'd', 'delivered', 'waiting', 123, 123), \
             ('slack', 'room', 'rollback', 2, ?1, 'r2', 'd', 'delivered', 'waiting', 124, 124)",
            [LEAD],
        )
        .unwrap();
        // Both the pre-upgrade writer and the rolled-back writer use the old named-column insert.
        let insert = "INSERT INTO owed_replies (relay, room, message, admitted_ms, text) \
                      VALUES ('slack', 'room', ?1, 123, 'Turn off Superkit for Cataly')";
        conn.execute(insert, ["original"]).unwrap();
        let backup_dir = dir.join("backup");
        migrate(&mut conn, &backup_dir).unwrap();
        check_reader(&conn, latest(), 18, &backup_dir).unwrap();
        conn.execute(insert, ["rollback"]).unwrap();
        let reads = Reads(conn);
        for message in ["original", "rollback"] {
            let source = SuperkitSource {
                relay: "slack".into(),
                room: "room".into(),
                message: message.into(),
            };
            assert_eq!(
                reads.owner_word("slack", "room", message, LEAD).unwrap(),
                Some(("Turn off Superkit for Cataly".into(), 123))
            );
            assert_eq!(reads.superkit_word(&source).unwrap(), None);
        }
    }

    #[tokio::test]
    async fn an_upgrade_does_not_opt_the_owner_into_superkit_release_checks() {
        let mut config = crate::config::Config::default();
        let exe = std::env::current_exe().unwrap();
        config.omp.path = exe.display().to_string();
        for choice in [None, Some("on"), Some("off")] {
            let dir = scratch("upgrade-superkit-choice");
            let db = dir.join("cataly.db");
            crate::sys::fs::create_private(&db).unwrap();
            let old = Connection::open(&db).unwrap();
            for migration in MIGRATIONS.iter().take(18) {
                old.execute_batch(migration.sql).unwrap();
            }
            old.execute_batch(
                "PRAGMA user_version=18; INSERT INTO meta VALUES ('min_reader','11');",
            )
            .unwrap();
            if let Some(value) = choice {
                old.execute("INSERT INTO meta VALUES ('superkit.enabled',?1)", [value])
                    .unwrap();
            }
            drop(old);
            let (store, writer) = crate::store::Store::open(&db, &dir.join("backup")).unwrap();
            assert_eq!(
                crate::omp::superkit::update_omp(&store, &config)
                    .await
                    .unwrap()
                    .as_ref(),
                (choice == Some("on")).then_some(&exe),
                "release lookup after schema-18 upgrade with saved choice {choice:?}"
            );
            drop(store);
            writer.join().unwrap().unwrap();
        }
    }

    #[test]
    fn arrival_queue_byte_sum_is_covered_after_upgrade() {
        const SUM: &str = "SELECT COALESCE(SUM(bytes), 0) FROM arrival_queue WHERE relay = ?1";
        let dir = scratch("schema-arrival-bytes");
        let mut conn = Connection::open(dir.join("s.db")).unwrap();
        for migration in MIGRATIONS.iter().take(17) {
            conn.execute_batch(migration.sql).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 17;
             INSERT INTO meta (key, value) VALUES ('min_reader', '11');
             INSERT INTO arrival_queue (relay, room, message, seq, position_at, raw, bytes, created_ms)
             VALUES ('discord', 'room', '1', 1, 0, '{}', 2, 0),
                    ('discord', 'room', '2', 2, 0, 'raw', 3, 0),
                    ('slack', 'room', '1', 1, 0, 'data', 4, 0);",
        )
        .unwrap();

        let backup_dir = dir.join("backup");
        migrate(&mut conn, &backup_dir).unwrap();
        assert!(backup_dir.join("cataly-v17.db").exists());
        check_reader(&conn, latest(), 17, &backup_dir).unwrap();

        let plan: String = conn
            .query_row(&format!("EXPLAIN QUERY PLAN {SUM}"), ["discord"], |r| {
                r.get(3)
            })
            .unwrap();
        assert!(
            plan.contains("USING COVERING INDEX arrival_queue_relay_bytes"),
            "{plan}"
        );
        let used = |relay: &str| -> i64 { conn.query_row(SUM, [relay], |r| r.get(0)).unwrap() };
        assert_eq!(used("discord"), 5);
        assert_eq!(used("slack"), 4);

        // Unchanged insert and delete statements, including those in the previous binary,
        // keep the covering index current.
        conn.execute_batch(
            "DELETE FROM arrival_queue WHERE relay = 'discord' AND room = 'room' AND message = '1';
             INSERT INTO arrival_queue (relay, room, message, seq, position_at, raw, bytes, created_ms)
             VALUES ('discord', 'room', '3', 3, 0, 'other', 5, 0);",
        )
        .unwrap();
        assert_eq!(used("discord"), 8);
        assert_eq!(used("slack"), 4);
        assert_eq!(used("telegram"), 0);
    }

    #[test]
    fn newer_incompatible_store_is_refused_with_backup_name() {
        let dir = scratch("schema-new");
        let mut conn = Connection::open(dir.join("s.db")).unwrap();
        migrate(&mut conn, &dir.join("backup")).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 99; UPDATE meta SET value = '99' WHERE key = 'min_reader';",
        )
        .unwrap();
        let err = migrate(&mut conn, &dir.join("backup")).unwrap_err();
        assert!(matches!(err, StoreError::TooNew { found: 99, .. }));
        assert!(
            err.to_string()
                .contains(&format!("cataly-v{}.db", latest()))
        );
        // A newer store whose changes were additive stays readable.
        conn.execute_batch("UPDATE meta SET value = '1' WHERE key = 'min_reader';")
            .unwrap();
        migrate(&mut conn, &dir.join("backup")).unwrap();
    }

    #[test]
    fn legacy_pending_parts_are_pinned_and_old_readers_are_refused() {
        let dir = scratch("schema-destinations");
        let mut conn = Connection::open(dir.join("s.db")).unwrap();
        for migration in MIGRATIONS.iter().take(9) {
            conn.execute_batch(migration.sql).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 9;
             INSERT INTO outbox_parts (relay, room, source, idx, text, nonce, state, created_ms, updated_ms)
             VALUES ('discord', 'room', 'source', 0, 'one', 'n0', 'confirmed', 0, 0),
                    ('discord', 'room', 'source', 1, 'two', 'n1', 'pending', 0, 0);",
        )
        .unwrap();
        migrate(&mut conn, &dir.join("backup")).unwrap();
        let mut rows = conn
            .prepare("SELECT destination, uncertain FROM outbox_parts ORDER BY idx")
            .unwrap();
        let pins: Vec<(String, bool)> = rows
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(pins, vec![("room".into(), false), ("room".into(), true)]);
        assert!(
            conn.execute(
                "UPDATE outbox_parts SET destination = 'elsewhere' WHERE idx = 1",
                [],
            )
            .is_err(),
            "uncertain parts cannot move at the storage boundary"
        );
        assert!(matches!(
            check_reader(&conn, latest(), 9, &dir.join("backup")),
            Err(StoreError::TooNew { .. })
        ));
    }

    #[test]
    fn backup_is_written_before_migrating_an_older_store() {
        let dir = scratch("schema-old");
        let conn = Connection::open(dir.join("s.db")).unwrap();
        // Simulate a store at v1 that this binary would move forward: pretend it is v0 with data.
        conn.execute_batch("CREATE TABLE t (x); PRAGMA user_version = 0;")
            .unwrap();
        backup(&conn, 0, &dir.join("backup")).unwrap();
        assert!(dir.join("backup").join("cataly-v0.db").exists());
    }
}
