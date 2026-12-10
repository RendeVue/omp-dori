//! Store rows of the relays (DESIGN 5.1, 7.3 "Relays" and "Owner"): the account binding, read
//! positions, the arrival queue, hand-offs, read marks, owed replies, the reply outbox and open
//! questions. Each write is one savepoint in the writer's transaction, so a hand-off's queue removal,
//! position move and receipt commit together (DISC-IN req. 49, MSG-03).

use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::lead::{self, LeadDone, SuperkitSource};
use super::{Reads, host};
use crate::host::inbox;

/// The whole arrival queue of one relay is capped at 256 MiB (DISC-IN req. 24).
pub(crate) const QUEUE_CAP_BYTES: i64 = 256 * 1024 * 1024;
/// Hand-offs, read marks and reply receipts are kept at least this long (DISC-IN req. 52,
/// DISC-OUT req. 29).
pub(super) const KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
/// The restart result has one outbox key per original message, independent of the answer text.
pub(crate) const RESTART_RESULT_SUFFIX: &str = "~restart";
/// Recent owed-reply rows kept in addition to any older outstanding ones (DISC-OUT req. 34).
const OWED_KEEP: i64 = 200;
/// The relay's recent-reply window, not the lifetime of an outstanding reply.
pub(crate) const OWED_WINDOW_MS: i64 = 30 * 60 * 1000;
/// The hand-off target of an owner's stop word (`[cataly] stop_words`): recorded so the message is
/// never taken again, handed to no session. No lane key or inbox target starts with `#`.
pub(crate) const STOP_TARGET: &str = "#stop";
/// A local control hand-off, not a lead request; only its already-stored receipt is posted.
pub(crate) const SUPERKIT_TARGET: &str = "#superkit";
/// Retry eligibility is separate from whether the owner has received a confirmed answer.
const OWED_OUTSTANDING: &str = "o.settled_ms IS NULL";
/// A request's done mark is recorded as a read mark under the request's message with this suffix,
/// which no platform's message ID carries (MSG-04).
const DONE_MARK: &str = ":done";

/// The read-mark key of the done mark of the request `message`.
pub(crate) fn done_mark(message: &str) -> String {
    format!("{message}{DONE_MARK}")
}

/// A durable, account-bound classification from an explicit Slack group-DM event.
pub(crate) fn slack_mpim_flag(channel: &str) -> String {
    format!("mpim:{channel}")
}

/// A room's read position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PositionRow {
    pub(crate) room: String,
    pub(crate) position: i64,
    pub(crate) parent: Option<String>,
    pub(crate) held: Option<String>,
}

/// One queued owner message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueRow {
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) seq: i64,
    pub(crate) parent: Option<String>,
    pub(crate) position_at: i64,
    pub(crate) raw: String,
    pub(crate) created_ms: i64,
}

/// A queued owner message's place in the queue, without the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueKey {
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) seq: i64,
}

/// One hand-off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandoffRow {
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) seq: i64,
    pub(crate) target: String,
    pub(crate) request_id: String,
    pub(crate) digest: String,
    pub(crate) state: String,
    pub(crate) answer: String,
    pub(crate) created_ms: i64,
}

/// One outbox part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartRow {
    pub(crate) idx: i64,
    pub(crate) text: String,
    pub(crate) nonce: String,
    pub(crate) destination: Option<String>,
    pub(crate) state: String,
    pub(crate) uncertain: bool,
    pub(crate) retry_done: bool,
    pub(crate) attempted_ms: Option<i64>,
    /// 0 for the answer; n for the n-th later turn OMP started by itself (DISC-OUT req. 21).
    pub(crate) turn: i64,
    /// The files this part carries (a JSON list of paths; EVR req. 68).
    pub(crate) files: Option<String>,
}

/// One owed reply.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct OwedRow {
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) admitted_ms: i64,
    pub(crate) text: String,
    pub(crate) settled_ms: Option<i64>,
}

/// A new lead hand-off's owed words and strictly scoped proof for a Superkit citation.
#[derive(Debug, Clone)]
pub(crate) struct OwedReply {
    pub(crate) text: String,
    pub(crate) original_owner_sent_ms: Option<i64>,
    /// Only present if the relay removed its own address from the words.
    pub(crate) superkit_text: Option<String>,
}

#[cfg(test)]
impl From<&str> for OwedReply {
    fn from(text: &str) -> Self {
        Self {
            text: text.into(),
            original_owner_sent_ms: None,
            superkit_text: None,
        }
    }
}

/// Counts for `cataly status discord`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Counts {
    pub(crate) rooms: i64,
    pub(crate) held: i64,
    pub(crate) queued: i64,
    pub(crate) answers_waiting: i64,
    pub(crate) owed_open: i64,
    pub(crate) owed_settled: i64,
}

/// What a new arrival became.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrived {
    Queued,
    /// The same key is already queued; the first copy wins (DISC-IN req. 25).
    Duplicate,
    /// Already handed off, or not newer than the room's position.
    Handled,
    /// The queue is full; a catch-up read is owed instead (DISC-IN req. 24).
    Full,
}

/// Every relay mutation.
#[derive(Debug, Clone)]
pub(crate) enum RelayWrite {
    /// Records the (account, owner) pair, or reports the one already recorded.
    Bind {
        relay: String,
        account: String,
        owner: String,
    },
    /// Forgets all state of a relay (the owner's explicit reset).
    Reset { relay: String },
    /// Restarts the retention of an owner message's hand-off and its answer's parts from now: a
    /// timer that names it came due, so Cataly's follow-up to it can still be posted where the
    /// answer went.
    Keep {
        relay: String,
        room: String,
        message: String,
    },
    /// A room's first-run position; kept when one exists. Queued messages pull it below themselves.
    Baseline {
        relay: String,
        room: String,
        position: i64,
        parent: Option<String>,
    },
    /// A message that needs no hand-off (not the owner's, an edit): the position moves past it
    /// unless an older owner message of the room is still queued.
    Pass {
        relay: String,
        room: String,
        seq: i64,
    },
    Arrive {
        relay: String,
        /// When false, only this message's queue or hand-off record can prove a duplicate.
        position_dedupe: bool,
        room: String,
        message: String,
        seq: i64,
        parent: Option<String>,
        raw: String,
    },
    /// The hand-off is recorded before the target's inbox gets it (DISC-IN req. 47), with the owed
    /// reply when it goes to the lead.
    Handed {
        relay: String,
        room: String,
        message: String,
        seq: i64,
        target: String,
        request_id: String,
        digest: String,
        owed: Option<OwedReply>,
    },
    /// Takes the queued control, commits the setting if admitted, and queues its receipt.
    SuperkitCommand {
        source: SuperkitSource,
        seq: i64,
        request_id: String,
        digest: String,
        /// No setting for a usage hint or an owner-only response.
        setting: Option<(bool, i64)>,
        accepted: Result<Vec<(String, String)>, String>,
        refused: Result<Vec<(String, String)>, String>,
    },
    /// The queue item is finished: removed, the position moved, and the hand-off (if any) set to
    /// `state` (DISC-IN req. 49).
    Finish {
        relay: String,
        room: String,
        message: String,
        state: Option<String>,
    },
    /// A hand-off failed or is in doubt; the queue item stays and, with a `reason`, the room is
    /// held.
    Doubt {
        relay: String,
        room: String,
        message: String,
        state: String,
        reason: Option<String>,
    },
    /// Holds a room (fence) or releases it (`None`).
    Hold {
        relay: String,
        room: String,
        reason: Option<String>,
    },
    /// Releases the rooms earlier versions held for a hand-off in doubt, or because the lead's
    /// transcript could not be searched; their messages stay queued. `only` limits it to one exact
    /// `(relay, room)`, every relay without it. The rooms released come back.
    ReleaseDoubts { only: Option<(String, String)> },
    Flag {
        relay: String,
        flag: String,
        on: bool,
    },
    ReadMark {
        relay: String,
        room: String,
        message: String,
    },
    /// Stores the parts of an answer before the first post; nothing when parts already exist.
    /// `to` names the room the parts go to, stored as the first part's destination until a post
    /// pins one; `files` go with the last part.
    Outbox {
        relay: String,
        room: String,
        source: String,
        parts: Vec<(String, String)>,
        to: Option<String>,
        files: Option<String>,
    },
    /// Stores the parts of the `turn`-th later turn at indexes from `start`, right after the parts
    /// of the turns before it; nothing when that turn is stored already or the earlier ones are
    /// not. Its hand-off is posting again until they are posted.
    Continue {
        relay: String,
        room: String,
        source: String,
        turn: i64,
        start: i64,
        parts: Vec<(String, String)>,
    },
    /// Pins a pending part's destination and whether an attempt may already have taken effect.
    PartState {
        relay: String,
        room: String,
        source: String,
        idx: i64,
        destination: String,
        uncertain: bool,
    },
    /// One part confirmed with its remote ID; `linked` for a confirmed linked first part.
    PartDone {
        relay: String,
        room: String,
        source: String,
        idx: i64,
        remote: String,
        linked: bool,
    },
    /// The answer of a hand-off: `abandoned`, `posted` (a follow-up answered a request let go), or
    /// `dropped` with its pending parts discarded.
    Answer {
        relay: String,
        room: String,
        message: String,
        answer: String,
    },
    Question {
        relay: String,
        room: String,
        message: String,
        open: bool,
    },
    /// Replaces the relay's state document (Telegram's offset, batch time and guard).
    State { relay: String, doc: String },
    /// Stores one earlier-conversation row and deletes the space's rows older than `keep_ms`
    /// (DISC-IN req. 55-56); the text is already masked and cut.
    Recall {
        relay: String,
        space: String,
        who: String,
        conversation: String,
        message: String,
        text: String,
        keep_ms: i64,
    },
}

