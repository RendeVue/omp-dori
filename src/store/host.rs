//! Store rows of the session host (DESIGN 7.3 "Sessions"): session records, the inbox, deliveries,
//! receipts and once-only identities. Writes run on the writer thread inside its transaction; reads
//! on the read pool.

use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::Reads;
use crate::host::inbox::{batch_workflow, sender_workflow};

pub(crate) mod anchor;
pub(crate) mod episode;

/// Receipts kept per session (HOST req. 59; decision 20). A receipt belongs to the session its
/// message was written into. Beyond the cap the oldest settled receipts of that session are evicted;
/// an open one (pending, sent, in doubt, failed, or still read by a relay hand-off) never is, and
/// admission never refuses for the cap.
const RECEIPT_CAP: i64 = 512;
/// Which receipt (alias `r`) may be evicted: its message was delivered (or it stored none, or the
/// row is gone) and no relay hand-off still reads it again. No-inbox receipts stay while their
/// lane is fenced: they may include the uncertain steering request.
const SETTLED_RECEIPT: &str = "(r.inbox_id IS NULL OR NOT EXISTS (SELECT 1 FROM inbox i \
     WHERE i.id = r.inbox_id AND i.state <> 'delivered')) \
     AND NOT EXISTS (SELECT 1 FROM handoffs h WHERE h.target = r.target \
     AND h.request_id = r.request_id AND h.state = 'handed') \
     AND (r.inbox_id IS NOT NULL OR NOT EXISTS (SELECT 1 FROM lanes l \
     WHERE l.key = r.target AND json_extract(l.record, '$.doubt') IS NOT NULL))";
/// Once-only identities are remembered this long (COORD req. 19).
pub(super) const ONCE_KEEP_MS: i64 = 30 * 24 * 3600 * 1000;
/// Finished inbox rows, deliveries and their receipts are kept this long (DESIGN 7.2).
const FINISHED_KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
/// An identity with this prefix names the latest note of a recurring kind (notes refreshes,
/// recaps, digests): a new one retires the undelivered earlier one with the same identity instead of
/// being refused as a repeat, and it may come again after delivery.
pub(crate) const LATEST_PREFIX: &str = "latest:";
/// Identity prefix of the notices about one delivery in doubt (a lane's batch, a relay's hand-off):
/// such a notice in doubt raises no notice of its own (COORD req. 20).
pub(crate) const IN_DOUBT_PREFIX: &str = "in-doubt:";
/// Identity of the lead's one notice about its entries in doubt: a newer one replaces it while it
/// waits, and it may come again once delivered.
pub(crate) const IN_DOUBT_NOTICE: &str = "latest:in-doubt";
/// Durable rollover memo, sent ahead of ordinary queued work in the successor.
pub(crate) const HANDOFF_PREFIX: &str = "lead-handoff:";
/// Undelivered messages per target that are not the owner's. Overflow rule: admitting one more
/// retires the oldest undelivered non-owner message (state `failed`, kept 7 days for its receipt).
/// Owner messages and the rollover memo are never retired and do not count.
pub(crate) const INBOX_CAP: i64 = 200;

// Older hubs flush inbox and delivery rows by their exact target, and interpret every row there
// as an ordinary prompt. Keep managed work in a separate storage namespace that cannot be a lane
// key. Current hubs merge both namespaces in queue order; ordinary rows and receipt keys stay put.
const WORKFLOW_TARGET_PREFIX: &str = "workflow:";

fn workflow_target(target: &str) -> String {
    format!("{WORKFLOW_TARGET_PREFIX}{target}")
}

/// One session record (HOST req. 6, 69).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionRow {
    pub(crate) handle: String,
    pub(crate) role: String,
    pub(crate) runtime: String,
    pub(crate) cwd: String,
    pub(crate) name: String,
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    /// `fresh` or `resume`.
    pub(crate) mode: String,
    pub(crate) expected_id: Option<String>,
    pub(crate) expected_file: Option<String>,
    pub(crate) state: String,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) pid: Option<i64>,
    pub(crate) started_ms: i64,
    pub(crate) updated_ms: i64,
    /// How it ended: `clean`, `term`, `kill`, `exited`, `failed`, `lost`.
    pub(crate) stop_how: Option<String>,
    pub(crate) stop_detail: Option<String>,
    pub(crate) stop_ms: Option<i64>,
    pub(crate) fault: Option<String>,
}

const SESSION_COLUMNS: &str = "handle, role, runtime, cwd, name, model, thinking, mode, expected_id, \
     expected_file, state, session_id, session_file, pid, started_ms, updated_ms, stop_how, stop_detail, \
     stop_ms, fault";

fn session_from_row(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        handle: r.get(0)?,
        role: r.get(1)?,
        runtime: r.get(2)?,
        cwd: r.get(3)?,
        name: r.get(4)?,
        model: r.get(5)?,
        thinking: r.get(6)?,
        mode: r.get(7)?,
        expected_id: r.get(8)?,
        expected_file: r.get(9)?,
        state: r.get(10)?,
        session_id: r.get(11)?,
        session_file: r.get(12)?,
        pid: r.get(13)?,
        started_ms: r.get(14)?,
        updated_ms: r.get(15)?,
        stop_how: r.get(16)?,
        stop_detail: r.get(17)?,
        stop_ms: r.get(18)?,
        fault: r.get(19)?,
    })
}

/// A change to a session record; `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionUpdate {
    pub(crate) handle: String,
    pub(crate) state: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) pid: Option<i64>,
    pub(crate) fault: Option<String>,
    /// The stop record: how, detail.
    pub(crate) stop: Option<(String, Option<String>)>,
}

/// A message offered to a target's inbox.
#[derive(Debug, Clone)]
pub(crate) struct Admit {
    pub(crate) target: String,
    pub(crate) request_id: Option<String>,
    /// Digest of the delivery kind and text.
    pub(crate) digest: String,
    pub(crate) sender: String,
    pub(crate) text: String,
    pub(crate) urgent: bool,
    pub(crate) owner: bool,
    pub(crate) identity: Option<String>,
}

/// What the inbox did with an offered message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Admitted {
    Stored(i64),
    /// The request ID was used before with the same text; its inbox row, if it was stored.
    Earlier(Option<i64>),
    /// The request ID was used before with different text.
    Mismatch,
    /// The stable identity is pending or was delivered within 30 days.
    Seen,
}

/// One inbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboxRow {
    pub(crate) id: i64,
    pub(crate) sender: String,
    pub(crate) text: String,
    pub(crate) urgent: bool,
    pub(crate) owner: bool,
    pub(crate) identity: Option<String>,
    pub(crate) state: String,
    pub(crate) delivery_id: Option<String>,
    pub(crate) created_ms: i64,
}