/// What a relay write returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelayDone {
    Done,
    Arrived(Arrived),
    /// The binding already recorded, when it differs from the one asked for.
    Bound(Option<(String, String)>),
    /// Rooms released, as relay and room.
    Released(Vec<(String, String)>),
    /// [`RelayWrite::Keep`]: whether the hand-off is still there and its request not deleted.
    Kept(bool),
    /// The queued command is finished, but its selected receipt could not be rendered.
    ControlUnpostable(String),
}

/// One stored earlier-conversation row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecallRow {
    pub(crate) at_ms: i64,
    pub(crate) who: String,
    pub(crate) conversation: String,
    pub(crate) message: String,
    pub(crate) text: String,
}

fn write_state(tx: &Transaction<'_>, change: &RelayWrite, now: i64) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::State { relay, doc } => {
            tx.execute(
                "INSERT INTO relay_state (relay, doc, updated_ms) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (relay) DO UPDATE SET doc = excluded.doc, updated_ms = excluded.updated_ms",
                params![relay, doc, now],
            )?;
        }
        RelayWrite::Recall {
            relay,
            space,
            who,
            conversation,
            message,
            text,
            keep_ms,
        } => {
            tx.execute(
                "DELETE FROM recall WHERE relay = ?1 AND space = ?2 AND at_ms < ?3",
                params![relay, space, now - keep_ms],
            )?;
            tx.execute(
                "INSERT INTO recall (relay, space, at_ms, who, conversation, message, text) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![relay, space, now, who, conversation, message, text],
            )?;
        }
        _ => {}
    }
    Ok(RelayDone::Done)
}

const POSITION_COLUMNS: &str = "room, position, parent, held";
const QUEUE_COLUMNS: &str = "room, message, seq, parent, position_at, raw, created_ms";
const HANDOFF_COLUMNS: &str =
    "room, message, seq, target, request_id, digest, state, answer, created_ms";

fn position_from_row(r: &Row<'_>) -> rusqlite::Result<PositionRow> {
    Ok(PositionRow {
        room: r.get(0)?,
        position: r.get(1)?,
        parent: r.get(2)?,
        held: r.get(3)?,
    })
}

fn queue_from_row(r: &Row<'_>) -> rusqlite::Result<QueueRow> {
    Ok(QueueRow {
        room: r.get(0)?,
        message: r.get(1)?,
        seq: r.get(2)?,
        parent: r.get(3)?,
        position_at: r.get(4)?,
        raw: r.get(5)?,
        created_ms: r.get(6)?,
    })
}

fn handoff_from_row(r: &Row<'_>) -> rusqlite::Result<HandoffRow> {
    Ok(HandoffRow {
        room: r.get(0)?,
        message: r.get(1)?,
        seq: r.get(2)?,
        target: r.get(3)?,
        request_id: r.get(4)?,
        digest: r.get(5)?,
        state: r.get(6)?,
        answer: r.get(7)?,
        created_ms: r.get(8)?,
    })
}

/// Moves a room's position to `seq` unless an older owner message of the room is still queued.
fn advance(
    tx: &Transaction<'_>,
    relay: &str,
    room: &str,
    seq: i64,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE positions SET position = ?3, updated_ms = ?4 WHERE relay = ?1 AND room = ?2 \
         AND position < ?3 AND NOT EXISTS (SELECT 1 FROM arrival_queue \
         WHERE relay = ?1 AND room = ?2 AND seq < ?3)",
        params![relay, room, seq, now],
    )
    .map(drop)
}

/// A reply is answered only after every part of its original turn is confirmed.
fn settle(
    tx: &Transaction<'_>,
    relay: &str,
    room: &str,
    message: &str,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE owed_replies SET settled_ms = ?4 WHERE relay = ?1 AND room = ?2 AND message = ?3 \
         AND settled_ms IS NULL \
         AND EXISTS (SELECT 1 FROM outbox_parts p WHERE p.relay = ?1 AND p.room = ?2 AND p.source = ?3 \
                     AND p.turn = 0 AND p.state = 'confirmed') \
         AND NOT EXISTS (SELECT 1 FROM outbox_parts p WHERE p.relay = ?1 AND p.room = ?2 \
                         AND p.source = ?3 AND p.turn = 0 AND p.state != 'confirmed')",
        params![relay, room, message, now],
    )
    .map(drop)
}

fn bind(
    tx: &Transaction<'_>,
    relay: &str,
    account: &str,
    owner: &str,
    now: i64,
) -> rusqlite::Result<RelayDone> {
    let found: Option<(String, String)> = tx
        .query_row(
            "SELECT account, owner FROM bindings WHERE relay = ?1",
            [relay],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((a, o)) if a == account && o == owner => Ok(RelayDone::Bound(None)),
        Some(other) => Ok(RelayDone::Bound(Some(other))),
        None => {
            tx.execute(
                "INSERT INTO bindings (relay, account, owner, created_ms) VALUES (?1, ?2, ?3, ?4)",
                params![relay, account, owner, now],
            )?;
            Ok(RelayDone::Bound(None))
        }
    }
}

fn reset(tx: &Transaction<'_>, relay: &str) -> rusqlite::Result<()> {
    for table in [
        "bindings",
        "positions",
        "relay_flags",
        "arrival_queue",
        "handoffs",
        "read_marks",
        "owed_replies",
        "outbox_parts",
        "open_questions",
        "relay_state",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE relay = ?1"), [relay])?;
    }
    Ok(())
}

fn arrive(
    tx: &Transaction<'_>,
    w: (&str, &str, &str, i64, Option<&str>, &str),
    position_dedupe: bool,
    now: i64,
) -> rusqlite::Result<Arrived> {
    let (relay, room, message, seq, parent, raw) = w;
    // Slack's admitted event carries positive classification for its conversation. Record it in
    // the same transaction as admission, even for redeliveries of already handled messages.
    // A G prefix or a parent thread alone does not distinguish group DMs from private channels.
    let channel = parent.unwrap_or(room);
    if relay == "slack"
        && !channel.starts_with('D')
        && serde_json::from_str::<serde_json::Value>(raw).is_ok_and(|m| {
            m.get("channel_type").and_then(serde_json::Value::as_str) == Some("mpim")
                && m.get("channel").and_then(serde_json::Value::as_str) == Some(channel)
        })
    {
        tx.execute(
            "INSERT OR IGNORE INTO relay_flags (relay, flag) VALUES (?1, ?2)",
            params![relay, slack_mpim_flag(channel)],
        )?;
    }
    // A hand-off in doubt is finished without a resend, and a release gives up a failed one: both
    // leave the queue but keep their hand-offs, and those terminal records stop a redelivery from
    // handing the message on again. Without position dedupe, a hand-off in any state proves the
    // message was admitted: Slack redelivers an admission that committed after its acknowledgement
    // deadline.
    let handled: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3 \
             AND (state IN ('delivered', 'in_doubt', 'failed') OR NOT ?4))",
        params![relay, room, message, position_dedupe],
        |r| r.get(0),
    )?;
    let position: Option<i64> = tx
        .query_row(
            "SELECT position FROM positions WHERE relay = ?1 AND room = ?2",
            params![relay, room],
            |r| r.get(0),
        )
        .optional()?;
    if handled || (position_dedupe && position.is_some_and(|p| p >= seq)) {
        return Ok(Arrived::Handled);
    }
    let queued: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3)",
        params![relay, room, message],
        |r| r.get(0),
    )?;
    if queued {
        return Ok(Arrived::Duplicate);
    }
    let bytes = i64::try_from(raw.len()).unwrap_or(i64::MAX);
    let used: i64 = tx.query_row(
        "SELECT COALESCE(SUM(bytes), 0) FROM arrival_queue WHERE relay = ?1",
        [relay],
        |r| r.get(0),
    )?;
    if used.saturating_add(bytes) > QUEUE_CAP_BYTES {
        tx.execute(
            "INSERT OR IGNORE INTO relay_flags (relay, flag) VALUES (?1, 'catch_up')",
            [relay],
        )?;
        return Ok(Arrived::Full);
    }
    // A room without a position starts just below its oldest queued message (DISC-IN req. 30).
    if position.is_none() {
        tx.execute(
            "INSERT INTO positions (relay, room, position, parent, held, updated_ms) \
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
            params![relay, room, seq - 1, parent, now],
        )?;
    }
    tx.execute(
        "INSERT INTO arrival_queue (relay, room, message, seq, parent, position_at, raw, bytes, created_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![relay, room, message, seq, parent, position.unwrap_or(seq - 1), raw, bytes, now],
    )?;
    Ok(Arrived::Queued)
}

pub(super) fn write(
    tx: &Transaction<'_>,
    change: &RelayWrite,
    now: i64,
) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::Bind { .. }
        | RelayWrite::Reset { .. }
        | RelayWrite::Baseline { .. }
        | RelayWrite::Pass { .. }
        | RelayWrite::Arrive { .. }
        | RelayWrite::Handed { .. } => write_rows(tx, change, now),
        RelayWrite::SuperkitCommand { .. } => write_superkit(tx, change, now),
        RelayWrite::Finish { .. }
        | RelayWrite::Doubt { .. }
        | RelayWrite::Hold { .. }
        | RelayWrite::ReleaseDoubts { .. }
        | RelayWrite::Flag { .. } => write_queue(tx, change, now),
        RelayWrite::ReadMark { .. }
        | RelayWrite::Outbox { .. }
        | RelayWrite::PartState { .. }
        | RelayWrite::PartDone { .. } => write_replies(tx, change, now),
        RelayWrite::Answer { .. } | RelayWrite::Question { .. } | RelayWrite::Continue { .. } => {
            write_marks(tx, change, now)
        }
        RelayWrite::State { .. } | RelayWrite::Recall { .. } => write_state(tx, change, now),
        RelayWrite::Keep {
            relay,
            room,
            message,
        } => {
            // Only a request Cataly may still answer is kept, as `answer` takes it: handed to it,
            // not failed, not deleted.
            let kept = tx.execute(
                "UPDATE handoffs SET updated_ms = ?4 WHERE relay = ?1 AND room = ?2 AND message = ?3 \
                 AND target = ?5 AND state IN ('handed', 'delivered', 'in_doubt') \
                 AND answer <> 'dropped'",
                params![relay, room, message, now, inbox::LEAD],
            )?;
            if kept == 0 {
                return Ok(RelayDone::Kept(false));
            }
            tx.execute(
                "UPDATE outbox_parts SET updated_ms = ?4 \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3",
                params![relay, room, message, now],
            )?;
            Ok(RelayDone::Kept(true))
        }
    }
}