const INBOX_COLUMNS: &str =
    "id, sender, text, urgent, owner, identity, state, delivery_id, created_ms";

fn inbox_from_row(r: &Row<'_>) -> rusqlite::Result<InboxRow> {
    Ok(InboxRow {
        id: r.get(0)?,
        sender: r.get(1)?,
        text: r.get(2)?,
        urgent: r.get(3)?,
        owner: r.get(4)?,
        identity: r.get(5)?,
        state: r.get(6)?,
        delivery_id: r.get(7)?,
        created_ms: r.get(8)?,
    })
}

/// One delivery (PATCH-01 rule 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryRow {
    pub(crate) id: String,
    pub(crate) target: String,
    pub(crate) handle: String,
    pub(crate) session_id: String,
    pub(crate) session_file: String,
    /// `wake`, `follow_up` or `steer`.
    pub(crate) kind: String,
    pub(crate) text: String,
    pub(crate) state: String,
    pub(crate) resent: bool,
    pub(crate) created_ms: i64,
    pub(crate) sent_ms: i64,
    pub(crate) detail: Option<String>,
}

const DELIVERY_COLUMNS: &str = "id, target, handle, session_id, session_file, kind, text, state, resent, \
     created_ms, sent_ms, detail";

fn delivery_from_row(r: &Row<'_>) -> rusqlite::Result<DeliveryRow> {
    let target: String = r.get(1)?;
    Ok(DeliveryRow {
        id: r.get(0)?,
        target: match target.strip_prefix(WORKFLOW_TARGET_PREFIX) {
            Some(lane) => lane.to_string(),
            None => target,
        },
        handle: r.get(2)?,
        session_id: r.get(3)?,
        session_file: r.get(4)?,
        kind: r.get(5)?,
        text: r.get(6)?,
        state: r.get(7)?,
        resent: r.get(8)?,
        created_ms: r.get(9)?,
        sent_ms: r.get(10)?,
        detail: r.get(11)?,
    })
}

/// Every host mutation.
#[derive(Debug, Clone)]
pub(crate) enum HostWrite {
    /// Inserts a new session record; an existing handle fails.
    Record(SessionRow),
    Session(SessionUpdate),
    /// Validated lead binding and anchor advancement in one commit.
    BindLead(SessionUpdate),
    /// A new/fork/branch identity of the current lead, without creating another launch attempt.
    ContinueLead(SessionUpdate),
    LeadIntent(anchor::Intent),
    Episode(episode::Change),
    Admit(Admit),
    /// Reserves an ID and the lane's in-doubt fence atomically before steering (LANE req. 33).
    SteerReceipt {
        target: String,
        request_id: String,
        digest: String,
        session: String,
        fence: String,
    },
    /// Only a definite result lifts the reserved fence; refusal also forgets the receipt.
    SettleSteer {
        target: String,
        request_id: String,
        session: String,
        fence: String,
        refused: bool,
    },
    /// Records a delivery as sent and moves its inbox rows to `sent`, before the write to OMP.
    Send {
        delivery: DeliveryRow,
        inbox: Vec<i64>,
    },
    /// [`HostWrite::Admit`], and when the message is stored, [`HostWrite::Send`] of the batch that
    /// carries it (`inbox` lists the other rows): one commit on the wake path (DESIGN 2.3, 7.2).
    AdmitSend {
        admit: Admit,
        delivery: DeliveryRow,
        inbox: Vec<i64>,
    },
    /// Ends or re-opens a delivery: `delivered`, `in_doubt`, `failed`, `misdelivered` or
    /// `superseded` (never written: its rows become pending again).
    Resolve {
        id: String,
        state: String,
        detail: Option<String>,
    },
    /// Records positive transcript evidence only if the batch is still in doubt.
    ConfirmDoubted {
        id: String,
    },
    /// Ends a target's unsent rows: they belonged to a run that is over (a closed lane's notes).
    Retire {
        target: String,
    },
    /// The one resend of a sent delivery, recorded before it is written: `resent`, sent at
    /// `sent_ms`, into the process `handle`. When nothing was written after all, the same write
    /// puts back what it was (`resent: false`, its earlier time and process).
    Resend {
        id: String,
        handle: String,
        sent_ms: i64,
        resent: bool,
    },
    /// Tests: makes a target's written deliveries older.
    #[cfg(test)]
    Age {
        target: String,
        by_ms: i64,
    },
}

/// What a host write returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostDone {
    Done,
    Admitted(Admitted),
    /// Rows changed.
    Rows(usize),
}

fn record(tx: &Transaction<'_>, row: &SessionRow) -> rusqlite::Result<HostDone> {
    tx.execute(
        &format!(
            "INSERT INTO sessions ({SESSION_COLUMNS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
        ),
        params![
            row.handle,
            row.role,
            row.runtime,
            row.cwd,
            row.name,
            row.model,
            row.thinking,
            row.mode,
            row.expected_id,
            row.expected_file,
            row.state,
            row.session_id,
            row.session_file,
            row.pid,
            row.started_ms,
            row.updated_ms,
            row.stop_how,
            row.stop_detail,
            row.stop_ms,
            row.fault
        ],
    )?;
    if row.role == "lead" {
        tx.execute(
            "UPDATE lead_anchor SET ever_started = 1, \
             intent = CASE WHEN ?1 = 'fresh' THEN 'fresh_failed' ELSE intent END WHERE singleton = 1",
            [&row.mode],
        )?;
    }
    Ok(HostDone::Done)
}

fn update(tx: &Transaction<'_>, u: &SessionUpdate, now: i64) -> rusqlite::Result<HostDone> {
    let (how, detail) = u.stop.clone().map_or((None, None), |(h, d)| (Some(h), d));
    let stop_ms = how.as_ref().map(|_| now);
    let rows = tx.execute(
        "UPDATE sessions SET state = COALESCE(?2, state), session_id = COALESCE(?3, session_id), \
         session_file = COALESCE(?4, session_file), pid = COALESCE(?5, pid), \
         fault = COALESCE(?6, fault), stop_how = COALESCE(?7, stop_how), \
         stop_detail = COALESCE(?8, stop_detail), stop_ms = COALESCE(?9, stop_ms), updated_ms = ?10 \
         WHERE handle = ?1",
        params![
            u.handle,
            u.state,
            u.session_id,
            u.session_file,
            u.pid,
            u.fault,
            how,
            detail,
            stop_ms,
            now
        ],
    )?;
    Ok(HostDone::Rows(rows))
}

pub(super) fn write(
    tx: &Transaction<'_>,
    write: &HostWrite,
    now: i64,
) -> rusqlite::Result<HostDone> {
    match write {
        HostWrite::Record(row) => record(tx, row),
        HostWrite::Session(u) => update(tx, u, now),
        HostWrite::BindLead(u) => anchor::bound(tx, u, now),
        HostWrite::ContinueLead(u) => anchor::continued(tx, u, now),
        HostWrite::LeadIntent(i) => anchor::intent(tx, *i),
        HostWrite::Episode(change) => episode::write(tx, change, now),
        HostWrite::Admit(a) => admit(tx, a, now).map(HostDone::Admitted),
        HostWrite::SteerReceipt {
            target,
            request_id,
            digest,
            session,
            fence,
        } => steer_receipt(tx, target, request_id, digest, session, fence, now),
        HostWrite::SettleSteer {
            target,
            request_id,
            session,
            fence,
            refused,
        } => settle_steer(tx, target, request_id, session, fence, *refused),
        HostWrite::Send { delivery, inbox } => {
            send(tx, delivery, inbox, now)?;
            Ok(HostDone::Done)
        }
        HostWrite::AdmitSend {
            admit: a,
            delivery,
            inbox,
        } => {
            let admitted = admit(tx, a, now)?;
            if let Admitted::Stored(id) = admitted {
                send(tx, delivery, inbox, now)?;
                send_rows(tx, delivery, &[id], now)?;
            }
            Ok(HostDone::Admitted(admitted))
        }
        HostWrite::Resolve { id, state, detail } => resolve(tx, id, state, detail.as_deref(), now),
        HostWrite::ConfirmDoubted { id } => confirm_doubted(tx, id, now),
        HostWrite::Retire { target } => tx
            .execute(
                "UPDATE inbox SET state = 'failed', updated_ms = ?2 \
                 WHERE target IN (?1, ?3) AND state = 'pending'",
                params![target, now, workflow_target(target)],
            )
            .map(HostDone::Rows),
        HostWrite::Resend {
            id,
            handle,
            sent_ms,
            resent,
        } => {
            tx.execute(
                "UPDATE receipts SET session = ?2 WHERE inbox_id IN \
                 (SELECT id FROM inbox WHERE delivery_id = ?1)",
                params![id, handle],
            )?;
            tx.execute(
                "UPDATE deliveries SET handle = ?2, sent_ms = ?3, resent = ?4 \
                 WHERE id = ?1 AND state = 'sent'",
                params![id, handle, sent_ms, resent],
            )
            .map(HostDone::Rows)
        }
        #[cfg(test)]
        HostWrite::Age { target, by_ms } => tx
            .execute(
                "UPDATE deliveries SET sent_ms = sent_ms - ?2 WHERE target IN (?1, ?3)",
                params![target, by_ms, workflow_target(target)],
            )
            .map(HostDone::Rows),
    }
}

fn confirm_doubted(tx: &Transaction<'_>, id: &str, now: i64) -> rusqlite::Result<HostDone> {
    let doubted: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM deliveries WHERE id = ?1 AND target = ?2 AND state = 'in_doubt' \
         AND EXISTS (SELECT 1 FROM inbox WHERE delivery_id = ?1 AND state = 'in_doubt'))",
        params![id, crate::host::inbox::LEAD],
        |row| row.get(0),
    )?;
    if !doubted {
        return Ok(HostDone::Rows(0));
    }
    resolve(
        tx,
        id,
        "delivered",
        Some("its entry was found in the session file"),
        now,
    )
}

fn steer_receipt(
    tx: &Transaction<'_>,
    target: &str,
    request_id: &str,
    digest: &str,
    session: &str,
    fence: &str,
    now: i64,
) -> rusqlite::Result<HostDone> {
    tx.execute(
        "INSERT INTO receipts (target, request_id, digest, inbox_id, created_ms, session) \
         VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
        params![target, request_id, digest, now, session],
    )?;
    trim_receipts(tx, target, session, Some(request_id))?;
    let changed = tx.execute(
        "UPDATE lanes SET record = json_set(record, '$.doubt', ?2) \
         WHERE key = ?1 AND json_extract(record, '$.doubt') IS NULL",
        params![target, fence],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(HostDone::Done)
}

fn settle_steer(
    tx: &Transaction<'_>,
    target: &str,
    request_id: &str,
    session: &str,
    fence: &str,
    refused: bool,
) -> rusqlite::Result<HostDone> {
    tx.execute(
        "UPDATE lanes SET record = json_set(record, '$.doubt', NULL) \
         WHERE key = ?1 AND json_extract(record, '$.doubt') = ?2",
        params![target, fence],
    )?;
    if refused {
        tx.execute(
            "DELETE FROM receipts WHERE target = ?1 AND request_id = ?2 AND inbox_id IS NULL",
            params![target, request_id],
        )?;
    }
    trim_receipts(tx, target, session, None)?;
    Ok(HostDone::Done)
}

fn send(tx: &Transaction<'_>, d: &DeliveryRow, inbox: &[i64], now: i64) -> rusqlite::Result<()> {
    let target = if batch_workflow(&d.text).is_some() {
        workflow_target(&d.target)
    } else {
        d.target.clone()
    };
    tx.execute(
        &format!(
            "INSERT INTO deliveries ({DELIVERY_COLUMNS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'sent', 0, ?8, ?9, NULL)"
        ),
        params![
            d.id,
            target,
            d.handle,
            d.session_id,
            d.session_file,
            d.kind,
            d.text,
            d.created_ms,
            d.sent_ms
        ],
    )?;
    send_rows(tx, d, inbox, now)
}

/// Moves rows to `sent` under `d`, binds their receipts to its session, and trims that session's
/// receipts to the cap by evicting the oldest settled ones.
fn send_rows(
    tx: &Transaction<'_>,
    d: &DeliveryRow,
    inbox: &[i64],
    now: i64,
) -> rusqlite::Result<()> {
    for id in inbox {
        tx.execute(
            "UPDATE inbox SET state = 'sent', delivery_id = ?2, updated_ms = ?3 \
             WHERE id = ?1 AND state = 'pending'",
            params![id, d.id, now],
        )?;
        tx.execute(
            "UPDATE receipts SET session = ?2 WHERE inbox_id = ?1",
            params![id, d.handle],
        )?;
    }
    trim_receipts(tx, &d.target, &d.handle, None)
}

/// The oldest settled receipts go first. `keep` is a steering reservation not yet fenced in this
/// transaction; even when all older receipts are open, it must survive until its outcome is known.
fn trim_receipts(
    tx: &Transaction<'_>,
    target: &str,
    session: &str,
    keep: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "DELETE FROM receipts WHERE rowid IN (SELECT r.rowid FROM receipts AS r \
             WHERE r.target = ?1 AND r.session = ?2 AND {SETTLED_RECEIPT} \
             AND (?4 IS NULL OR r.request_id <> ?4) \
             ORDER BY r.created_ms, r.rowid \
             LIMIT max(0, (SELECT COUNT(*) FROM receipts WHERE target = ?1 AND session = ?2) - ?3))"
        ),
        params![target, session, RECEIPT_CAP, keep],
    )
    .map(drop)
}