fn write_rows(tx: &Transaction<'_>, change: &RelayWrite, now: i64) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::Bind {
            relay,
            account,
            owner,
        } => bind(tx, relay, account, owner, now),
        RelayWrite::Reset { relay } => reset(tx, relay).map(|()| RelayDone::Done),
        RelayWrite::Baseline {
            relay,
            room,
            position,
            parent,
        } => {
            let below: Option<i64> = tx.query_row(
                "SELECT MIN(seq) - 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2",
                params![relay, room],
                |r| r.get(0),
            )?;
            let position = below.map_or(*position, |b| b.min(*position));
            tx.execute(
                "INSERT OR IGNORE INTO positions (relay, room, position, parent, held, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                params![relay, room, position, parent, now],
            )?;
            Ok(RelayDone::Done)
        }
        RelayWrite::Pass { relay, room, seq } => {
            advance(tx, relay, room, *seq, now).map(|()| RelayDone::Done)
        }
        RelayWrite::Arrive {
            relay,
            position_dedupe,
            room,
            message,
            seq,
            parent,
            raw,
        } => arrive(
            tx,
            (relay, room, message, *seq, parent.as_deref(), raw),
            *position_dedupe,
            now,
        )
        .map(RelayDone::Arrived),
        RelayWrite::Handed {
            relay,
            room,
            message,
            seq,
            target,
            request_id,
            digest,
            owed,
        } => {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO handoffs (relay, room, message, seq, target, request_id, digest, \
                 state, answer, created_ms, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'handed', 'waiting', ?8, ?8)",
                params![relay, room, message, seq, target, request_id, digest, now],
            )?;
            if let Some(owed) = owed {
                tx.execute(
                    "INSERT OR IGNORE INTO owed_replies
                     (relay, room, message, admitted_ms, text, original_owner_sent_ms, superkit_text) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        relay,
                        room,
                        message,
                        now,
                        owed.text,
                        owed.original_owner_sent_ms.filter(|_| inserted != 0),
                        owed.superkit_text.as_ref().filter(|_| inserted != 0)
                    ],
                )?;
                // When the owner last wrote, for the away digest (OJ req. 50).
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('owner_last_ms', ?1) \
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [now.to_string()],
                )?;
            }
            Ok(RelayDone::Done)
        }
        _ => Ok(RelayDone::Done),
    }
}

fn write_superkit(
    tx: &Transaction<'_>,
    change: &RelayWrite,
    now: i64,
) -> rusqlite::Result<RelayDone> {
    let RelayWrite::SuperkitCommand {
        source,
        seq,
        request_id,
        digest,
        setting,
        accepted,
        refused,
    } = change
    else {
        return Err(rusqlite::Error::InvalidQuery);
    };
    let SuperkitSource {
        relay,
        room,
        message,
    } = source;
    let queued: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3)",
        params![relay, room, message],
        |r| r.get(0),
    )?;
    if !queued {
        return Ok(RelayDone::Done);
    }
    let parts = if let Some((enabled, sent_ms)) = setting {
        match lead::set_superkit(tx, source, *sent_ms, *enabled, false, now)? {
            LeadDone::Done => accepted,
            LeadDone::Refused(_) => refused,
            LeadDone::Count(_) => return Err(rusqlite::Error::InvalidQuery),
        }
    } else {
        accepted
    };
    write_rows(
        tx,
        &RelayWrite::Handed {
            relay: relay.clone(),
            room: room.clone(),
            message: message.clone(),
            seq: *seq,
            target: SUPERKIT_TARGET.into(),
            request_id: request_id.clone(),
            digest: digest.clone(),
            owed: None,
        },
        now,
    )?;
    let outcome = match parts {
        Ok(parts) => {
            write_replies(
                tx,
                &RelayWrite::Outbox {
                    relay: relay.clone(),
                    room: room.clone(),
                    source: message.clone(),
                    parts: parts.clone(),
                    to: None,
                    files: None,
                },
                now,
            )?;
            RelayDone::Done
        }
        Err(why) => {
            write_marks(
                tx,
                &RelayWrite::Answer {
                    relay: relay.clone(),
                    room: room.clone(),
                    message: message.clone(),
                    answer: "dropped".into(),
                },
                now,
            )?;
            RelayDone::ControlUnpostable(why.clone())
        }
    };
    write_queue(
        tx,
        &RelayWrite::Finish {
            relay: relay.clone(),
            room: room.clone(),
            message: message.clone(),
            state: Some("delivered".into()),
        },
        now,
    )?;
    Ok(outcome)
}

/// A citation must be in the newest delivery and in the conversation bound to the lead now.
/// Match the transcript identity, not the launch handle, so reopening that conversation works.
pub(super) fn superkit_current(
    tx: &Transaction<'_>,
    source: &SuperkitSource,
    sent_ms: i64,
) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM handoffs h JOIN owed_replies o USING (relay, room, message) \
             JOIN receipts r ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON i.id = r.inbox_id \
             JOIN deliveries d ON d.id = i.delivery_id \
             JOIN lead_anchor a ON a.singleton = 1 \
             JOIN lead_bindings b ON (b.handle, b.session_id, b.session_file) = \
                 (a.handle, d.session_id, d.session_file) \
             WHERE h.target = ?1 AND h.relay = ?2 AND h.room = ?3 AND h.message = ?4 \
             AND o.original_owner_sent_ms = ?5 AND o.settled_ms IS NULL \
             AND h.state IN ('handed', 'delivered') AND h.answer = 'waiting' \
             AND i.state IN ('sent', 'delivered') AND d.id = ({}))",
            host::NEWEST_DELIVERY
        ),
        params![inbox::LEAD, source.relay, source.room, source.message, sent_ms],
        |r| r.get(0),
    )
}

fn write_queue(tx: &Transaction<'_>, change: &RelayWrite, now: i64) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::Finish {
            relay,
            room,
            message,
            state,
        } => {
            let seq: Option<i64> = tx
                .query_row(
                    "DELETE FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3 RETURNING seq",
                    params![relay, room, message],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(state) = state {
                tx.execute(
                    "UPDATE handoffs SET state = ?4, updated_ms = ?5 WHERE relay = ?1 AND room = ?2 \
                     AND message = ?3",
                    params![relay, room, message, state, now],
                )?;
            }
            if let Some(seq) = seq {
                advance(tx, relay, room, seq, now)?;
            }
            Ok(RelayDone::Done)
        }
        RelayWrite::Doubt {
            relay,
            room,
            message,
            state,
            reason,
        } => {
            tx.execute(
                "UPDATE handoffs SET state = ?4, updated_ms = ?5 WHERE relay = ?1 AND room = ?2 AND message = ?3",
                params![relay, room, message, state, now],
            )?;
            if let Some(reason) = reason {
                tx.execute(
                    "UPDATE positions SET held = ?3, updated_ms = ?4 WHERE relay = ?1 AND room = ?2",
                    params![relay, room, reason, now],
                )?;
            }
            Ok(RelayDone::Done)
        }
        RelayWrite::Hold {
            relay,
            room,
            reason,
        } => {
            tx.execute(
                "UPDATE positions SET held = ?3, updated_ms = ?4 WHERE relay = ?1 AND room = ?2",
                params![relay, room, reason, now],
            )?;
            if reason.is_none() {
                // A released room's failed hand-offs are given up: their messages count as
                // handled. One in doubt stays queued for the relay, which tells the lead of it.
                let doubtful: Vec<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT message FROM handoffs WHERE relay = ?1 AND room = ?2 \
                         AND state = 'failed'",
                    )?;
                    stmt.query_map(params![relay, room], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                for message in doubtful {
                    write(
                        tx,
                        &RelayWrite::Finish {
                            relay: relay.clone(),
                            room: room.clone(),
                            message,
                            state: None,
                        },
                        now,
                    )?;
                }
            }
            Ok(RelayDone::Done)
        }
        RelayWrite::ReleaseDoubts { only } => release_doubts(tx, only.as_ref(), now),
        RelayWrite::Flag { relay, flag, on } => {
            if *on {
                tx.execute(
                    "INSERT OR IGNORE INTO relay_flags (relay, flag) VALUES (?1, ?2)",
                    params![relay, flag],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM relay_flags WHERE relay = ?1 AND flag = ?2",
                    params![relay, flag],
                )?;
            }
            Ok(RelayDone::Done)
        }
        _ => Ok(RelayDone::Done),
    }
}