pub(super) fn admit(tx: &Transaction<'_>, a: &Admit, now: i64) -> rusqlite::Result<Admitted> {
    if let Some(rid) = &a.request_id {
        let earlier: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT digest, inbox_id FROM receipts WHERE target = ?1 AND request_id = ?2",
                params![a.target, rid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((digest, inbox)) = earlier {
            return Ok(if digest == a.digest {
                Admitted::Earlier(inbox)
            } else {
                Admitted::Mismatch
            });
        }
    }
    let workflow = workflow_target(&a.target);
    let target = if sender_workflow(&a.sender).is_some() {
        &workflow
    } else {
        &a.target
    };
    if let Some(identity) = &a.identity {
        if identity.starts_with(LATEST_PREFIX) {
            tx.execute(
                "UPDATE inbox SET state = 'failed', updated_ms = ?3 \
                 WHERE target = ?1 AND identity = ?2 AND state = 'pending' AND owner = 0",
                params![target, identity, now],
            )?;
        } else {
            let seen: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM once_ids WHERE target = ?1 AND identity = ?2 AND at_ms >= ?3) \
                 OR EXISTS (SELECT 1 FROM inbox WHERE target = ?1 AND identity = ?2 \
                            AND state IN ('pending', 'sent', 'in_doubt'))",
                params![target, identity, now - ONCE_KEEP_MS],
                |r| r.get(0),
            )?;
            if seen {
                return Ok(Admitted::Seen);
            }
        }
    }
    if !a.owner
        && !a
            .identity
            .as_deref()
            .is_some_and(|i| i.starts_with(HANDOFF_PREFIX))
    {
        tx.execute(
            "UPDATE inbox SET state = 'failed', updated_ms = ?3 WHERE id IN ( \
                 SELECT id FROM inbox WHERE target IN (?1, ?5) AND state = 'pending' AND owner = 0 \
                 AND (identity IS NULL OR substr(identity, 1, length(?4)) <> ?4) \
                 ORDER BY id DESC LIMIT -1 OFFSET ?2)",
            params![a.target, INBOX_CAP - 1, now, HANDOFF_PREFIX, workflow],
        )?;
    }
    tx.execute(
        "INSERT INTO inbox (target, sender, text, urgent, owner, identity, state, created_ms, updated_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7)",
        params![
            target, a.sender, a.text, a.urgent, a.owner, a.identity, now
        ],
    )?;
    let id = tx.last_insert_rowid();
    if let Some(rid) = &a.request_id {
        tx.execute(
            "INSERT INTO receipts (target, request_id, digest, inbox_id, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![a.target, rid, a.digest, id, now],
        )?;
    }
    Ok(Admitted::Stored(id))
}

fn resolve(
    tx: &Transaction<'_>,
    id: &str,
    state: &str,
    detail: Option<&str>,
    now: i64,
) -> rusqlite::Result<HostDone> {
    let confirmed = (state == "delivered").then_some(now);
    let rows = tx.execute(
        "UPDATE deliveries SET state = ?2, detail = COALESCE(?3, detail), \
         confirmed_ms = COALESCE(?4, confirmed_ms) WHERE id = ?1",
        params![id, state, detail, confirmed],
    )?;
    let inbox_state = match state {
        "delivered" => Some("delivered"),
        "in_doubt" | "misdelivered" => Some("in_doubt"),
        "failed" => Some("failed"),
        "superseded" => Some("pending"),
        _ => None,
    };
    if let Some(to) = inbox_state {
        let keep_link = to != "pending";
        tx.execute(
            &format!(
                "UPDATE inbox SET state = ?2, updated_ms = ?3{} WHERE delivery_id = ?1",
                if keep_link {
                    ""
                } else {
                    ", delivery_id = NULL"
                }
            ),
            params![id, to, now],
        )?;
    }
    if state == "delivered" {
        tx.execute(
            "INSERT OR REPLACE INTO once_ids (target, identity, at_ms) \
             SELECT target, identity, ?2 FROM inbox WHERE identity IS NOT NULL AND delivery_id = ?1",
            params![id, now],
        )?;
    }
    Ok(HostDone::Rows(rows))
}

/// Retention (DESIGN 7.2): finished inbox rows, deliveries and receipts after 7 days; once-only
/// identities after 30 days; stopped attempts after 30 days, preserving current and pinnable bindings.
pub(super) fn maintain(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    anchor::maintain(tx)?;
    let finished = now - FINISHED_KEEP_MS;
    tx.execute(
        "DELETE FROM inbox WHERE state IN ('delivered', 'failed') AND updated_ms < ?1",
        [finished],
    )?;
    tx.execute(
        "DELETE FROM deliveries WHERE state IN ('delivered', 'failed', 'superseded', 'misdelivered') \
         AND sent_ms < ?1",
        [finished],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM receipts AS r WHERE created_ms < ?1 \
             AND (inbox_id IS NULL OR inbox_id NOT IN (SELECT id FROM inbox)) AND {SETTLED_RECEIPT}"
        ),
        [finished],
    )?;
    tx.execute(
        "DELETE FROM once_ids WHERE at_ms < ?1",
        [now - ONCE_KEEP_MS],
    )?;
    tx.execute(
        "DELETE FROM sessions AS s WHERE s.state IN ('stopped', 'failed') AND s.updated_ms < ?1 \
         AND s.started_ms < (SELECT MAX(started_ms) FROM sessions WHERE role = s.role) \
         AND NOT EXISTS (SELECT 1 FROM lead_bindings b WHERE b.handle = s.handle)",
        [now - ONCE_KEEP_MS],
    )?;
    // Receipts go with their session record (HOST req. 60), unless still open.
    tx.execute(
        &format!(
            "DELETE FROM receipts AS r WHERE r.session IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM sessions WHERE handle = r.session) AND {SETTLED_RECEIPT}"
        ),
        [],
    )
    .map(drop)
}