/// [`RelayWrite::ReleaseDoubts`]: a room held for a queued hand-off of it in doubt (the hold names
/// its message), or because the lead's transcript could not be searched, loses its hold. Its
/// message stays queued for the relay: one in doubt is told to the lead and finished, never handed
/// again; one with no hand-off yet is decided by the transcript first.
fn release_doubts(
    tx: &Transaction<'_>,
    only: Option<&(String, String)>,
    now: i64,
) -> rusqlite::Result<RelayDone> {
    let held: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT p.relay, p.room FROM positions p WHERE p.held IS NOT NULL \
             AND (?1 IS NULL OR (p.relay = ?1 AND p.room = ?2)) AND ( \
             p.held LIKE 'message %: the lead''s transcript could not be searched%' OR EXISTS ( \
             SELECT 1 FROM arrival_queue q JOIN handoffs h ON h.relay = q.relay \
             AND h.room = q.room AND h.message = q.message \
             WHERE q.relay = p.relay AND q.room = p.room AND h.state = 'in_doubt' \
             AND p.held LIKE 'message ' || q.message || ':%')) \
             ORDER BY p.relay, p.room",
        )?;
        let (relay, room) = only.map(|(relay, room)| (relay, room)).unzip();
        stmt.query_map(params![relay, room], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (relay, room) in &held {
        tx.execute(
            "UPDATE positions SET held = NULL, updated_ms = ?3 WHERE relay = ?1 AND room = ?2",
            params![relay, room, now],
        )?;
    }
    Ok(RelayDone::Released(held))
}

fn write_replies(
    tx: &Transaction<'_>,
    change: &RelayWrite,
    now: i64,
) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::ReadMark {
            relay,
            room,
            message,
        } => {
            tx.execute(
                "INSERT OR IGNORE INTO read_marks (relay, room, message, at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![relay, room, message, now],
            )?;
            settle(tx, relay, room, message, now).map(|()| RelayDone::Done)
        }
        RelayWrite::Outbox {
            relay,
            room,
            source,
            parts,
            to,
            files,
        } => {
            if let Some(message) = source.strip_suffix(RESTART_RESULT_SUFFIX)
                && !restart_result_allowed(tx, relay, room, message)?
            {
                return Ok(RelayDone::Done);
            }
            let existing: i64 = tx.query_row(
                "SELECT COUNT(*) FROM outbox_parts WHERE relay = ?1 AND room = ?2 AND source = ?3",
                params![relay, room, source],
                |r| r.get(0),
            )?;
            if existing == 0 {
                for (idx, (nonce, text)) in parts.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO outbox_parts (relay, room, source, idx, text, nonce, destination, \
                         state, created_ms, updated_ms, files) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?8, 'pending', ?7, ?7, ?9)",
                        params![
                            relay,
                            room,
                            source,
                            i64::try_from(idx).unwrap_or(i64::MAX),
                            text,
                            nonce,
                            now,
                            // Only the first part: the rest follow it, so an untried later part
                            // never names a room over one where an earlier part was pinned.
                            to.as_ref().filter(|_| idx == 0),
                            files.as_ref().filter(|_| idx + 1 == parts.len())
                        ],
                    )?;
                }
            }
            // A late answer to a request let go with nothing stored is its answer all the same.
            tx.execute(
                "UPDATE handoffs SET answer = 'posting', updated_ms = ?4 WHERE relay = ?1 AND room = ?2 \
                 AND message = ?3 AND (answer = 'waiting' OR (answer = 'abandoned' AND ?5 = 0))",
                params![relay, room, source, now, existing],
            )?;
            Ok(RelayDone::Done)
        }
        RelayWrite::PartState {
            relay,
            room,
            source,
            idx,
            destination,
            uncertain,
        } => {
            tx.execute(
                "UPDATE outbox_parts SET destination = ?5, \
                 retry_done = CASE WHEN ?6 = 0 THEN 0 WHEN uncertain = 1 THEN 1 ELSE retry_done END, \
                 attempted_ms = CASE WHEN ?6 = 0 THEN NULL ELSE COALESCE(attempted_ms, ?7) END, \
                 uncertain = ?6, updated_ms = ?7 \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3 AND idx = ?4 AND state = 'pending'",
                params![relay, room, source, idx, destination, uncertain, now],
            )?;
            Ok(RelayDone::Done)
        }
        RelayWrite::PartDone {
            relay,
            room,
            source,
            idx,
            remote,
            linked,
        } => {
            tx.execute(
                "UPDATE outbox_parts SET state = 'confirmed', remote = ?5, linked = ?6, updated_ms = ?7, uncertain = 0 \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3 AND idx = ?4",
                params![relay, room, source, idx, remote, linked, now],
            )?;
            tx.execute(
                "UPDATE handoffs SET answer = CASE WHEN EXISTS (SELECT 1 FROM outbox_parts \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3 AND uncertain = 1) \
                 THEN 'abandoned' ELSE 'posted' END, updated_ms = ?4 WHERE relay = ?1 AND room = ?2 \
                 AND message = ?3 AND NOT EXISTS (SELECT 1 FROM outbox_parts WHERE relay = ?1 \
                 AND room = ?2 AND source = ?3 AND state = 'pending')",
                params![relay, room, source, now],
            )?;
            settle(tx, relay, room, source, now).map(|()| RelayDone::Done)
        }
        _ => Ok(RelayDone::Done),
    }
}

fn write_marks(tx: &Transaction<'_>, change: &RelayWrite, now: i64) -> rusqlite::Result<RelayDone> {
    match change {
        RelayWrite::Answer {
            relay,
            room,
            message,
            answer,
        } => {
            tx.execute(
                "UPDATE handoffs SET answer = ?4, updated_ms = ?5 WHERE relay = ?1 AND room = ?2 AND message = ?3",
                params![relay, room, message, answer, now],
            )?;
            if answer == "abandoned" {
                tx.execute(
                    "UPDATE outbox_parts SET state = 'dropped', retry_done = 1, updated_ms = ?4 \
                     WHERE relay = ?1 AND room = ?2 AND source = ?3 AND state = 'pending' AND uncertain = 1",
                    params![relay, room, message, now],
                )?;
            }
            if answer == "dropped" {
                tx.execute(
                    "UPDATE outbox_parts SET state = 'dropped', updated_ms = ?4 WHERE relay = ?1 \
                     AND room = ?2 AND source = ?3 AND state = 'pending'",
                    params![relay, room, message, now],
                )?;
            }
            // A follow-up answered a request let go: its owed reply is settled with it, though no
            // linked first part of the request's own answer is confirmed.
            if answer == "posted" {
                tx.execute(
                    "UPDATE owed_replies SET settled_ms = ?4 WHERE relay = ?1 AND room = ?2 \
                     AND message = ?3 AND settled_ms IS NULL",
                    params![relay, room, message, now],
                )?;
            }
            Ok(RelayDone::Done)
        }
        RelayWrite::Question {
            relay,
            room,
            message,
            open,
        } => {
            if *open {
                tx.execute(
                    "INSERT OR IGNORE INTO open_questions (relay, room, message, created_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![relay, room, message, now],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM open_questions WHERE relay = ?1 AND room = ?2 AND message = ?3",
                    params![relay, room, message],
                )?;
            }
            Ok(RelayDone::Done)
        }
        RelayWrite::Continue {
            relay,
            room,
            source,
            turn,
            start,
            parts,
        } => {
            let (last_idx, last_turn, open): (Option<i64>, Option<i64>, bool) = tx.query_row(
                "SELECT MAX(idx), MAX(turn), EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 \
                 AND room = ?2 AND message = ?3 AND answer IN ('posting', 'posted', 'abandoned')) \
                 FROM outbox_parts WHERE relay = ?1 AND room = ?2 AND source = ?3",
                params![relay, room, source],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if !open || last_turn.is_none_or(|t| t >= *turn) || last_idx != Some(start - 1) {
                return Ok(RelayDone::Done);
            }
            for (i, (nonce, text)) in parts.iter().enumerate() {
                tx.execute(
                    "INSERT INTO outbox_parts (relay, room, source, idx, text, nonce, state, turn, \
                     created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, ?8)",
                    params![
                        relay,
                        room,
                        source,
                        start.saturating_add(i64::try_from(i).unwrap_or(i64::MAX)),
                        text,
                        nonce,
                        turn,
                        now
                    ],
                )?;
            }
            tx.execute(
                "UPDATE handoffs SET answer = 'posting', updated_ms = ?4 WHERE relay = ?1 AND room = ?2 \
                 AND message = ?3 AND answer IN ('posted', 'abandoned')",
                params![relay, room, source, now],
            )?;
            Ok(RelayDone::Done)
        }
        _ => Ok(RelayDone::Done),
    }
}

/// Retention (DISC-IN req. 52, DISC-OUT req. 29, 34).
pub(super) fn maintain(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    // The messages Cataly's timers name, read once per statement; a timer document that is not
    // valid JSON names none.
    const TIMED: &str = "WITH timed(ref) AS (SELECT CASE WHEN json_valid(doc) \
         THEN json_extract(doc, '$.message') END FROM coord WHERE kind = ?2)";
    let old = now - KEEP_MS;
    // A lane answers in its own thread, so a lane hand-off's answer stays 'waiting'. A hand-off
    // one of Cataly's timers answers stays while the timer lasts, with its answer's parts (where
    // the answer went), so the timer's follow-up can be posted there.
    tx.execute(
        &format!(
            "{TIMED} DELETE FROM handoffs AS h WHERE h.updated_ms < ?1 AND h.state = 'delivered' \
             AND (h.target <> ?3 OR h.answer NOT IN ('waiting', 'posting')) \
             AND (h.target <> ?5 OR h.answer <> 'posting') \
             AND NOT EXISTS (SELECT 1 FROM arrival_queue q \
             WHERE q.relay = h.relay AND q.room = h.room AND q.message = h.message) \
             AND NOT EXISTS (SELECT 1 FROM outbox_parts p WHERE p.relay = h.relay AND p.room = h.room \
                            AND p.source = h.message || ?4 AND p.state = 'pending') \
             AND EXISTS (SELECT 1 FROM positions p WHERE p.relay = h.relay AND p.room = h.room \
             AND p.position >= h.seq) \
             AND h.relay || ':' || h.room || '/' || h.message \
             NOT IN (SELECT ref FROM timed WHERE ref IS NOT NULL)"
        ),
        params![old, super::coord::TIMER, inbox::LEAD, RESTART_RESULT_SUFFIX, SUPERKIT_TARGET],
    )?;
    tx.execute(
        &format!(
            "{TIMED} DELETE FROM outbox_parts AS p WHERE p.updated_ms < ?1 AND NOT EXISTS \
             (SELECT 1 FROM outbox_parts o WHERE o.relay = p.relay AND o.room = p.room \
             AND o.source = p.source AND o.state = 'pending') AND NOT EXISTS (SELECT 1 FROM \
             restart_follow_ups f WHERE f.relay = p.relay AND f.room = p.room \
             AND (p.source = f.message OR p.source = f.message || ?3)) \
             AND p.relay || ':' || p.room || '/' || p.source \
             NOT IN (SELECT ref FROM timed WHERE ref IS NOT NULL)"
        ),
        params![old, super::coord::TIMER, RESTART_RESULT_SUFFIX],
    )?;
    tx.execute("DELETE FROM read_marks WHERE at_ms < ?1", [old])?;
    tx.execute(
        &format!(
            "DELETE FROM owed_replies AS o WHERE NOT ({OWED_OUTSTANDING}) \
             AND rowid NOT IN (SELECT rowid FROM owed_replies ORDER BY admitted_ms DESC LIMIT ?1)"
        ),
        [OWED_KEEP],
    )
    .map(drop)
}

fn restart_result_allowed(
    conn: &rusqlite::Connection,
    relay: &str,
    room: &str,
    message: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM restart_follow_ups WHERE relay = ?1 AND room = ?2 \
                        AND message = ?3 AND inbox_id IS NOT NULL)",
        params![relay, room, message],
        |r| r.get(0),
    )
}