/// The current or last input to the target, including an uncertain write that may have reached it.
pub(super) const NEWEST_DELIVERY: &str = "SELECT id FROM deliveries \
    WHERE target = ?1 AND state IN ('sent', 'delivered', 'in_doubt') \
    ORDER BY sent_ms DESC, rowid DESC LIMIT 1";

impl Reads {
    /// Records left starting or live (recovery, HOST req. 85).
    pub(crate) fn open_sessions(&self) -> rusqlite::Result<Vec<SessionRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE state IN ('starting', 'live') OR (session_id IS NULL AND state = 'held') ORDER BY started_ms"
        ))?;
        stmt.query_map([], session_from_row)?.collect()
    }

    /// Pending, sent and in-doubt inbox rows of a target, oldest first.
    pub(crate) fn inbox_open(&self, target: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE target IN (?1, ?2) \
             AND state IN ('pending', 'sent', 'in_doubt') ORDER BY id"
        ))?;
        stmt.query_map(params![target, workflow_target(target)], inbox_from_row)?
            .collect()
    }

    /// Whether a pending urgent or owner message waits for the target.
    pub(crate) fn inbox_waking_pending(&self, target: &str) -> rusqlite::Result<bool> {
        // Match the open-state predicate so SQLite can use the partial inbox_open index.
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM inbox WHERE target IN (?1, ?2) \
             AND state IN ('pending', 'sent', 'in_doubt') AND state = 'pending' \
             AND (urgent <> 0 OR owner <> 0))",
            params![target, workflow_target(target)],
            |r| r.get(0),
        )
    }

    /// Count in-doubt rows without reading message bodies. Include the partial index predicate.
    pub(crate) fn inbox_in_doubt_count(&self, target: &str) -> rusqlite::Result<i64> {
        self.0.query_row(
            "SELECT count(*) FROM inbox WHERE target IN (?1, ?2) AND state = 'in_doubt' \
             AND state IN ('pending', 'sent', 'in_doubt')",
            params![target, workflow_target(target)],
            |r| r.get(0),
        )
    }

    /// One inbox row.
    pub(crate) fn inbox_row(&self, id: i64) -> rusqlite::Result<Option<InboxRow>> {
        self.0
            .query_row(
                &format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE id = ?1"),
                [id],
                inbox_from_row,
            )
            .optional()
    }

    /// The inbox rows of one delivery.
    pub(crate) fn inbox_rows_of(&self, delivery: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE delivery_id = ?1 ORDER BY id"
        ))?;
        stmt.query_map([delivery], inbox_from_row)?.collect()
    }

    /// The inbox rows of a target's newest delivery that reached or may have reached it: the input
    /// its current or last turn works on.
    pub(crate) fn newest_delivery_rows(&self, target: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE delivery_id = ({NEWEST_DELIVERY}) ORDER BY id"
        ))?;
        stmt.query_map([target], inbox_from_row)?.collect()
    }

    /// Whether a once-only identity is known for a target: remembered, or on a row of its inbox.
    pub(crate) fn identity_known(&self, target: &str, identity: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM once_ids WHERE target = ?1 AND identity = ?2) \
             OR EXISTS (SELECT 1 FROM inbox WHERE target = ?1 AND identity = ?2)",
            params![target, identity],
            |r| r.get(0),
        )
    }

    /// Where one delivery stands, `None` for an unknown ID.
    pub(crate) fn delivery_state(&self, id: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row("SELECT state FROM deliveries WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()
    }

    /// One delivery, `None` for an unknown ID.
    pub(crate) fn delivery(&self, id: &str) -> rusqlite::Result<Option<DeliveryRow>> {
        self.0
            .query_row(
                &format!("SELECT {DELIVERY_COLUMNS} FROM deliveries WHERE id = ?1"),
                [id],
                delivery_from_row,
            )
            .optional()
    }

    /// The receipt a request ID left, `None` for an unknown ID.
    pub(crate) fn receipt(
        &self,
        target: &str,
        request_id: &str,
    ) -> rusqlite::Result<Option<StoredReceipt>> {
        self.0
            .query_row(
                "SELECT inbox_id, digest FROM receipts WHERE target = ?1 AND request_id = ?2",
                params![target, request_id],
                |r| {
                    Ok(StoredReceipt {
                        inbox_id: r.get(0)?,
                        digest: r.get(1)?,
                    })
                },
            )
            .optional()
    }

    /// The text a request ID put in `target`'s inbox, as handed over; `None` once it is gone.
    pub(crate) fn received_text(
        &self,
        target: &str,
        request_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT i.text FROM receipts r JOIN inbox i ON i.id = r.inbox_id \
                 WHERE r.target = ?1 AND r.request_id = ?2",
                params![target, request_id],
                |r| r.get(0),
            )
            .optional()
    }

    /// Whether an owner message with this request ID would be stored now and its batch recorded
    /// under `delivery`: the ID left no receipt and no delivery has that ID (decision 15: the wake
    /// writes before its commit lands, so it decides first).
    pub(crate) fn admits_at_once(
        &self,
        target: &str,
        request_id: &str,
        delivery: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE target = ?1 AND request_id = ?2) \
             AND NOT EXISTS (SELECT 1 FROM deliveries WHERE id = ?3)",
            params![target, request_id, delivery],
            |r| r.get(0),
        )
    }

    /// The transcripts of a role's newest `limit` session records, newest first.
    pub(crate) fn session_files(&self, role: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare(
            "SELECT session_file FROM sessions WHERE role = ?1 AND session_file IS NOT NULL \
             GROUP BY session_file ORDER BY MAX(started_ms) DESC LIMIT ?2",
        )?;
        stmt.query_map(params![role, limit], |r| r.get(0))?
            .collect()
    }
}

/// A stored receipt: its message digest and the inbox row it stored, if it stored one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredReceipt {
    pub(crate) inbox_id: Option<i64>,
    pub(crate) digest: String,
}

/// Where a target's notices under one identity stand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NoticeState {
    /// The newest one not yet written: its text and whether it wakes the target.
    pub(crate) pending: Option<(String, bool)>,
    /// One is written and not confirmed yet.
    pub(crate) sent: bool,
    /// One is in doubt, and no batch written to the target after it was confirmed.
    pub(crate) doubted: bool,
    /// When one that wakes the target was last written.
    pub(crate) woke_ms: Option<i64>,
}

type DoubtedEntry = (InboxRow, Option<String>);

impl Reads {
    /// Whether a target has a written delivery that still waits for confirmation.
    pub(crate) fn has_sent_deliveries(&self, target: &str) -> rusqlite::Result<bool> {
        // Match the open-state predicate so SQLite can use the partial deliveries_open index.
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM deliveries WHERE target IN (?1, ?2) \
             AND state IN ('sent', 'in_doubt') AND state = 'sent')",
            params![target, workflow_target(target)],
            |r| r.get(0),
        )
    }

    /// Deliveries of a target still `sent` (written, not yet confirmed), oldest first.
    pub(crate) fn sent_deliveries(&self, target: &str) -> rusqlite::Result<Vec<DeliveryRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM deliveries WHERE target IN (?1, ?2) \
             AND state IN ('sent', 'in_doubt') AND state = 'sent' ORDER BY sent_ms"
        ))?;
        stmt.query_map(params![target, workflow_target(target)], delivery_from_row)?
            .collect()
    }

    /// Where the target's notices under `identity` stand. Only a pending notice's text is read.
    pub(crate) fn notice_state(
        &self,
        target: &str,
        identity: &str,
    ) -> rusqlite::Result<NoticeState> {
        let mut stmt = self.0.prepare(
            "SELECT i.state, i.urgent, CASE WHEN i.state = 'pending' THEN i.text END, d.sent_ms \
             FROM inbox i LEFT JOIN deliveries d ON d.id = i.delivery_id WHERE i.target = ?1 \
             AND i.identity = ?2 AND i.state IN ('pending', 'sent', 'in_doubt') ORDER BY i.id DESC",
        )?;
        let rows = stmt.query_map(params![target, identity], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut state = NoticeState::default();
        let mut doubted_ms: Option<i64> = None;
        for row in rows {
            let (s, urgent, text, written) = row?;
            match s.as_str() {
                "pending" => state.pending = state.pending.or(text.map(|t| (t, urgent))),
                "sent" => state.sent = true,
                _ => doubted_ms = doubted_ms.max(written),
            }
        }
        if let Some(at) = doubted_ms {
            state.doubted = !self.0.query_row(
                "SELECT EXISTS (SELECT 1 FROM deliveries WHERE target = ?1 AND state = 'delivered' \
                 AND sent_ms > ?2)",
                params![target, at],
                |r| r.get::<_, bool>(0),
            )?;
        }
        state.woke_ms = self.0.query_row(
            "SELECT MAX(d.sent_ms) FROM inbox i JOIN deliveries d ON d.id = i.delivery_id \
             WHERE i.target = ?1 AND i.identity = ?2 AND i.urgent = 1",
            params![target, identity],
            |r| r.get(0),
        )?;
        Ok(state)
    }

    /// The target's in-doubt entries that are not notices about deliveries in doubt, oldest first:
    /// how many there are, and the first `limit` with each text cut to `chars` characters and the
    /// reason its batch is in doubt.
    pub(crate) fn doubted_entries(
        &self,
        target: &str,
        limit: u32,
        chars: u32,
    ) -> rusqlite::Result<(i64, Vec<DoubtedEntry>)> {
        let mut stmt = self.0.prepare(
            "SELECT i.id, i.sender, substr(i.text, 1, ?3), i.urgent, i.owner, i.identity, i.state, \
             i.delivery_id, i.created_ms, d.detail, COUNT(*) OVER () \
             FROM inbox i LEFT JOIN deliveries d ON d.id = i.delivery_id \
             WHERE i.target IN (?1, ?6) AND i.state = 'in_doubt' AND (i.identity IS NULL \
             OR (i.identity <> ?4 AND substr(i.identity, 1, length(?5)) <> ?5)) \
             ORDER BY i.id LIMIT ?2",
        )?;
        let mut count = 0;
        let rows = stmt
            .query_map(
                params![
                    target,
                    limit,
                    chars,
                    IN_DOUBT_NOTICE,
                    IN_DOUBT_PREFIX,
                    workflow_target(target)
                ],
                |r| {
                    let reason: Option<String> = r.get(9)?;
                    Ok((inbox_from_row(r)?, reason, r.get::<_, i64>(10)?))
                },
            )?
            .map(|row| {
                row.map(|(entry, reason, total)| {
                    count = total;
                    (entry, reason)
                })
            })
            .collect::<rusqlite::Result<_>>()?;
        Ok((count, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Workflow;
    use crate::host::inbox::{batch_text, workflow_sender};
    use crate::store::Store;
    use crate::store::tests::open_temp;

    fn admit(target: &str, rid: Option<&str>, text: &str, identity: Option<&str>) -> HostWrite {
        HostWrite::Admit(Admit {
            target: target.into(),
            request_id: rid.map(Into::into),
            digest: format!("d-{text}"),
            sender: "owner".into(),
            text: text.into(),
            urgent: true,
            owner: true,
            identity: identity.map(Into::into),
        })
    }

    async fn write_rollback_witness(store: &Store) {
        let managed = workflow_sender(Workflow::SuperPlan);
        for (id, sender, brief, sent) in [
            (
                "managedPending",
                managed.as_str(),
                "Plan the waiting work",
                false,
            ),
            ("plainPending", "lead", "Do the waiting work", false),
            (
                "managedSent",
                managed.as_str(),
                "Plan the recovering work",
                true,
            ),
            ("plainSent", "lead", "Do the recovering work", true),
        ] {
            let admit = Admit {
                target: "rollback-lane".into(),
                request_id: Some(id.into()),
                digest: crate::host::inbox::prompt_digest(sender, brief),
                sender: sender.into(),
                text: brief.into(),
                urgent: true,
                owner: false,
                identity: None,
            };
            let write = if sent {
                HostWrite::AdmitSend {
                    admit,
                    delivery: DeliveryRow {
                        id: id.into(),
                        target: "rollback-lane".into(),
                        handle: "attempt".into(),
                        session_id: "session".into(),
                        session_file: "/unused".into(),
                        kind: "wake".into(),
                        text: batch_text(id, &[(sender, 1, brief)]),
                        state: "sent".into(),
                        resent: false,
                        created_ms: 1,
                        sent_ms: if id == "managedSent" { 1 } else { 2 },
                        detail: None,
                    },
                    inbox: vec![],
                }
            } else {
                HostWrite::Admit(admit)
            };
            assert!(matches!(
                store.host(write).await.unwrap(),
                HostDone::Admitted(Admitted::Stored(_))
            ));
        }
    }

    #[tokio::test]
    async fn reopening_keeps_managed_and_ordinary_work_distinct() {
        let (store, writer, dir) = open_temp("workflow-rollback");
        write_rollback_witness(&store).await;
        drop(store);
        writer.join().unwrap().unwrap();

        let db = dir.join("cataly.db");
        // The optional comparison runs the earlier checkout's reader against these exact bytes.
        if let Some(probe) = std::env::var_os("CATALY_PRIOR_WORKFLOW_READER_PROBE") {
            let old = std::process::Command::new(probe)
                .args(["prior_reader_sees_only_ordinary_lane_briefs", "--nocapture"])
                .env("CATALY_WORKFLOW_WITNESS_DB", &db)
                .output()
                .unwrap();
            assert!(
                old.status.success() && String::from_utf8_lossy(&old.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&old.stdout),
                String::from_utf8_lossy(&old.stderr),
            );
            eprint!("{}", String::from_utf8_lossy(&old.stderr));
        }
        let (store, writer) = Store::open(&db, &dir.join("backup")).unwrap();
        store
            .read(|r| {
                // Readers predating managed workflows select only by the ordinary mailbox address.
                let mut legacy = r.0.prepare(
                    "SELECT text FROM inbox WHERE target = 'rollback-lane' AND state = 'pending' \
                     UNION ALL \
                     SELECT text FROM deliveries WHERE target = 'rollback-lane' AND state = 'sent'",
                )?;
                let legacy = legacy
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(
                    legacy,
                    [
                        "Do the waiting work",
                        "[cataly:plainSent] from lead\nDo the recovering work"
                    ]
                );
                let rows = r.inbox_open("rollback-lane")?;
                let pending: Vec<_> = rows
                    .iter()
                    .filter(|row| row.state == "pending")
                    .map(|row| (sender_workflow(&row.sender), row.text.as_str()))
                    .collect();
                assert_eq!(
                    pending,
                    [
                        (Some(Workflow::SuperPlan), "Plan the waiting work"),
                        (None, "Do the waiting work")
                    ]
                );
                let sent = r.sent_deliveries("rollback-lane")?;
                let workflows: Vec<_> = sent.iter().map(|row| batch_workflow(&row.text)).collect();
                assert_eq!(workflows, [Some(Workflow::SuperPlan), None]);
                Ok(())
            })
            .await
            .unwrap();
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn receipts_once_ids_and_resolution() {
        let (store, _writer, _dir) = open_temp("host-rows");
        let first = store
            .host(admit("lead", Some("r1"), "hi", None))
            .await
            .unwrap();
        let HostDone::Admitted(Admitted::Stored(id)) = first else {
            panic!("{first:?}")
        };
        assert_eq!(
            store
                .host(admit("lead", Some("r1"), "hi", None))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Earlier(Some(id)))
        );
        assert_eq!(
            store
                .host(admit("lead", Some("r1"), "other", None))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Mismatch)
        );
        let once = store
            .host(admit("lead", None, "n", Some("x:1")))
            .await
            .unwrap();
        assert!(matches!(once, HostDone::Admitted(Admitted::Stored(_))));
        assert_eq!(
            store
                .host(admit("lead", None, "n", Some("x:1")))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Seen)
        );
        let delivery = DeliveryRow {
            id: "d1".into(),
            target: "lead".into(),
            handle: "h".into(),
            session_id: "s".into(),
            session_file: "/f".into(),
            kind: "wake".into(),
            text: "[cataly:d1]".into(),
            state: "sent".into(),
            resent: false,
            created_ms: 1,
            sent_ms: 1,
            detail: None,
        };
        let open = store.read(|r| r.inbox_open("lead")).await.unwrap();
        store
            .host(HostWrite::Send {
                delivery,
                inbox: open.iter().map(|r| r.id).collect(),
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .read(|r| r.sent_deliveries("lead"))
                .await
                .unwrap()
                .len(),
            1
        );
        store
            .host(HostWrite::Resolve {
                id: "d1".into(),
                state: "in_doubt".into(),
                detail: Some("no answer".into()),
            })
            .await
            .unwrap();
        let rows = store.read(|r| r.inbox_open("lead")).await.unwrap();
        assert!(rows.iter().all(|r| r.state == "in_doubt"), "{rows:?}");
        store
            .host(HostWrite::Resolve {
                id: "d1".into(),
                state: "delivered".into(),
                detail: Some("found in the session transcript".into()),
            })
            .await
            .unwrap();
        let row = store.read(move |r| r.inbox_row(id)).await.unwrap().unwrap();
        assert_eq!(row.state, "delivered");
        assert_eq!(row.delivery_id.as_deref(), Some("d1"));
        // Confirmed identities stay remembered.
        assert_eq!(
            store
                .host(admit("lead", None, "n", Some("x:1")))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Seen)
        );
    }
}

#[cfg(test)]
mod receipt_cap {
    use super::*;
    use crate::store::relay::RelayWrite;
    use crate::store::tests::open_temp;

    fn rid(n: usize) -> String {
        format!("discord:600/{n}")
    }

    fn admit_send(n: usize, handle: &str) -> HostWrite {
        HostWrite::AdmitSend {
            admit: Admit {
                target: "lead".into(),
                request_id: Some(rid(n)),
                digest: format!("d-{n}"),
                sender: "owner".into(),
                text: format!("message {n}"),
                urgent: true,
                owner: true,
                identity: None,
            },
            delivery: DeliveryRow {
                id: format!("b{n}"),
                target: "lead".into(),
                handle: handle.into(),
                session_id: "s".into(),
                session_file: "/f".into(),
                kind: "wake".into(),
                text: format!("[cataly:b{n}]"),
                state: "sent".into(),
                resent: false,
                created_ms: 1,
                sent_ms: 1,
                detail: None,
            },
            inbox: Vec::new(),
        }
    }

    fn count(r: &Reads, session: &str) -> rusqlite::Result<i64> {
        r.0.query_row(
            "SELECT COUNT(*) FROM receipts WHERE target = 'lead' AND session = ?1",
            [session],
            |r| r.get(0),
        )
    }

    async fn host_all(store: &crate::store::Store, writes: Vec<HostWrite>) -> Vec<HostDone> {
        let tasks: Vec<_> = writes
            .into_iter()
            .map(|w| {
                let s = store.clone();
                tokio::spawn(async move { s.host(w).await })
            })
            .collect();
        let mut done = Vec::new();
        for t in tasks {
            done.push(t.await.unwrap().unwrap());
        }
        done
    }

    /// Queues `writes` in order before awaiting any answer: the writer applies them in that order,
    /// still committing them as batches. Spawned tasks would race each other to the queue.
    async fn host_in_order(store: &crate::store::Store, writes: Vec<HostWrite>) -> Vec<HostDone> {
        let mut answers = Vec::new();
        for w in writes {
            answers.push(
                store
                    .queue(|r| crate::store::writer::Request::Host(Box::new(w), r))
                    .await
                    .unwrap(),
            );
        }
        let mut done = Vec::new();
        for a in answers {
            done.push(a.await.unwrap().unwrap());
        }
        done
    }

    async fn relay_all(store: &crate::store::Store, writes: Vec<RelayWrite>) {
        let tasks: Vec<_> = writes
            .into_iter()
            .map(|w| {
                let s = store.clone();
                tokio::spawn(async move { s.relay(w).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().unwrap();
        }
    }

    /// Steering applies the same cap at reservation, without losing its current in-flight ID.
    #[tokio::test]
    async fn steering_receipts_are_capped_per_session() {
        let (store, _writer, _dir) = open_temp("steering-receipt-cap");
        store
            .lanes(crate::store::lanes::LaneWrite::Save {
                key: "lead".into(),
                state: "running".into(),
                outcome: None,
                thread: None,
                opened_ms: 1,
                closed_ms: None,
                record: "{\"doubt\":null}".into(),
                expect: None,
                note: None,
                owner: None,
            })
            .await
            .unwrap();
        let reserve = |session: &str, n: i64| HostWrite::SteerReceipt {
            target: "lead".into(),
            request_id: format!("{session}-{n}"),
            digest: "same-text".into(),
            session: session.into(),
            fence: format!("steering {session}-{n}"),
        };
        let settle = |session: &str, n: i64| HostWrite::SettleSteer {
            target: "lead".into(),
            request_id: format!("{session}-{n}"),
            session: session.into(),
            fence: format!("steering {session}-{n}"),
            refused: false,
        };
        // Filling to the cap evicts nothing. Each reservation and then its settlement are queued at
        // once, in order, so the writer commits them as batches instead of one durable write each.
        let fill = (0..RECEIPT_CAP).flat_map(|n| [reserve("h1", n), settle("h1", n)]);
        host_in_order(&store, fill.collect()).await;
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        for (session, from, to) in [("h1", RECEIPT_CAP, RECEIPT_CAP + 2), ("h2", 0, 1)] {
            for n in from..to {
                store.host(reserve(session, n)).await.unwrap();
                if n >= RECEIPT_CAP {
                    assert_eq!(
                        store.read(move |r| count(r, session)).await.unwrap(),
                        RECEIPT_CAP
                    );
                }
                store.host(settle(session, n)).await.unwrap();
            }
        }
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        assert_eq!(store.read(|r| count(r, "h2")).await.unwrap(), 1);
        for (id, kept) in [
            ("h1-0", false),
            ("h1-1", false),
            ("h1-2", true),
            ("h1-513", true),
            ("h2-0", true),
        ] {
            assert_eq!(
                store
                    .read(move |r| r.receipt("lead", id))
                    .await
                    .unwrap()
                    .is_some(),
                kept,
                "{id}"
            );
        }
    }

    /// Decision 20: 2,000 owner messages to one room within a week all go in (the old shared cap
    /// refused the 513th and held the room). The session keeps its newest 512 receipts, so a repeat
    /// of a recent one is still caught; an in-doubt one and one whose hand-off the relay has not
    /// settled survive every eviction; another session's receipts do not push them out.
    #[tokio::test]
    async fn settled_receipts_are_evicted_oldest_first_per_session() {
        let (store, _writer, _dir) = open_temp("host-receipt-cap");
        let (in_doubt, unsettled) = (3, 5);
        let room = |n: usize| ("discord".to_string(), "600".to_string(), n.to_string());
        // Messages go in 20 rounds of 100, each step of a round queued at once so the writer
        // commits it as one batch: hand-off, admission and write, outcome, relay settlement.
        for round in 0..20 {
            let ns: Vec<usize> = (round * 100..round * 100 + 100).collect();
            let handed = ns.iter().map(|&n| {
                let (relay, room, message) = room(n);
                RelayWrite::Handed {
                    relay,
                    room,
                    message,
                    seq: i64::try_from(n).unwrap(),
                    target: "lead".into(),
                    request_id: rid(n),
                    digest: format!("d-{n}"),
                    owed: None,
                }
            });
            relay_all(&store, handed.collect()).await;
            for (n, done) in ns
                .iter()
                .zip(host_all(&store, ns.iter().map(|&n| admit_send(n, "h1")).collect()).await)
            {
                assert!(
                    matches!(done, HostDone::Admitted(Admitted::Stored(_))),
                    "message {n}: {done:?}"
                );
            }
            let resolved = ns.iter().map(|&n| HostWrite::Resolve {
                id: format!("b{n}"),
                state: if n == in_doubt {
                    "in_doubt"
                } else {
                    "delivered"
                }
                .into(),
                detail: None,
            });
            host_all(&store, resolved.collect()).await;
            let settled = ns.iter().filter(|&&n| n != unsettled).map(|&n| {
                let (relay, room, message) = room(n);
                let state = if n == in_doubt {
                    "in_doubt"
                } else {
                    "delivered"
                };
                RelayWrite::Finish {
                    relay,
                    room,
                    message,
                    state: Some(state.into()),
                }
            });
            relay_all(&store, settled.collect()).await;
        }
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        // A repeat of a recent message is caught and sends nothing.
        for n in [1999, 1500] {
            let again = store.host(admit_send(n, "h1")).await.unwrap();
            assert!(
                matches!(again, HostDone::Admitted(Admitted::Earlier(Some(_)))),
                "{n}: {again:?}"
            );
        }
        // The in-doubt one still reads in doubt: a repeat of it is never resent.
        let again = store.host(admit_send(in_doubt, "h1")).await.unwrap();
        let HostDone::Admitted(Admitted::Earlier(Some(id))) = again else {
            panic!("{again:?}")
        };
        let row = store.read(move |r| r.inbox_row(id)).await.unwrap().unwrap();
        assert_eq!(row.state, "in_doubt");
        // The relay may still read the unsettled hand-off's receipt again.
        let found = store
            .read(move |r| r.receipt("lead", &rid(unsettled)))
            .await
            .unwrap();
        assert!(found.is_some());
        // The oldest settled receipts went first: the round before the kept ones is cut in part.
        for (n, kept) in [(0, false), (1399, false), (1500, true), (1899, true)] {
            let found = store
                .read(move |r| r.receipt("lead", &rid(n)))
                .await
                .unwrap();
            assert_eq!(found.is_some(), kept, "{n}");
        }
        // A message into the next session counts there.
        store.host(admit_send(2000, "h2")).await.unwrap();
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        assert_eq!(store.read(|r| count(r, "h2")).await.unwrap(), 1);
    }
}