impl Reads {
    pub(crate) fn restart_result_allowed(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        restart_result_allowed(&self.0, relay, room, message)
    }

    /// Restart results ready to post or retry beside the ordinary reply outbox.
    pub(crate) fn restart_results_pending(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM restart_follow_ups f JOIN handoffs USING (relay, room, message) \
             WHERE relay = ?1 AND f.inbox_id IS NOT NULL AND EXISTS (SELECT 1 FROM outbox_parts p \
             WHERE p.relay = f.relay AND p.room = f.room AND p.source = f.message || ?2 AND p.state = 'pending') \
             ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, RESTART_RESULT_SUFFIX], handoff_from_row)?
            .collect()
    }

    pub(crate) fn positions(&self, relay: &str) -> rusqlite::Result<Vec<PositionRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {POSITION_COLUMNS} FROM positions WHERE relay = ?1 ORDER BY room"
        ))?;
        stmt.query_map([relay], position_from_row)?.collect()
    }

    /// The queue's order, lowest message first (DISC-IN req. 26), without the messages.
    pub(crate) fn queue_keys(&self, relay: &str) -> rusqlite::Result<Vec<QueueKey>> {
        let mut stmt = self.0.prepare(
            "SELECT room, message, seq FROM arrival_queue WHERE relay = ?1 ORDER BY seq, id",
        )?;
        stmt.query_map([relay], |r| {
            Ok(QueueKey {
                room: r.get(0)?,
                message: r.get(1)?,
                seq: r.get(2)?,
            })
        })?
        .collect()
    }

    /// One queued message; `None` once it left the queue.
    pub(crate) fn queue_row(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<QueueRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM arrival_queue \
                     WHERE relay = ?1 AND room = ?2 AND message = ?3"
                ),
                params![relay, room, message],
                queue_from_row,
            )
            .optional()
    }

    /// Whether any message waits in the queue.
    pub(crate) fn queue_waiting(&self, relay: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1)",
            [relay],
            |r| r.get(0),
        )
    }

    /// Decision 15 for a live arrival: the room's position when an `Arrive` of this message would
    /// queue it now and nothing of it is stored yet (no queue item, no hand-off), else `None`. The
    /// room must already have a position and not be held, so a crash before the arrival commits
    /// leaves the message to the catch-up read.
    pub(crate) fn arrives_at_once(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        seq: i64,
        bytes: usize,
    ) -> rusqlite::Result<Option<i64>> {
        let found: Option<(i64, Option<String>)> = self
            .0
            .query_row(
                "SELECT position, held FROM positions WHERE relay = ?1 AND room = ?2",
                params![relay, room],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((position, None)) = found else {
            return Ok(None);
        };
        if position >= seq {
            return Ok(None);
        }
        let (known, used): (bool, i64) = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3) \
             OR EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3), \
             (SELECT COALESCE(SUM(bytes), 0) FROM arrival_queue WHERE relay = ?1)",
            params![relay, room, message],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        Ok((!known && used.saturating_add(bytes) <= QUEUE_CAP_BYTES).then_some(position))
    }

    /// The relay's state document.
    pub(crate) fn relay_state(&self, relay: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT doc FROM relay_state WHERE relay = ?1",
                [relay],
                |r| r.get(0),
            )
            .optional()
    }

    /// The earlier-conversation space of one room: its listed parent, else the room itself.
    pub(crate) fn recall_space(&self, relay: &str, room: &str) -> rusqlite::Result<String> {
        self.0.query_row(
            "SELECT COALESCE((SELECT parent FROM positions WHERE relay = ?1 AND room = ?2), ?2)",
            params![relay, room],
            |r| r.get(0),
        )
    }

    /// The newest `limit` earlier-conversation rows of a space since `since_ms`, newest first.
    pub(crate) fn recall(
        &self,
        relay: &str,
        space: &str,
        since_ms: i64,
        limit: u32,
    ) -> rusqlite::Result<Vec<RecallRow>> {
        let mut stmt = self.0.prepare(
            "SELECT at_ms, who, conversation, message, text FROM recall \
             WHERE relay = ?1 AND space = ?2 AND at_ms >= ?3 ORDER BY at_ms DESC, id DESC LIMIT ?4",
        )?;
        stmt.query_map(params![relay, space, since_ms, limit], |r| {
            Ok(RecallRow {
                at_ms: r.get(0)?,
                who: r.get(1)?,
                conversation: r.get(2)?,
                message: r.get(3)?,
                text: r.get(4)?,
            })
        })?
        .collect()
    }

    pub(crate) fn flag(&self, relay: &str, flag: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM relay_flags WHERE relay = ?1 AND flag = ?2)",
            params![relay, flag],
            |r| r.get(0),
        )
    }

    pub(crate) fn handoff(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<HandoffRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3"
                ),
                params![relay, room, message],
                handoff_from_row,
            )
            .optional()
    }

    /// The owner's own words of a message handed off to `target`, and when it was admitted: the
    /// proof an owner-bound lead op cites (plan §7). `None` when no such hand-off exists; the text
    /// is empty when the owner wrote nothing of his own (a forward, an attachment alone).
    pub(crate) fn owner_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        target: &str,
    ) -> rusqlite::Result<Option<(String, i64)>> {
        self.0
            .query_row(
                "SELECT o.text, o.admitted_ms FROM handoffs h JOIN owed_replies o \
                 ON o.relay = h.relay AND o.room = h.room AND o.message = h.message \
                 WHERE h.relay = ?1 AND h.room = ?2 AND h.message = ?3 AND h.target = ?4 \
                 AND h.state IN ('handed', 'delivered')",
                params![relay, room, message, target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    /// An original, platform-authenticated owner message eligible to authorize a control.
    /// Legacy owed replies and messages containing examples never carry this proof.
    pub(crate) fn original_owner_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<(String, i64, i64)>> {
        self.0
            .query_row(
                "SELECT COALESCE(o.superkit_text, o.text), o.original_owner_sent_ms, o.admitted_ms \
                 FROM handoffs h JOIN owed_replies o USING (relay, room, message) \
                 WHERE h.relay = ?1 AND h.room = ?2 AND h.message = ?3 AND h.target = ?4 \
                 AND h.state IN ('handed', 'delivered') AND o.original_owner_sent_ms IS NOT NULL",
                params![relay, room, message, inbox::LEAD],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
    }

    pub(crate) fn controls_posting(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target = ?2 \
             AND state = 'delivered' AND answer = 'posting' ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, SUPERKIT_TARGET], handoff_from_row)?
            .collect()
    }

    /// Hand-offs to the lead whose answer is still to be read or posted, oldest first. A lane
    /// answers in its own thread, so its hand-offs never get a lead answer. One in doubt counts
    /// only while an answer the lead gave to it is being posted.
    pub(crate) fn answers_open(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target = ?2 \
             AND answer IN ('waiting', 'posting') \
             AND (state IN ('handed', 'delivered') OR (state = 'in_doubt' AND answer = 'posting')) \
             ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, inbox::LEAD], handoff_from_row)?
            .collect()
    }

    /// The newest hand-off to `target` with an answer stored: only the last request's turns can
    /// still go on, as the next input ends them.
    pub(crate) fn answer_newest(
        &self,
        relay: &str,
        target: &str,
    ) -> rusqlite::Result<Option<HandoffRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target = ?2 \
                     AND answer IN ('posting', 'posted', 'abandoned') AND state IN ('handed', 'delivered') \
                     ORDER BY created_ms DESC, seq DESC LIMIT 1"
                ),
                params![relay, target],
                handoff_from_row,
            )
            .optional()
    }

    /// Whether an owner message in `room` was admitted after `since_ms`: a phone escalation for a
    /// question asked there is dropped once he answers in that room.
    pub(crate) fn owner_spoke_since(
        &self,
        relay: &str,
        room: &str,
        since_ms: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM owed_replies WHERE relay = ?1 AND room = ?2 \
             AND admitted_ms > ?3) OR EXISTS(SELECT 1 FROM handoffs WHERE relay = ?1 \
             AND room = ?2 AND created_ms > ?3 AND target = ?4)",
            params![relay, room, since_ms, inbox::LEAD],
            |r| r.get(0),
        )
    }

    /// Original transcripts of recently delivered requests, restricted to proven retired leads.
    pub(crate) fn retired_answer_files(
        &self,
        relay: &str,
        since: i64,
    ) -> rusqlite::Result<std::collections::HashMap<String, String>> {
        let mut stmt = self.0.prepare(
            "SELECT h.request_id, d.session_file FROM handoffs h \
             JOIN receipts r ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON i.id = r.inbox_id \
             JOIN deliveries d ON d.id = i.delivery_id AND d.target = h.target \
             WHERE h.relay = ?1 AND h.target = ?2 AND h.created_ms >= ?3 \
               AND h.answer IN ('waiting', 'posting', 'posted') \
               AND h.state IN ('handed', 'delivered') \
               AND EXISTS (SELECT 1 FROM sessions s WHERE s.session_file = d.session_file \
                           AND s.role = 'lead' AND s.stop_how = 'rolled_over')",
        )?;
        stmt.query_map(params![relay, inbox::LEAD, since], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect()
    }

    pub(crate) fn parts(
        &self,
        relay: &str,
        room: &str,
        source: &str,
    ) -> rusqlite::Result<Vec<PartRow>> {
        let mut stmt = self.0.prepare(
            "SELECT idx, text, nonce, destination, state, uncertain, turn, files, retry_done, attempted_ms FROM outbox_parts \
             WHERE relay = ?1 AND room = ?2 AND source = ?3 ORDER BY idx",
        )?;
        stmt.query_map(params![relay, room, source], |r| {
            Ok(PartRow {
                idx: r.get(0)?,
                text: r.get(1)?,
                nonce: r.get(2)?,
                destination: r.get(3)?,
                state: r.get(4)?,
                uncertain: r.get(5)?,
                turn: r.get(6)?,
                files: r.get(7)?,
                retry_done: r.get(8)?,
                attempted_ms: r.get(9)?,
            })
        })?
        .collect()
    }

    pub(crate) fn read_marked(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM read_marks WHERE relay = ?1 AND room = ?2 AND message = ?3)",
            params![relay, room, message],
            |r| r.get(0),
        )
    }

    /// Hand-offs whose answer was posted since `since_ms` and whose done mark is not recorded. The
    /// answer is posted once its own parts are, whatever later turn still waits to follow it.
    pub(crate) fn done_owed(
        &self,
        relay: &str,
        since_ms: i64,
    ) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs h WHERE relay = ?1 AND updated_ms >= ?2 AND target <> ?4 \
             AND (answer = 'posted' OR (answer = 'posting' \
             AND EXISTS (SELECT 1 FROM outbox_parts o WHERE o.relay = h.relay AND o.room = h.room \
             AND o.source = h.message AND o.turn = 0 AND o.state = 'confirmed') \
             AND NOT EXISTS (SELECT 1 FROM outbox_parts o WHERE o.relay = h.relay AND o.room = h.room \
             AND o.source = h.message AND o.turn = 0 AND o.state != 'confirmed'))) \
             AND NOT EXISTS (SELECT 1 FROM read_marks m WHERE m.relay = h.relay \
             AND m.room = h.room AND m.message = h.message || ?3) ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(
            params![relay, since_ms, DONE_MARK, SUPERKIT_TARGET],
            handoff_from_row,
        )?
        .collect()
    }

    /// All outstanding owed replies, across relays and without an admission-time cutoff, and the
    /// restart follow-ups whose result is not confirmed, unless their inbox entry failed.
    pub(crate) fn owed_reply_count(&self) -> rusqlite::Result<i64> {
        self.0.query_row(
            &format!(
                "SELECT (SELECT COUNT(*) FROM owed_replies o WHERE {OWED_OUTSTANDING}) + \
                 (SELECT COUNT(*) FROM restart_follow_ups f WHERE NOT COALESCE( \
                  (SELECT MIN(p.state = 'confirmed') FROM outbox_parts p WHERE p.relay = f.relay \
                   AND p.room = f.room AND p.source = f.message || ?1), 0) \
                  AND NOT EXISTS (SELECT 1 FROM inbox i WHERE i.id = f.inbox_id AND i.state = 'failed'))"
            ),
            [RESTART_RESULT_SUFFIX],
            |r| r.get(0),
        )
    }

    /// Owed replies admitted since `since_ms`, newest first.
    pub(crate) fn owed(&self, relay: &str, since_ms: i64) -> rusqlite::Result<Vec<OwedRow>> {
        let mut stmt = self.0.prepare(
            "SELECT room, message, admitted_ms, text, settled_ms FROM owed_replies WHERE relay = ?1 \
             AND admitted_ms >= ?2 ORDER BY admitted_ms DESC LIMIT 200",
        )?;
        stmt.query_map(params![relay, since_ms], |r| {
            Ok(OwedRow {
                room: r.get(0)?,
                message: r.get(1)?,
                admitted_ms: r.get(2)?,
                text: r.get(3)?,
                settled_ms: r.get(4)?,
            })
        })?
        .collect()
    }

    pub(crate) fn open_questions(&self, relay: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self
            .0
            .prepare("SELECT room, message FROM open_questions WHERE relay = ?1")?;
        stmt.query_map([relay], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub(crate) fn relay_counts(&self, relay: &str, since_ms: i64) -> rusqlite::Result<Counts> {
        let count = |sql: &str, extra: Option<i64>| -> rusqlite::Result<i64> {
            match extra {
                Some(v) => self.0.query_row(sql, params![relay, v], |r| r.get(0)),
                None => self.0.query_row(sql, [relay], |r| r.get(0)),
            }
        };
        Ok(Counts {
            rooms: count("SELECT COUNT(*) FROM positions WHERE relay = ?1", None)?,
            held: count(
                "SELECT COUNT(*) FROM positions WHERE relay = ?1 AND held IS NOT NULL",
                None,
            )?,
            queued: count("SELECT COUNT(*) FROM arrival_queue WHERE relay = ?1", None)?,
            answers_waiting: self.0.query_row(
                "SELECT COUNT(*) FROM handoffs WHERE relay = ?1 AND target = ?2 \
                 AND answer IN ('waiting', 'posting')",
                params![relay, inbox::LEAD],
                |r| r.get(0),
            )?,
            owed_open: count(
                "SELECT COUNT(*) FROM owed_replies WHERE relay = ?1 AND settled_ms IS NULL \
                 AND admitted_ms >= ?2",
                Some(since_ms),
            )?,
            owed_settled: count(
                "SELECT COUNT(*) FROM owed_replies WHERE relay = ?1 AND settled_ms IS NOT NULL",
                None,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::open_temp;

    fn arrive(room: &str, seq: i64) -> RelayWrite {
        RelayWrite::Arrive {
            relay: "discord".into(),
            position_dedupe: true,
            room: room.into(),
            message: seq.to_string(),
            seq,
            parent: None,
            raw: "{}".into(),
        }
    }

    #[tokio::test]
    async fn recall_space_is_keyed_by_relay_and_room() {
        let (store, _w, _dir) = open_temp("recall-space");
        for (relay, room, parent) in [
            ("discord", "thread", Some("channel")),
            ("discord", "other", Some("different")),
            ("discord", "direct", None),
            ("slack", "thread", Some("slack-channel")),
            ("slack", "missing", Some("slack-only")),
        ] {
            store
                .relay(RelayWrite::Baseline {
                    relay: relay.into(),
                    room: room.into(),
                    position: 0,
                    parent: parent.map(str::to_string),
                })
                .await
                .unwrap();
        }
        for (relay, room, expected) in [
            ("discord", "thread", "channel"),
            ("discord", "other", "different"),
            ("discord", "direct", "direct"),
            ("discord", "missing", "missing"),
            ("slack", "thread", "slack-channel"),
        ] {
            assert_eq!(
                store
                    .read(move |r| r.recall_space(relay, room))
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn queue_positions_and_settling() {
        let (store, _w, _dir) = open_temp("relay-queue");
        let r = |w| store.relay(w);
        let base = RelayWrite::Baseline {
            relay: "discord".into(),
            room: "c".into(),
            position: 10,
            parent: None,
        };
        r(base).await.unwrap();
        // Not newer than the position: handled; first copy wins; duplicate ignored.
        assert_eq!(
            r(arrive("c", 9)).await.unwrap(),
            RelayDone::Arrived(Arrived::Handled)
        );
        assert_eq!(
            r(arrive("c", 12)).await.unwrap(),
            RelayDone::Arrived(Arrived::Queued)
        );
        assert_eq!(
            r(arrive("c", 12)).await.unwrap(),
            RelayDone::Arrived(Arrived::Duplicate)
        );
        // A later non-owner message cannot move the position past the queued owner message.
        r(RelayWrite::Pass {
            relay: "discord".into(),
            room: "c".into(),
            seq: 15,
        })
        .await
        .unwrap();
        let pos = store.read(|q| q.positions("discord")).await.unwrap();
        assert_eq!(pos[0].position, 10);
        let (waiting, row, gone) = store
            .read(|q| {
                Ok((
                    q.queue_waiting("discord")?,
                    q.queue_row("discord", "c", "12")?,
                    q.queue_row("discord", "c", "9")?,
                ))
            })
            .await
            .unwrap();
        assert!(waiting);
        assert_eq!(row.map(|q| (q.seq, q.raw)), Some((12, "{}".into())));
        assert_eq!(gone, None);
        r(RelayWrite::Handed {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: "discord:c:12".into(),
            digest: "d".into(),
            owed: Some("hi".into()),
        })
        .await
        .unwrap();
        r(RelayWrite::Finish {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            state: Some("delivered".into()),
        })
        .await
        .unwrap();
        let pos = store.read(|q| q.positions("discord")).await.unwrap();
        assert_eq!(pos[0].position, 12);
        assert!(!store.read(|q| q.queue_waiting("discord")).await.unwrap());
        // Delivered once: a later copy is handled.
        assert_eq!(
            r(arrive("c", 12)).await.unwrap(),
            RelayDone::Arrived(Arrived::Handled)
        );
    }

    /// Slack keeps no position dedupe: a redelivery of a message whose admission committed after
    /// its acknowledgement timed out, and was handed off since, is not admitted again.
    #[tokio::test]
    async fn a_redelivery_after_a_timed_out_admission_is_handled() {
        let (store, _w, _dir) = open_temp("relay-redelivery");
        let r = |w| store.relay(w);
        let slack = || RelayWrite::Arrive {
            relay: "slack".into(),
            position_dedupe: false,
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            parent: None,
            raw: "{}".into(),
        };
        // The admission commits, but too late for its acknowledgement.
        assert_eq!(
            r(slack()).await.unwrap(),
            RelayDone::Arrived(Arrived::Queued)
        );
        r(RelayWrite::Handed {
            relay: "slack".into(),
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: "slack:c:12".into(),
            digest: "d".into(),
            owed: Some("hi".into()),
        })
        .await
        .unwrap();
        r(RelayWrite::Finish {
            relay: "slack".into(),
            room: "c".into(),
            message: "12".into(),
            state: None,
        })
        .await
        .unwrap();
        assert!(!store.read(|q| q.queue_waiting("slack")).await.unwrap());
        // Out of the queue and not yet delivered: Slack's redelivery is the same request.
        assert_eq!(
            r(slack()).await.unwrap(),
            RelayDone::Arrived(Arrived::Handled)
        );
    }

    #[tokio::test]
    async fn a_part_records_its_retry_before_the_external_write() {
        let (store, _writer, _dir) = open_temp("part-retry");
        store
            .relay(RelayWrite::Outbox {
                relay: "discord".into(),
                room: "c".into(),
                source: "12".into(),
                parts: vec![("n0".into(), "answer".into())],
                to: None,
                files: None,
            })
            .await
            .unwrap();
        let state = |uncertain| RelayWrite::PartState {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            idx: 0,
            destination: "c".into(),
            uncertain,
        };
        store.relay(state(true)).await.unwrap();
        let first = store.read(|r| r.parts("discord", "c", "12")).await.unwrap();
        assert!(first[0].uncertain && !first[0].retry_done);
        assert!(first[0].attempted_ms.is_some());
        store.relay(state(true)).await.unwrap();
        let second = store.read(|r| r.parts("discord", "c", "12")).await.unwrap();
        assert!(second[0].retry_done);
        assert_eq!(second[0].nonce, first[0].nonce);
        assert_eq!(second[0].attempted_ms, first[0].attempted_ms);
        store.relay(state(false)).await.unwrap();
        let refused = store.read(|r| r.parts("discord", "c", "12")).await.unwrap();
        assert!(!refused[0].uncertain && !refused[0].retry_done);
        assert_eq!(refused[0].attempted_ms, None);
    }

    /// A seen reaction cannot settle an answer while any original part is still pending.
    #[tokio::test]
    async fn owed_replies_settle() {
        let (store, _w, _dir) = open_temp("relay-settle");
        let r = |w| store.relay(w);
        r(arrive("c", 12)).await.unwrap();
        r(RelayWrite::Handed {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: "discord:c:12".into(),
            digest: "d".into(),
            owed: Some("hi".into()),
        })
        .await
        .unwrap();
        r(RelayWrite::Outbox {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            parts: vec![("n0".into(), "a".into()), ("n1".into(), "b".into())],
            to: None,
            files: None,
        })
        .await
        .unwrap();
        r(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            idx: 0,
            remote: "100".into(),
            linked: true,
        })
        .await
        .unwrap();
        let owed = store.read(|q| q.owed("discord", 0)).await.unwrap();
        assert_eq!(owed[0].settled_ms, None);
        r(RelayWrite::ReadMark {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
        })
        .await
        .unwrap();
        let owed = store.read(|q| q.owed("discord", 0)).await.unwrap();
        assert_eq!(owed[0].settled_ms, None);
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 1);
        let h = store
            .read(|q| q.handoff("discord", "c", "12"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.answer, "posting");
        r(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            idx: 1,
            remote: "101".into(),
            linked: false,
        })
        .await
        .unwrap();
        let h = store
            .read(|q| q.handoff("discord", "c", "12"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.answer, "posted");
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn later_turns_follow_the_answer_once() {
        let (store, _w, _dir) = open_temp("relay-later");
        let r = |w| store.relay(w);
        r(arrive("c", 12)).await.unwrap();
        r(RelayWrite::Handed {
            relay: "discord".into(),
            room: "c".into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: "discord:c:12".into(),
            digest: "d".into(),
            owed: Some("hi".into()),
        })
        .await
        .unwrap();
        let later = |turn, start| RelayWrite::Continue {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            turn,
            start,
            parts: vec![(format!("n{start}"), format!("turn {turn}"))],
        };
        // Nothing before the answer is stored.
        r(later(1, 0)).await.unwrap();
        r(RelayWrite::Outbox {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            parts: vec![("n0".into(), "a".into()), ("n1".into(), "b".into())],
            to: None,
            files: None,
        })
        .await
        .unwrap();
        let owed = || async {
            store
                .read(|q| q.done_owed("discord", 0))
                .await
                .unwrap()
                .into_iter()
                .map(|h| h.message)
                .collect::<Vec<_>>()
        };
        assert!(owed().await.is_empty(), "the answer is not posted yet");
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 1);
        r(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            idx: 0,
            remote: "100".into(),
            linked: true,
        })
        .await
        .unwrap();
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 1);
        r(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "c".into(),
            source: "12".into(),
            idx: 1,
            remote: "101".into(),
            linked: true,
        })
        .await
        .unwrap();
        let answer = || async {
            store
                .read(|q| q.handoff("discord", "c", "12"))
                .await
                .unwrap()
                .unwrap()
                .answer
        };
        assert_eq!(answer().await, "posted");
        r(later(1, 2)).await.unwrap();
        // A repeat of the same turn, or one at the wrong index, stores nothing.
        r(later(1, 3)).await.unwrap();
        r(later(2, 4)).await.unwrap();
        assert_eq!(
            answer().await,
            "posting",
            "posting again for the later turn"
        );
        assert_eq!(
            owed().await,
            ["12"],
            "a later turn still to post never holds up the answer's done mark"
        );
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 0);
        let parts = store.read(|q| q.parts("discord", "c", "12")).await.unwrap();
        let kept: Vec<(i64, i64, &str)> = parts
            .iter()
            .map(|p| (p.idx, p.turn, p.text.as_str()))
            .collect();
        assert_eq!(kept, [(0, 0, "a"), (1, 0, "b"), (2, 1, "turn 1")]);
    }

    #[tokio::test]
    async fn binding_and_first_run() {
        let (store, _w, _dir) = open_temp("relay-bind");
        let bind = |a: &str| RelayWrite::Bind {
            relay: "discord".into(),
            account: a.into(),
            owner: "o".into(),
        };
        assert_eq!(
            store.relay(bind("a")).await.unwrap(),
            RelayDone::Bound(None)
        );
        assert_eq!(
            store.relay(bind("a")).await.unwrap(),
            RelayDone::Bound(None)
        );
        assert_eq!(
            store.relay(bind("b")).await.unwrap(),
            RelayDone::Bound(Some(("a".into(), "o".into())))
        );
        // A room without a position starts just below its first queued message.
        store.relay(arrive("t", 50)).await.unwrap();
        store
            .relay(RelayWrite::Baseline {
                relay: "discord".into(),
                room: "t".into(),
                position: 70,
                parent: None,
            })
            .await
            .unwrap();
        let pos = store.read(|q| q.positions("discord")).await.unwrap();
        assert_eq!(pos[0].position, 49);
        store
            .relay(RelayWrite::Reset {
                relay: "discord".into(),
            })
            .await
            .unwrap();
        // After a reset another bot may bind.
        assert_eq!(
            store.relay(bind("c")).await.unwrap(),
            RelayDone::Bound(None)
        );
        assert!(!store.read(|q| q.queue_waiting("discord")).await.unwrap());
    }

    /// Retention prunes an old delivered lane hand-off, whose answer stays 'waiting', and keeps a
    /// lead hand-off still waiting for its answer (DISC-IN req. 52).
    #[tokio::test]
    async fn retention_prunes_old_lane_hand_offs_only() {
        let (store, _w, _dir) = open_temp("relay-keep");
        let r = |w| store.relay(w);
        r(RelayWrite::Baseline {
            relay: "discord".into(),
            room: "c".into(),
            position: 10,
            parent: None,
        })
        .await
        .unwrap();
        for (seq, target) in [(12, "w-1"), (13, inbox::LEAD)] {
            r(arrive("c", seq)).await.unwrap();
            r(RelayWrite::Handed {
                relay: "discord".into(),
                room: "c".into(),
                message: seq.to_string(),
                seq,
                target: target.into(),
                request_id: format!("discord:c:{seq}"),
                digest: "d".into(),
                owed: None,
            })
            .await
            .unwrap();
            r(RelayWrite::Finish {
                relay: "discord".into(),
                room: "c".into(),
                message: seq.to_string(),
                state: Some("delivered".into()),
            })
            .await
            .unwrap();
        }
        let later = crate::sys::now_ms() + KEEP_MS + 1;
        store.maintain(later).await.unwrap();
        let row = |m: &'static str| store.read(move |q| q.handoff("discord", "c", m));
        assert!(
            row("12").await.unwrap().is_none(),
            "the lane hand-off is pruned"
        );
        let lead = row("13").await.unwrap().expect("the lead hand-off is kept");
        assert_eq!(lead.answer, "waiting");
    }

    /// An answered lead hand-off goes with retention, unless one of Cataly's timers names it: then
    /// it stays while the timer lasts, so the timer's follow-up can still be posted.
    #[tokio::test]
    async fn retention_keeps_a_hand_off_a_timer_answers() {
        use crate::store::coord::{CoordWrite, TIMER};
        let (store, _w, _dir) = open_temp("relay-keep-timer");
        let r = |w| store.relay(w);
        r(RelayWrite::Baseline {
            relay: "discord".into(),
            room: "c".into(),
            position: 10,
            parent: None,
        })
        .await
        .unwrap();
        for seq in [12, 13] {
            r(arrive("c", seq)).await.unwrap();
            r(RelayWrite::Handed {
                relay: "discord".into(),
                room: "c".into(),
                message: seq.to_string(),
                seq,
                target: inbox::LEAD.into(),
                request_id: format!("discord:c:{seq}"),
                digest: "d".into(),
                owed: None,
            })
            .await
            .unwrap();
            r(RelayWrite::Finish {
                relay: "discord".into(),
                room: "c".into(),
                message: seq.to_string(),
                state: Some("delivered".into()),
            })
            .await
            .unwrap();
            r(RelayWrite::Answer {
                relay: "discord".into(),
                room: "c".into(),
                message: seq.to_string(),
                answer: "posted".into(),
            })
            .await
            .unwrap();
        }
        let timer = |message: &str| CoordWrite::Put {
            kind: TIMER.into(),
            id: "t".into(),
            doc: serde_json::json!({ "name": "t", "message": message }).to_string(),
            expect: None,
        };
        store.coord(timer("discord:c/13")).await.unwrap();
        // A timer document that is not JSON names nothing and stops no retention.
        store
            .coord(CoordWrite::Put {
                kind: TIMER.into(),
                id: "bad".into(),
                doc: "{not json".into(),
                expect: None,
            })
            .await
            .unwrap();
        let later = crate::sys::now_ms() + KEEP_MS + 1;
        store.maintain(later).await.unwrap();
        let row = |m: &'static str| store.read(move |q| q.handoff("discord", "c", m));
        assert!(row("12").await.unwrap().is_none(), "no timer names 12");
        assert!(row("13").await.unwrap().is_some(), "the timer keeps 13");
        store
            .coord(CoordWrite::Delete {
                kind: TIMER.into(),
                id: "t".into(),
            })
            .await
            .unwrap();
        store.maintain(later).await.unwrap();
        assert!(row("13").await.unwrap().is_none(), "gone with the timer");
    }

    #[tokio::test]
    async fn owed_count_keeps_old_outstanding_messages_after_history_retention() {
        let (store, _w, dir) = open_temp("relay-owed-keep");
        let old = 1;
        {
            let mut conn = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
            let tx = conn.transaction().unwrap();
            for relay in ["discord", "slack", "telegram"] {
                write(
                    &tx,
                    &RelayWrite::Handed {
                        relay: relay.into(),
                        room: "c".into(),
                        message: "12".into(),
                        seq: 12,
                        target: inbox::LEAD.into(),
                        request_id: format!("{relay}:c:12"),
                        digest: "d".into(),
                        owed: Some("hi".into()),
                    },
                    old,
                )
                .unwrap();
            }
            write(
                &tx,
                &RelayWrite::Answer {
                    relay: "telegram".into(),
                    room: "c".into(),
                    message: "12".into(),
                    answer: "abandoned".into(),
                },
                old,
            )
            .unwrap();
            tx.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
                 INSERT INTO owed_replies (relay, room, message, admitted_ms, text, settled_ms) \
                 SELECT 'discord', 'history', CAST(i AS TEXT), ?2, 'answered', ?2 FROM n",
                params![OWED_KEEP, old + 1],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 3);
        store.maintain(old + OWED_WINDOW_MS + 1).await.unwrap();
        assert_eq!(store.read(Reads::owed_reply_count).await.unwrap(), 3);
        assert_eq!(
            store.read(|r| r.owed("telegram", 0)).await.unwrap().len(),
            1
        );
    }

    /// Rooms an earlier version held for a hand-off in doubt, or because the transcript could not
    /// be searched, are released at start with their messages left queued for the relay; one such
    /// room can be released alone. A room held for a failed hand-off, or fenced for another reason,
    /// stays held for the owner, also when it is the one selected.
    #[tokio::test]
    async fn rooms_held_for_a_hand_off_in_doubt_are_released() {
        let (store, _w, _dir) = open_temp("relay-release-doubts");
        let unsearched = "message 12: the lead's transcript could not be searched (out of time)";
        held_for(&store, "d", "in_doubt", "message 12: unsure").await;
        held_for(&store, "f", "failed", "message 12: unsure").await;
        held_for(&store, "u", "in_doubt", unsearched).await;
        // Another fence replaced the hold of a room with a hand-off in doubt.
        held_for(&store, "o", "in_doubt", "message 12: unsure").await;
        hold(&store, "o", Some("fenced")).await;
        // An unsearchable transcript held a room with no hand-off record; another fence did too.
        let unsearched_20 = "message 20: the lead's transcript could not be searched (x)";
        for (room, reason) in [("t", unsearched_20), ("x", "fenced")] {
            store.relay(arrive(room, 20)).await.unwrap();
            hold(&store, room, Some(reason)).await;
        }
        let released = |rooms: &[&str]| {
            let rooms = rooms.iter().map(|r| ("discord".into(), (*r).into()));
            RelayDone::Released(rooms.collect())
        };
        let only = |relay: &str, room: &str| RelayWrite::ReleaseDoubts {
            only: Some((relay.into(), room.into())),
        };
        for (relay, room) in [
            ("discord", "f"),
            ("discord", "x"),
            ("discord", "o"),
            ("slack", "d"),
        ] {
            assert_eq!(store.relay(only(relay, room)).await.unwrap(), released(&[]));
        }
        assert_eq!(
            store.relay(only("discord", "d")).await.unwrap(),
            released(&["d"])
        );
        for room in ["t", "u", "f", "x", "o"] {
            assert!(held(&store, room).await.is_some(), "{room}");
        }
        assert_eq!(
            store
                .relay(RelayWrite::ReleaseDoubts { only: None })
                .await
                .unwrap(),
            released(&["t", "u"])
        );
        for room in ["d", "t", "u"] {
            assert_eq!(held(&store, room).await, None, "{room}");
        }
        for room in ["f", "x", "o"] {
            assert!(held(&store, room).await.is_some(), "{room}");
        }
        // Every message stays queued for the relay to decide (`hand_off`).
        let queued = queued(&store).await;
        for (room, message) in [("d", "12"), ("d", "13"), ("t", "20"), ("u", "12")] {
            let key = (room.to_string(), message.to_string());
            assert!(queued.contains(&key), "{key:?}: {queued:?}");
        }
        // Nothing is left to release.
        assert_eq!(
            store
                .relay(RelayWrite::ReleaseDoubts { only: None })
                .await
                .unwrap(),
            released(&[])
        );
    }

    /// The owner's release gives up a failed hand-off and leaves one in doubt to the relay.
    #[tokio::test]
    async fn a_release_gives_up_a_failed_hand_off_only() {
        let (store, _w, _dir) = open_temp("relay-release-failed");
        held_for(&store, "f", "failed", "message 12: refused").await;
        held_for(&store, "d", "in_doubt", "message 12: unsure").await;
        for room in ["f", "d"] {
            hold(&store, room, None).await;
            assert_eq!(held(&store, room).await, None);
        }
        let queued = queued(&store).await;
        assert!(!queued.contains(&("f".into(), "12".into())), "{queued:?}");
        assert!(queued.contains(&("d".into(), "12".into())), "{queued:?}");
        let h = store
            .read(|q| q.handoff("discord", "d", "12"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.state, "in_doubt", "never marked delivered");
    }

    /// Messages 12 and 13 queued in `room`, 12 handed to the lead and left in `state` with the
    /// room held for `reason`, as earlier versions left it.
    async fn held_for(store: &crate::store::Store, room: &str, state: &str, reason: &str) {
        store.relay(arrive(room, 12)).await.unwrap();
        store.relay(arrive(room, 13)).await.unwrap();
        let handed = RelayWrite::Handed {
            relay: "discord".into(),
            room: room.into(),
            message: "12".into(),
            seq: 12,
            target: "lead".into(),
            request_id: format!("discord:{room}:12"),
            digest: "d".into(),
            owed: None,
        };
        store.relay(handed).await.unwrap();
        let doubt = RelayWrite::Doubt {
            relay: "discord".into(),
            room: room.into(),
            message: "12".into(),
            state: state.into(),
            reason: Some(reason.into()),
        };
        store.relay(doubt).await.unwrap();
    }

    async fn hold(store: &crate::store::Store, room: &str, reason: Option<&str>) {
        let write = RelayWrite::Hold {
            relay: "discord".into(),
            room: room.into(),
            reason: reason.map(str::to_string),
        };
        store.relay(write).await.unwrap();
    }

    async fn held(store: &crate::store::Store, room: &str) -> Option<String> {
        let room = room.to_string();
        store
            .read(move |q| {
                Ok(q.positions("discord")?
                    .into_iter()
                    .find(|p| p.room == room)
                    .and_then(|p| p.held))
            })
            .await
            .unwrap()
    }

    async fn queued(store: &crate::store::Store) -> Vec<(String, String)> {
        store
            .read(|q| q.queue_keys("discord"))
            .await
            .unwrap()
            .into_iter()
            .map(|q| (q.room, q.message))
            .collect()
    }
}
