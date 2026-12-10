//! The per-target inbox (COORD-10, COORD-12, COORD-13, COORD-15, COORD-18) and delivery confirmation
//! from session files (PATCH-01 headless rules 1-5, 8-11, 15-17; DESIGN 9.3).
//!
//! A message is stored first, then delivered when its target can read: idle gets a wake (`prompt`),
//! a turn that streams gets a steer (OMP takes it in at the turn's next tool boundary), a turn that
//! only waits for background work gets a follow-up (with nothing streaming, OMP starts a run for
//! either at once, and the terminal runtime's bridge steers only a streaming turn), anything else
//! waits. A target that takes no input (held, a dialog, a paused goal) gets no batch at all until
//! it takes input again: a steer would answer the dialog. Quiet notes never wake a session; they go
//! out with the next wake. Pending messages go out in arrival-ordered batches of at most 256 KiB,
//! including the envelope. Every batch is a delivery whose text starts with the marker
//! `[cataly:<id>]`; it is delivered only when a user entry carrying the marker is found in the
//! target session file (OMP's answer to a steer or follow-up only says it was queued). OMP sends a
//! user message's event before it appends the entry, so the session's owner checks the batch again
//! 100, 300 and 700 ms after that event ([`Rechecks`]), and every 5 s while it is unconfirmed.
//! While a written batch is unconfirmed nothing else is sent to that target. With the same OMP
//! process still running, the batch waits for as long as OMP's input queue holds it or the session
//! is busy (in a turn or a dialog), since OMP writes a queued entry only when it takes the message
//! in; once the session is idle, 30 s without the entry (counted from the end of the turn a steer
//! or follow-up went into) make the batch uncertain. It remains visible but does not block later
//! input. A replay needs proof that the old process is gone and its complete transcript lacks
//! the entry, with the exact same conversation bound again. The retry is recorded before writing.
//! Otherwise the outcome stays uncertain: a marker in prompt text is not receiver deduplication.
//! The lead hears of its uncertain entries through one notice ([`Mailbox::notify_in_doubt`]).

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::{Control, DeliverOutcome, Delivery, Snapshot, Status, Timing, Workflow};
use crate::omp::transcript::{self, Found};
use crate::store::host::{
    Admit, Admitted, DeliveryRow, HANDOFF_PREFIX, HostDone, HostWrite, IN_DOUBT_NOTICE,
    IN_DOUBT_PREFIX, InboxRow,
};
use crate::store::{Store, StoreError};
use crate::sys::now_ms;

/// The lead's mailbox.
pub(crate) const LEAD: &str = "lead";
/// A written batch without its entry is in doubt after this long with its session idle (PATCH-01
/// rules 4 and 10).
pub(crate) const CONFIRM_WITHIN_MS: i64 = 30_000;
/// A written batch is checked again this long after its session's user-message event (plan R3):
/// OMP sends that event before it appends the entry, so a check at the event misses it. The 5 s
/// check while a batch is unconfirmed stays the backstop.
const RECHECKS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(700),
];
/// A record whose session the user left waits this long for it to be current again (PATCH-01 rule 13).
const LEFT_KEEP_MS: i64 = 24 * 60 * 60 * 1000;
/// Sender label of the hub's own notices.
pub(crate) const HUB_SENDER: &str = "cataly";
/// The lead's notice of its entries in doubt wakes it at most this often; in between, a notice waits
/// for its next wake. The owner's in-doubt alarm keeps the same cadence (COORD req. 20).
const ALARM_EVERY_MS: i64 = 15 * 60 * 1000;
/// Entries the lead's notice of its entries in doubt names; it counts the rest.
const NOTICE_LISTED: u32 = 20;
/// Characters of an entry's text its preview needs: 60 shown, one more to tell it was cut.
const PREVIEW_READ: u32 = 61;
/// Identity prefix of notes that may reach a quota-blocked lead.
pub(crate) const QUOTA_PREFIX: &str = "quota-blocked:";
/// Largest delivered text, including its envelope.
const TEXT_MAX: usize = 256 * 1024;
/// A delivery ID as wide as every real one: random and early-wake IDs are 16 hex digits.
const ID_WIDTH: &str = "0000000000000000";
// This sender is created only by the trusted lane dispatcher. Relay text is always below
// the sender line, and lane keys cannot contain a colon.
const WORKFLOW_SENDER: &str = "lead:workflow:";

pub(crate) fn workflow_sender(workflow: Workflow) -> String {
    format!("{WORKFLOW_SENDER}{}", workflow.name())
}

pub(crate) fn sender_workflow(sender: &str) -> Option<Workflow> {
    Workflow::parse(sender.strip_prefix(WORKFLOW_SENDER)?)
}

pub(crate) fn batch_workflow(text: &str) -> Option<Workflow> {
    let header = text.lines().next()?;
    delivery_id(header)?;
    sender_workflow(header.split_once("] from ")?.1)
}

/// A message for a target's inbox.
#[derive(Clone, Debug)]
pub(crate) struct Message {
    /// Who it is from, shown to the agent: `owner`, a lane key, `cataly`.
    pub(crate) sender: String,
    pub(crate) text: String,
    /// Wakes an idle session; quiet notes wait for the next wake.
    pub(crate) urgent: bool,
    /// The owner's own message (still delivered while the session is quota-blocked).
    pub(crate) owner: bool,
    /// Once-only identity (COORD req. 19).
    pub(crate) identity: Option<String>,
    /// Caller request ID for an idempotent submission (HOST req. 56-57).
    pub(crate) request_id: Option<String>,
}

/// Where a message stands (COORD req. 25, HOST req. 58).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReceiptState {
    /// Stored; it goes out when the target can read.
    Waiting,
    /// Written to OMP and admitted; the session-file entry is not confirmed yet.
    Sent,
    /// Found in the target session file.
    Delivered,
    /// It may have arrived: retained for visibility, never automatically resent.
    InDoubt,
    Failed,
    /// An identical once-only message is pending or was delivered recently.
    Duplicate,
}

/// The receipt of one submission. It states admission, never which reply belongs to it (HOST req. 61).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Receipt {
    pub(crate) request_id: Option<String>,
    pub(crate) inbox_id: Option<i64>,
    pub(crate) state: ReceiptState,
    pub(crate) delivery_id: Option<String>,
    pub(crate) reason: Option<String>,
}

/// An inbox entry as `cataly chat inbox` lists it (COORD req. 21).
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Listed {
    pub(crate) index: usize,
    pub(crate) state: String,
    pub(crate) sender: String,
    pub(crate) queued_ms: i64,
    pub(crate) preview: String,
    /// Whether the entry starts a turn (urgent or the owner's); a quiet note waits for the next one.
    pub(crate) wakes: bool,
}

/// Something the inbox owner must report or measure.
#[derive(Clone, Debug)]
pub(crate) enum Note {
    /// A batch was written; when, for the wake latency.
    Sent { written: Option<Instant> },
    /// A batch was found in the session file this long after it was written.
    Confirmed { after_ms: i64 },
    /// A batch is in doubt; `notify` when it carries an entry that is not itself a notice about
    /// deliveries in doubt.
    InDoubt {
        delivery: String,
        rows: Vec<InboxRow>,
        reason: String,
        notify: bool,
    },
    Failed {
        delivery: String,
        rows: usize,
        workflow: Option<Workflow>,
        reason: String,
    },
    /// The batch was found in another session's file (PATCH-01 rule 9): never resent, the owner is
    /// told once.
    Misdelivered {
        delivery: String,
        target_session: String,
        found_session: String,
    },
}

/// Caller request IDs: 1-128 characters, a letter or digit first, then letters, digits, `.`, `_`, `:`
/// or `-` (HOST req. 56).
pub(crate) fn valid_request_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// SHA-256 of the delivery kind and text (HOST req. 57).
pub(crate) fn digest(kind: &str, text: &str) -> String {
    let mut bytes = Vec::with_capacity(kind.len() + 1 + text.len());
    bytes.extend_from_slice(kind.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(text.as_bytes());
    crate::config::sha256_hex(&bytes)
}

/// The prompt receipt binds the structured selection as well as the lead's prose.
pub(crate) fn prompt_digest(sender: &str, text: &str) -> String {
    digest(
        sender_workflow(sender).map_or("prompt", Workflow::name),
        text,
    )
}

/// The marker that identifies a delivery in the session file.
pub(crate) fn marker(delivery_id: &str) -> String {
    format!("[cataly:{delivery_id}]")
}

/// The delivery ID a batch carries in its first-line marker, `[cataly:<id>]`.
pub(crate) fn delivery_id(text: &str) -> Option<&str> {
    text.strip_prefix("[cataly:")?
        .split_once(']')
        .map(|(id, _)| id)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The delivery ID of an owner request's early wake (decision 15), derived from the target and the
/// request ID: a recovery can look for its marker in the transcript without any record of it.
pub(crate) fn wake_id(target: &str, request_id: &str) -> String {
    digest(&format!("wake\0{target}"), request_id)
        .chars()
        .take(16)
        .collect()
}

/// An arrival time as `HH:MM UTC`, or nothing when out of range, written in place.
struct Clock(i64);

impl std::fmt::Display for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match jiff::Timestamp::from_millisecond(self.0) {
            Ok(t) => write!(f, "{}", t.strftime("%H:%M UTC")),
            Err(_) => Ok(()),
        }
    }
}

/// Counts the bytes written to it: a text's length without building the text.
struct Size(usize);

impl std::fmt::Write for Size {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

/// One message as its text; several as one prompt that says how many arrived while the agent was
/// busy, then each numbered with its sender, in arrival order (COORD req. 17). Each part is sender,
/// arrival time and text. The one builder of a batch's text: into a `String` to send, or into a
/// [`Size`] to measure.
fn write_batch(
    out: &mut impl std::fmt::Write,
    head: &str,
    parts: &[(&str, i64, &str)],
) -> std::fmt::Result {
    match parts {
        [(sender, _, text)] => write!(out, "{head} from {sender}\n{text}"),
        many => {
            write!(
                out,
                "{head} {} messages queued during your turn, oldest first:",
                many.len()
            )?;
            for (n, (sender, at_ms, body)) in many.iter().enumerate() {
                write!(out, "\n\n({}) {sender}, {}:\n{body}", n + 1, Clock(*at_ms))?;
            }
            Ok(())
        }
    }
}

/// A batch's text (see [`write_batch`]).
pub(crate) fn batch_text(delivery_id: &str, parts: &[(&str, i64, &str)]) -> String {
    let mut text = String::new();
    let _ = write_batch(&mut text, &marker(delivery_id), parts);
    text
}

/// Whether the text of a batch under `head` fits the delivery limit.
fn batch_fits(head: &str, parts: &[(&str, i64, &str)]) -> bool {
    let mut size = Size(0);
    let _ = write_batch(&mut size, head, parts);
    size.0 <= TEXT_MAX
}

/// The longest arrival-ordered prefix that fits. An oversized first row from an older hub goes
/// alone, so its size refusal can end it as failed.
fn batch_prefix(delivery_id: &str, parts: &[(&str, i64, &str)]) -> usize {
    let head = marker(delivery_id);
    let (mut fits, mut over) = (1, parts.len());
    if batch_fits(&head, parts) {
        return over;
    }
    // Every part lengthens the text: bisect for the last prefix that fits.
    while over - fits > 1 {
        let mid = fits + (over - fits) / 2;
        if parts.get(..mid).is_some_and(|p| batch_fits(&head, p)) {
            fits = mid;
        } else {
            over = mid;
        }
    }
    fits
}

/// The first 60 characters, escaped, with an ellipsis when longer (COORD req. 21).
fn preview(text: &str) -> String {
    let escaped: String = text.chars().flat_map(char::escape_default).collect();
    let mut out: String = escaped.chars().take(60).collect();
    if escaped.chars().count() > 60 {
        out.push('…');
    }
    out
}

fn receipt_of(request_id: Option<String>, row: Option<&InboxRow>) -> Receipt {
    let state = match row.map(|r| r.state.as_str()) {
        Some("pending") => ReceiptState::Waiting,
        Some("sent") => ReceiptState::Sent,
        Some("in_doubt") => ReceiptState::InDoubt,
        Some("failed") => ReceiptState::Failed,
        // Delivered, or delivered and since removed by retention.
        _ => ReceiptState::Delivered,
    };
    Receipt {
        request_id,
        inbox_id: row.map(|r| r.id),
        state,
        delivery_id: row.and_then(|r| r.delivery_id.clone()),
        reason: None,
    }
}

/// The delivery that writes a recorded batch, and the batch ID.
fn outgoing(batch: &DeliveryRow, timing: Timing) -> (String, Delivery) {
    (
        batch.id.clone(),
        Delivery {
            expected_session: batch.session_id.clone(),
            text: batch.text.clone(),
            timing,
            steer: batch.kind == "steer",
            fresh: false,
        },
    )
}

/// What a check of a written batch found.
enum Check {
    Delivered(i64),
    /// Not yet: keep waiting, and send nothing else meanwhile.
    Wait,
    Resend,
    InDoubt(String),
    Failed(String),
    /// Found in the file of this other session.
    Misdelivered(String),
}

/// A written batch with no entry in the file of the same process (PATCH-01 rules 4 and 10). While
/// OMP's input queue holds it or the session is busy ([`super::Snapshot::in_turn`]) it waits, however
/// long: OMP writes a steer's or a follow-up's entry only when it takes the message in (at a tool
/// boundary, or once the turn would end), and a dialog holds both. Once the session is idle and OMP
/// holds it no more it has [`CONFIRM_WITHIN_MS`]: a steer or follow-up from the end of the turn it
/// went into (`turn_ended_ms`), a wake from its write.
fn unconfirmed(
    sent_ms: i64,
    queued: bool,
    now: i64,
    busy: bool,
    turn_ended_ms: Option<i64>,
) -> Check {
    if busy {
        return Check::Wait;
    }
    let since = match turn_ended_ms {
        Some(ended) if queued => ended.max(sent_ms),
        _ => sent_ms,
    };
    if now - since < CONFIRM_WITHIN_MS {
        Check::Wait
    } else {
        Check::InDoubt(
            "its session went idle and no entry carrying it reached the session file within 30 s"
                .into(),
        )
    }
}

/// The checks still due after a session's last user-message event, at [`RECHECKS`] after it.
#[derive(Default)]
pub(crate) struct Rechecks(Option<(tokio::time::Instant, &'static [Duration])>);

impl Rechecks {
    /// Follows a session event: a user message starts the checks over, counted from now.
    pub(crate) fn follow(&mut self, event: &super::SessionEvent) {
        if let super::SessionEvent::Message { role, .. } = event
            && role == "user"
        {
            self.0 = Some((tokio::time::Instant::now(), &RECHECKS));
        }
    }

    /// Waits for the next check, forever when none is due. A wait cut short keeps its check.
    pub(crate) async fn due(&mut self) {
        let Some((from, [next, rest @ ..])) = self.0 else {
            return std::future::pending().await;
        };
        tokio::time::sleep_until(from + *next).await;
        self.0 = Some((from, rest));
    }
}

/// One target's inbox over the store.
#[derive(Clone)]
pub(crate) struct Mailbox {
    pub(crate) target: String,
    pub(crate) store: Store,
}

/// A batch ready to be recorded and written.
struct Batch {
    delivery: DeliveryRow,
    /// Pending rows it carries.
    inbox: Vec<i64>,
    timing: Timing,
    /// It also carries the message being admitted.
    extra: bool,
    /// It carries only that message, under its early-wake ID ([`wake_id`]).
    early: bool,
}

impl Mailbox {
    /// Stores a message (COORD req. 15, 19; HOST req. 57-59). `Err` is a refusal; nothing was stored.
    pub(crate) async fn admit(&self, req: &Message) -> Result<(Receipt, Option<i64>), String> {
        let admit = self.offer(req)?;
        let done = self
            .store
            .host(HostWrite::Admit(admit))
            .await
            .map_err(|e| e.to_string())?;
        self.admitted(req.request_id.clone(), done).await
    }

    /// Stores a message and delivers what may go now (COORD req. 15, 24), committing it before it
    /// is written ([`Mailbox::deliver_as`] without `live`).
    pub(crate) async fn deliver<S: Control>(
        &self,
        req: &Message,
        session: Option<&S>,
        quota_blocked: bool,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        self.deliver_as(req, session, quota_blocked, false).await
    }

    /// Stores a message and delivers what may go now (COORD req. 15, 24). When the target can take
    /// it at once, the message and the batch that carries it are stored in one commit (DESIGN 2.3,
    /// 7.2). With `live` (the caller knows it was not written before), an owner request to the lead
    /// that goes alone is written while that commit runs (decision 15, [`Mailbox::wake_early`]);
    /// anything else after it. Otherwise it is stored and the inbox is flushed as usual. `Err` is a
    /// refusal; nothing was stored.
    pub(crate) async fn deliver_as<S: Control>(
        &self,
        req: &Message,
        session: Option<&S>,
        quota_blocked: bool,
        live: bool,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        let admit = self.offer(req)?;
        let early = req
            .request_id
            .clone()
            .filter(|_| live && self.target == LEAD && req.identity.is_none())
            .map(|rid| (wake_id(&self.target, &rid), rid));
        let alive = session.filter(|s| s.alive());
        // One read decides: nothing written still unconfirmed, the open rows a batch would carry,
        // and whether the store would admit the early wake's request at once.
        let (target, wake) = (self.target.clone(), early.clone());
        let decided = match alive {
            Some(_) => self
                .store
                .read(move |r| {
                    if r.has_sent_deliveries(&target)? {
                        return Ok(None);
                    }
                    let rows = r.inbox_open(&target)?;
                    let at_once = match &wake {
                        Some((id, rid)) => r.admits_at_once(&target, rid, id)?,
                        None => false,
                    };
                    Ok(Some((rows, at_once)))
                })
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let batch = match (alive, decided) {
            (Some(s), Some((rows, at_once))) => self
                .batch(
                    s,
                    quota_blocked,
                    Some(req),
                    early.as_ref().map(|(id, _)| id.as_str()),
                    Some(rows),
                )
                .await
                .map_err(|e| e.to_string())?
                .filter(|b| b.extra)
                .map(|b| (b, at_once)),
            _ => None,
        };
        let (Some((batch, at_once)), Some(session)) = (batch, alive) else {
            let done = self
                .store
                .host(HostWrite::Admit(admit))
                .await
                .map_err(|e| e.to_string())?;
            let (receipt, stored) = self.admitted(req.request_id.clone(), done).await?;
            let notes = match stored {
                Some(_) => self.flush(session, quota_blocked).await,
                None => Ok(Vec::new()),
            };
            return Ok((receipt, stored, self.stored_anyway(notes)));
        };
        if batch.early && at_once {
            return self.wake_early(req, admit, batch, session).await;
        }
        let Batch {
            delivery,
            inbox,
            timing,
            ..
        } = batch;
        let (id, mut outgoing) = outgoing(&delivery, timing);
        // The readback the write needs runs while the commit waits for its fsync.
        let (done, refreshed) = tokio::join!(
            self.store.host(HostWrite::AdmitSend {
                admit,
                delivery,
                inbox,
            }),
            session.refresh()
        );
        let done = done.map_err(|e| e.to_string())?;
        let (receipt, stored) = self.admitted(req.request_id.clone(), done).await?;
        if stored.is_none() {
            // Not stored (a repeat or a duplicate): its batch was not recorded either.
            return Ok((receipt, None, Vec::new()));
        }
        outgoing.fresh = refreshed.is_ok();
        let note = self.write(session, id, outgoing).await;
        let notes = self.stored_anyway(note.map(|n| n.into_iter().collect()));
        Ok((receipt, stored, notes))
    }

    /// The early wake (decision 15): the prompt goes to OMP at once and the commit of the message
    /// and its batch runs alongside, so the wake does not wait for the fsync. It is taken only when
    /// the store would admit the message and the batch carries nothing else, under the ID
    /// [`wake_id`] derives from the request ID. A crash before the commit lands leaves the request
    /// unrecorded in the inbox, and the relay's recovery looks for that marker in the transcript
    /// before any resend (`Lead::written_earlier`); after the commit, the ordinary confirmation
    /// applies. Written with no record is never repeated: the receipt is in doubt (DESIGN 9.3).
    async fn wake_early<S: Control>(
        &self,
        req: &Message,
        admit: Admit,
        batch: Batch,
        session: &S,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        let Batch {
            delivery,
            inbox,
            timing,
            ..
        } = batch;
        let (id, mut outgoing) = outgoing(&delivery, timing);
        #[cfg(debug_assertions)]
        crate::sys::fault::point("wake_before_commit");
        let commit = async {
            // The crash tests after the write need a commit that has not landed (with the
            // relay's arrival held back too for `arrival_after_write`).
            #[cfg(debug_assertions)]
            if crate::sys::fault::named("wake_after_write")
                || crate::sys::fault::named("arrival_after_write")
            {
                std::future::pending::<()>().await;
            }
            self.store
                .host(HostWrite::AdmitSend {
                    admit,
                    delivery,
                    inbox,
                })
                .await
        };
        let write = async {
            outgoing.fresh = session.refresh().await.is_ok();
            let outcome = session.deliver(outgoing).await;
            #[cfg(debug_assertions)]
            {
                crate::sys::fault::point("wake_after_write");
                crate::sys::fault::point("arrival_after_write");
            }
            outcome
        };
        let (done, outcome) = tokio::join!(commit, write);
        #[cfg(debug_assertions)]
        crate::sys::fault::point("wake_after_commit");
        let admitted = match done {
            Ok(done) => self.admitted(req.request_id.clone(), done).await,
            Err(e) => Err(e.to_string()),
        };
        let reached = matches!(
            outcome,
            DeliverOutcome::Delivered { .. } | DeliverOutcome::InDoubt(_)
        );
        match admitted {
            Ok((receipt, Some(stored))) => {
                let note = self.conclude(&id, outcome, None).await;
                let notes = self.stored_anyway(note.map(|n| n.into_iter().collect()));
                Ok((receipt, Some(stored), notes))
            }
            // Nothing reached OMP: the store's answer stands.
            other if !reached => other.map(|(receipt, _)| (receipt, None, Vec::new())),
            other => {
                let why =
                    other.map_or_else(|e| e, |_| "its request ID has an earlier receipt".into());
                crate::log::warn(
                    "wake written without its record",
                    &[("target", &self.target), ("error", &why)],
                );
                Ok((
                    Receipt {
                        request_id: req.request_id.clone(),
                        inbox_id: None,
                        state: ReceiptState::InDoubt,
                        delivery_id: Some(id),
                        reason: Some(format!(
                            "written to the session, but its record was not stored ({why})"
                        )),
                    },
                    None,
                    Vec::new(),
                ))
            }
        }
    }

    /// A store failure after the message was stored is logged, not reported as a refusal: the
    /// message waits in the inbox for the next flush.
    fn stored_anyway(&self, notes: Result<Vec<Note>, StoreError>) -> Vec<Note> {
        notes.unwrap_or_else(|e| {
            crate::log::warn(
                "inbox flush failed",
                &[("target", &self.target), ("error", &e)],
            );
            Vec::new()
        })
    }

    /// Checks a message and turns it into its store record.
    fn offer(&self, req: &Message) -> Result<Admit, String> {
        if let Some(id) = &req.request_id
            && !valid_request_id(id)
        {
            return Err("request IDs are 1-128 letters, digits, '.', '_', ':' or '-', starting with a letter or digit".into());
        }
        if req.text.trim().is_empty() {
            return Err("the text is blank".into());
        }
        if !batch_fits(&marker(ID_WIDTH), &[(&req.sender, 0, &req.text)]) {
            return Err("the text and its envelope are over 256 KiB".into());
        }
        Ok(Admit {
            target: self.target.clone(),
            request_id: req.request_id.clone(),
            digest: prompt_digest(&req.sender, &req.text),
            sender: req.sender.clone(),
            text: req.text.clone(),
            urgent: req.urgent,
            owner: req.owner,
            identity: req.identity.clone(),
        })
    }

    /// The receipt for what the store did with an offered message.
    async fn admitted(
        &self,
        rid: Option<String>,
        done: HostDone,
    ) -> Result<(Receipt, Option<i64>), String> {
        match done {
            HostDone::Admitted(Admitted::Stored(id)) => Ok((
                receipt_of(rid, None).with_state(ReceiptState::Waiting, id),
                Some(id),
            )),
            HostDone::Admitted(Admitted::Earlier(id)) => {
                let row = match id {
                    Some(id) => self.row(id).await.map_err(|e| e.to_string())?,
                    None => None,
                };
                Ok((receipt_of(rid, row.as_ref()), None))
            }
            HostDone::Admitted(Admitted::Mismatch) => {
                Err("this request ID was used before with different text".into())
            }
            HostDone::Admitted(Admitted::Seen) => Ok((
                Receipt {
                    request_id: rid,
                    inbox_id: None,
                    state: ReceiptState::Duplicate,
                    delivery_id: None,
                    reason: Some(
                        "an identical once-only message is pending or was delivered".into(),
                    ),
                },
                None,
            )),
            other => Err(format!("unexpected store answer {other:?}")),
        }
    }

    async fn row(&self, id: i64) -> Result<Option<InboxRow>, StoreError> {
        self.store.read(move |r| r.inbox_row(id)).await
    }

    /// The receipt of an inbox row now.
    pub(crate) async fn receipt(&self, request_id: Option<String>, id: i64) -> Receipt {
        let row = self.row(id).await.ok().flatten();
        receipt_of(request_id, row.as_ref())
    }

    /// Open entries with their 1-based index.
    pub(crate) async fn list(&self) -> Result<Vec<(Listed, InboxRow)>, StoreError> {
        let target = self.target.clone();
        let rows = self.store.read(move |r| r.inbox_open(&target)).await?;
        Ok(rows
            .into_iter()
            .enumerate()
            .map(|(n, row)| {
                (
                    Listed {
                        index: n + 1,
                        state: row.state.clone(),
                        sender: row.sender.clone(),
                        queued_ms: row.created_ms,
                        preview: preview(&row.text),
                        wakes: row.urgent || row.owner,
                    },
                    row,
                )
            })
            .collect())
    }

    /// The number of open entries whose delivery is uncertain.
    pub(crate) async fn in_doubt_count(&self) -> Result<i64, StoreError> {
        let target = self.target.clone();
        self.store
            .read(move |r| r.inbox_in_doubt_count(&target))
            .await
    }

    /// Ends every row not yet written; they belonged to a run that is over. Returns their count.
    pub(crate) async fn retire(&self) -> Result<usize, String> {
        let done = self
            .store
            .host(HostWrite::Retire {
                target: self.target.clone(),
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(match done {
            HostDone::Rows(n) => n,
            _ => 0,
        })
    }

    /// Whether a written batch still waits for its entry.
    pub(crate) async fn unconfirmed(&self) -> bool {
        let target = self.target.clone();
        self.store
            .read(move |r| r.has_sent_deliveries(&target))
            .await
            .unwrap_or(false)
    }

    /// Whether a message that wakes the target (urgent or the owner's) still waits to be written.
    pub(crate) async fn waking_pending(&self) -> bool {
        let target = self.target.clone();
        self.store
            .read(move |r| r.inbox_waking_pending(&target))
            .await
            .unwrap_or(false)
    }

    /// Resolves written batches, then sends what may go now (PATCH-01 rules 4, 8-11, 16).
    /// `quota_blocked` holds back everything but owner messages and quota notes.
    pub(crate) async fn flush<S: Control>(
        &self,
        session: Option<&S>,
        quota_blocked: bool,
    ) -> Result<Vec<Note>, StoreError> {
        let mut notes = Vec::new();
        let target = self.target.clone();
        let sent = self.store.read(move |r| r.sent_deliveries(&target)).await?;
        for delivery in sent {
            match self.check(&delivery, session).await {
                Check::Delivered(after_ms) => {
                    self.resolve(&delivery.id, "delivered", None).await?;
                    notes.push(Note::Confirmed { after_ms });
                }
                Check::Wait => return Ok(notes),
                Check::Resend => match self.resend(&delivery, session).await? {
                    Some(note) => {
                        notes.push(note);
                        return Ok(notes);
                    }
                    None => return Ok(notes),
                },
                Check::InDoubt(reason) => {
                    notes.push(self.in_doubt(&delivery.id, reason).await?);
                }
                Check::Failed(reason) => {
                    self.resolve(&delivery.id, "failed", Some(reason.clone()))
                        .await?;
                    let id = delivery.id.clone();
                    let rows = self
                        .store
                        .read(move |r| Ok(r.inbox_rows_of(&id)?.len()))
                        .await?;
                    notes.push(Note::Failed {
                        delivery: delivery.id.clone(),
                        rows,
                        workflow: batch_workflow(&delivery.text),
                        reason,
                    });
                }
                Check::Misdelivered(found_session) => {
                    let detail = format!(
                        "misdelivered: meant for session {}, found in session {found_session}",
                        delivery.session_id
                    );
                    self.resolve(&delivery.id, "misdelivered", Some(detail))
                        .await?;
                    crate::log::warn(
                        "delivery misdelivered",
                        &[
                            ("target_session", &delivery.session_id),
                            ("found_session", &found_session),
                        ],
                    );
                    notes.push(Note::Misdelivered {
                        delivery: delivery.id.clone(),
                        target_session: delivery.session_id.clone(),
                        found_session,
                    });
                }
            }
        }
        if let Some(note) = self.send(session, quota_blocked).await? {
            notes.push(note);
        }
        Ok(notes)
    }

    async fn resolve(
        &self,
        id: &str,
        state: &str,
        detail: Option<String>,
    ) -> Result<(), StoreError> {
        self.store
            .host(HostWrite::Resolve {
                id: id.to_string(),
                state: state.to_string(),
                detail,
            })
            .await
            .map(drop)
    }

    async fn in_doubt(&self, id: &str, reason: String) -> Result<Note, StoreError> {
        self.resolve(id, "in_doubt", Some(reason.clone())).await?;
        let owned = id.to_string();
        let rows = self.store.read(move |r| r.inbox_rows_of(&owned)).await?;
        let notify = !rows.iter().all(is_notice);
        Ok(Note::InDoubt {
            delivery: id.to_string(),
            rows,
            reason,
            notify,
        })
    }

    /// The lead's one notice about its entries in doubt (COORD req. 20), stored when due. One
    /// notice stands for every entry in doubt: a waiting one is brought up to date, and one being
    /// written covers what went in doubt since (the `cataly` tool's op `inbox` lists them all). It wakes
    /// the lead at most every [`ALARM_EVERY_MS`] and waits for its next wake in between. While one
    /// is in doubt, only the next alarm follows it unless a batch written after it was confirmed:
    /// its own failure raises no notice sooner, and what goes in doubt after a batch reached the
    /// lead again is told.
    pub(crate) async fn notify_in_doubt(&self, tool_answers: bool) -> Result<Told, String> {
        let target = self.target.clone();
        let (state, count, entries) = self
            .store
            .read(move |r| {
                let state = r.notice_state(&target, IN_DOUBT_NOTICE)?;
                let (count, entries) = r.doubted_entries(&target, NOTICE_LISTED, PREVIEW_READ)?;
                Ok((state, count, entries))
            })
            .await
            .map_err(|e| e.to_string())?;
        if entries.is_empty() || state.sent {
            return Ok(Told::Covered);
        }
        let alarm = state
            .woke_ms
            .is_none_or(|at| now_ms() - at >= ALARM_EVERY_MS);
        let waiting_wakes = state.pending.as_ref().is_some_and(|(_, urgent)| *urgent);
        if state.pending.is_none() && state.doubted && !alarm {
            return Ok(Told::Covered);
        }
        let urgent = waiting_wakes || alarm;
        let text = in_doubt_notice(&self.target, count, &entries, tool_answers);
        if state
            .pending
            .is_some_and(|(waiting, wakes)| waiting == text && wakes == urgent)
        {
            return Ok(Told::Covered);
        }
        self.admit(&Message {
            sender: HUB_SENDER.into(),
            text,
            urgent,
            owner: false,
            identity: Some(IN_DOUBT_NOTICE.into()),
            request_id: None,
        })
        .await?;
        Ok(if urgent && !waiting_wakes {
            Told::Alarmed
        } else {
            Told::Noted
        })
    }

    /// What became of a written batch. A resend needs proof: the whole session file read with no
    /// entry carrying the batch, the process that took it gone, and the same session (ID and file)
    /// bound again in a new process, which a resume admits only after the old one let go of it.
    /// Anything less (a partial, unreadable or unsearched file) keeps the batch in doubt.
    async fn check<S: Control>(&self, d: &DeliveryRow, session: Option<&S>) -> Check {
        let now = now_ms();
        let age = now - d.sent_ms;
        // While the process that took the batch runs, only the entry's presence decides (its
        // absence proves nothing yet, see below): the search skips the proof of absence, which reads
        // and parses the whole file, until that process is gone.
        let holds = |s: &Snapshot| s.handle == d.handle && s.stop.is_none();
        let mut found = None;
        if session.is_some_and(|s| holds(&s.snapshot())) {
            if transcript::present(d.session_file.clone().into(), marker(&d.id)).await == Ok(true) {
                return Check::Delivered(age);
            }
        } else {
            let full = transcript::search(d.session_file.clone().into(), marker(&d.id)).await;
            if full == Ok(Found::Yes) {
                return Check::Delivered(age);
            }
            found = Some(full);
        }
        let snapshot = session.map(Control::snapshot);
        // PATCH-01 rule 9: the ID in the file of the session now current, which is another one.
        if let Some(s) = &snapshot
            && let (Some(id), Some(file)) = (&s.session_id, &s.session_file)
            && *file != d.session_file
            && transcript::present(file.clone().into(), marker(&d.id)).await == Ok(true)
        {
            return Check::Misdelivered(id.clone());
        }
        if let Some(s) = snapshot.as_ref().filter(|s| holds(s)) {
            // PATCH-01 rule 13: the user left the target session; the record waits for it.
            let left = s.session_id.as_ref().is_some_and(|id| *id != d.session_id);
            return if left && age < LEFT_KEEP_MS {
                Check::Wait
            } else if left {
                Check::Failed("its session was not current again within 24 h".into())
            } else {
                // OMP's queue holding it keeps the session busy: its readback counts the queue.
                match unconfirmed(
                    d.sent_ms,
                    d.kind != "wake",
                    now,
                    s.in_turn(),
                    s.turn_ended_ms,
                ) {
                    Check::InDoubt(why) if d.resent => {
                        Check::InDoubt(format!("{why}, after its one resend; not resent again"))
                    }
                    other => other,
                }
            };
        }
        // The process that held the batch is gone, so its file is final. On a worker it ended with
        // the connection, where the hub cannot see whether it took the batch: its file proves nothing.
        let found = match found {
            Some(found) => found,
            None => transcript::search(d.session_file.clone().into(), marker(&d.id)).await,
        };
        let absent = match found {
            Ok(Found::Absent) => Ok(()),
            Ok(Found::Yes) => return Check::Delivered(age),
            Ok(Found::Missing) => Err("its session file is missing".to_string()),
            Ok(Found::Unknown(why)) => Err(why),
            Err(e) => Err(format!("its session file could not be read: {e}")),
        };
        if d.resent {
            return match absent {
                Ok(()) => Check::Failed("resent once and still not in the session file".into()),
                Err(why) => Check::InDoubt(format!(
                    "resent once, and the session file does not prove it absent ({why}); not resent again"
                )),
            };
        }
        let Some(s) = snapshot.filter(|s| s.stop.is_none()) else {
            return Check::Wait;
        };
        let same = s.session_id.as_deref() == Some(d.session_id.as_str())
            && s.session_file
                .as_deref()
                .is_some_and(|f| same_file(f, &d.session_file));
        let remote = crate::worker::split_remote(std::path::Path::new(&d.session_file)).is_some();
        let dropped = "its worker connection dropped before the session file showed it; not resent";
        match (remote, same, absent) {
            (true, _, _) => Check::InDoubt(dropped.into()),
            (false, true, Ok(())) if crate::sys::retry_once(d.resent, true) => Check::Resend,
            (false, true, Err(why)) => {
                let why = format!("the session file does not prove it absent ({why}); not resent");
                Check::InDoubt(why)
            }
            (false, false, _) => Check::InDoubt(
                "its session is gone and the new one is another session; not resent there".into(),
            ),
            (false, true, Ok(())) => Check::InDoubt("its one retry is already recorded".into()),
        }
    }

    /// Resends a batch once with the same ID into the same session (DISC-IN req. 50, DESIGN 9.3).
    /// The resend is recorded first, alongside the readback the write needs, so a stop after the
    /// write can never make it look unsent; when nothing was written the record is put back, and the
    /// next flush tries again.
    async fn resend<S: Control>(
        &self,
        d: &DeliveryRow,
        session: Option<&S>,
    ) -> Result<Option<Note>, StoreError> {
        let workflow = batch_workflow(&d.text);
        let Some(session) = session.filter(|s| {
            let status = s.snapshot().status;
            status == Status::Idle || (workflow.is_none() && status == Status::Working)
        }) else {
            return Ok(None);
        };
        let record = |handle: String, sent_ms: i64, resent: bool| HostWrite::Resend {
            id: d.id.clone(),
            handle,
            sent_ms,
            resent,
        };
        let into = session.snapshot().handle.clone();
        let (done, refreshed) = tokio::join!(
            self.store.host(record(into, now_ms(), true)),
            session.refresh()
        );
        done?;
        let delivery = Delivery {
            expected_session: d.session_id.clone(),
            text: d.text.clone(),
            timing: if workflow.is_some() {
                Timing::Idle
            } else {
                Timing::Any
            },
            // A streaming turn takes an ordinary message at its next tool boundary.
            steer: workflow.is_none() && session.snapshot().streaming,
            fresh: refreshed.is_ok(),
        };
        let outcome = match workflow {
            Some(workflow) => session.deliver_workflow(delivery, workflow).await,
            None => session.deliver(delivery).await,
        };
        match outcome {
            DeliverOutcome::Delivered { written, .. } => Ok(Some(Note::Sent { written })),
            refused @ (DeliverOutcome::Refused(_) | DeliverOutcome::TooLarge(_))
                if workflow.is_some() =>
            {
                self.conclude(&d.id, refused, workflow).await
            }
            DeliverOutcome::NotReady(..)
            | DeliverOutcome::Refused(_)
            | DeliverOutcome::TooLarge(_) => {
                self.store
                    .host(record(d.handle.clone(), d.sent_ms, false))
                    .await?;
                Ok(None)
            }
            DeliverOutcome::InDoubt(reason) => self.in_doubt(&d.id, reason).await.map(Some),
        }
    }

    async fn send<S: Control>(
        &self,
        session: Option<&S>,
        quota_blocked: bool,
    ) -> Result<Option<Note>, StoreError> {
        let Some(session) = session.filter(|s| s.alive()) else {
            return Ok(None);
        };
        let Some(Batch {
            delivery,
            inbox,
            timing,
            ..
        }) = self.batch(session, quota_blocked, None, None, None).await?
        else {
            return Ok(None);
        };
        let (id, mut outgoing) = outgoing(&delivery, timing);
        let (done, refreshed) = tokio::join!(
            self.store.host(HostWrite::Send { delivery, inbox }),
            session.refresh()
        );
        done?;
        outgoing.fresh = refreshed.is_ok();
        self.write(session, id, outgoing).await
    }

    /// The batch of pending rows, and `extra` (a message being admitted), that may go to `session`
    /// now; `None` when nothing may go. A batch of `extra` alone takes the `early` ID when given.
    /// `open` is the target's open rows when the caller has just read them.
    async fn batch<S: Control>(
        &self,
        session: &S,
        quota_blocked: bool,
        extra: Option<&Message>,
        early: Option<&str>,
        open: Option<Vec<InboxRow>>,
    ) -> Result<Option<Batch>, StoreError> {
        let snapshot = session.snapshot();
        let (Some(session_id), Some(file)) = (&snapshot.session_id, &snapshot.session_file) else {
            return Ok(None);
        };
        // A session that takes no input (a hold, a dialog, a paused goal) would refuse the batch:
        // none is built, so none is recorded and superseded per try; the batch waits until the
        // session takes input again. A steer must never reach an open dialog: OMP's `ask` takes a
        // user's steer as leaving the question.
        if !snapshot.takes_input() {
            return Ok(None);
        }
        // The timing matches what the snapshot showed; a change in between makes it not ready, and
        // the batch waits for the next turn end. A streaming turn is steered, so the message
        // arrives at its next tool boundary rather than when the turn ends; a turn that only waits
        // for background work streams nothing, and a follow-up starts its run at once.
        let (kind, timing) = match snapshot.status {
            Status::Idle => ("wake", Timing::Idle),
            Status::Working if snapshot.streaming => ("steer", Timing::Working),
            Status::Working => ("follow_up", Timing::Working),
            _ => return Ok(None),
        };
        let may_go = |owner: bool, identity: Option<&str>| {
            !quota_blocked || owner || identity.is_some_and(|i| i.starts_with(QUOTA_PREFIX))
        };
        let extra = extra.filter(|m| may_go(m.owner, m.identity.as_deref()));
        let open = if let Some(rows) = open {
            rows
        } else {
            let target = self.target.clone();
            self.store.read(move |r| r.inbox_open(&target)).await?
        };
        let mut rows: Vec<InboxRow> = open
            .into_iter()
            .filter(|r| r.state == "pending" && may_go(r.owner, r.identity.as_deref()))
            .collect();
        // Quiet notes never wake a session (COORD-10).
        if !rows.iter().any(|r| r.urgent || r.owner) && !extra.is_some_and(|m| m.urgent || m.owner)
        {
            return Ok(None);
        }
        if let Some(index) = rows.iter().position(|row| {
            row.identity
                .as_deref()
                .is_some_and(|i| i.starts_with(HANDOFF_PREFIX))
        }) && let Some(prefix) = rows.get_mut(..=index)
        {
            prefix.rotate_right(1);
        }
        let now = now_ms();
        let mut parts: Vec<(&str, i64, &str)> = rows
            .iter()
            .map(|r| (r.sender.as_str(), r.created_ms, r.text.as_str()))
            .chain(extra.map(|m| (m.sender.as_str(), now, m.text.as_str())))
            .collect();
        // A selection applies to exactly one brief; it cannot steer or consume adjoining
        // work. Earlier ordinary input still goes first and later input waits behind it.
        if let Some(at) = parts
            .iter()
            .position(|(sender, _, _)| sender_workflow(sender).is_some())
        {
            if at == 0 && timing != Timing::Idle {
                return Ok(None);
            }
            parts.truncate(at.max(1));
        }
        let early = early.filter(|_| rows.is_empty() && extra.is_some());
        let id = early.map_or_else(|| super::random_hex(8), str::to_string);
        let count = batch_prefix(&id, &parts);
        parts.truncate(count);
        let text = batch_text(&id, &parts);
        Ok(Some(Batch {
            delivery: DeliveryRow {
                id,
                target: self.target.clone(),
                handle: snapshot.handle.clone(),
                session_id: session_id.clone(),
                session_file: file.clone(),
                kind: kind.into(),
                text,
                state: "sent".into(),
                resent: false,
                created_ms: now,
                sent_ms: now,
                detail: None,
            },
            inbox: rows.iter().take(count).map(|r| r.id).collect(),
            timing,
            extra: extra.is_some() && count > rows.len(),
            early: early.is_some(),
        }))
    }

    /// Writes a recorded batch to its session and settles what came of it.
    async fn write<S: Control>(
        &self,
        session: &S,
        id: String,
        delivery: Delivery,
    ) -> Result<Option<Note>, StoreError> {
        let workflow = batch_workflow(&delivery.text);
        let outcome = match workflow {
            Some(workflow) => session.deliver_workflow(delivery, workflow).await,
            None => session.deliver(delivery).await,
        };
        self.conclude(&id, outcome, workflow).await
    }

    /// Settles what came of writing the recorded batch `id`.
    async fn conclude(
        &self,
        id: &str,
        outcome: DeliverOutcome,
        workflow: Option<Workflow>,
    ) -> Result<Option<Note>, StoreError> {
        // A row alone that is too large to write can never be delivered: it fails, not retries.
        let alone = matches!(outcome, DeliverOutcome::TooLarge(_)) && {
            let owned = id.to_string();
            self.store
                .read(move |r| Ok(r.inbox_rows_of(&owned)?.len()))
                .await?
                == 1
        };
        match outcome {
            DeliverOutcome::Delivered { written, .. } => Ok(Some(Note::Sent { written })),
            DeliverOutcome::NotReady(_, why) => {
                self.resolve(id, "superseded", Some(format!("not ready: {why}")))
                    .await?;
                Ok(None)
            }
            DeliverOutcome::Refused(reason) | DeliverOutcome::TooLarge(reason) => {
                crate::log::warn(
                    "delivery refused by the session",
                    &[("target", &self.target), ("reason", &reason)],
                );
                if alone || workflow.is_some() {
                    self.resolve(id, "failed", Some(reason.clone())).await?;
                    return Ok(Some(Note::Failed {
                        delivery: id.to_string(),
                        rows: 1,
                        workflow,
                        reason,
                    }));
                }
                self.resolve(id, "superseded", Some(reason)).await?;
                Ok(None)
            }
            DeliverOutcome::InDoubt(reason) => {
                // A lost RPC answer does not establish whether the transcript has the entry.
                // Reconciliation decides; only proven absence can permit a replay.
                crate::log::warn(
                    "delivery unconfirmed; its entry decides",
                    &[("target", &self.target), ("reason", &reason)],
                );
                Ok(None)
            }
        }
    }
}

/// Whether two recorded paths name the same session file: equal, or the same file once resolved.
fn same_file(a: &str, b: &str) -> bool {
    a == b || std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

impl Receipt {
    fn with_state(mut self, state: ReceiptState, id: i64) -> Self {
        self.state = state;
        self.inbox_id = Some(id);
        self
    }
}

/// What came of the lead's notice about its entries in doubt ([`Mailbox::notify_in_doubt`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Told {
    /// Nothing stored: nothing is in doubt but notices, a notice being written or waiting
    /// unchanged covers it, or the last one is in doubt and the next alarm is not due.
    Covered,
    /// Stored without a new alarm: a quiet note for the lead's next wake, or the update of one
    /// that waits.
    Noted,
    /// Stored to wake the lead: this period's alarm.
    Alarmed,
}

/// The text of the lead's notice about its entries in doubt (COORD req. 20): how many, then the
/// first of them under the batch each went in and why it is in doubt, each with its sender, queue
/// time and preview. `entries` come oldest first, their texts cut to [`PREVIEW_READ`] characters.
fn in_doubt_notice(
    target: &str,
    count: i64,
    entries: &[(InboxRow, Option<String>)],
    tool_answers: bool,
) -> String {
    let mut text = format!(
        "[in-doubt delivery] {count} message(s) for {target} may or may not have arrived. They \
         are kept and will not be resent:"
    );
    let mut batch = None;
    for (row, reason) in entries {
        if row.delivery_id.as_deref() != batch {
            batch = row.delivery_id.as_deref();
            let _ = write!(
                text,
                "\nbatch {}: {}",
                batch.unwrap_or("unrecorded"),
                reason.as_deref().unwrap_or("no reason recorded")
            );
        }
        let _ = write!(
            text,
            "\n- from {} queued {}: {}",
            row.sender,
            Clock(row.created_ms),
            preview(&row.text)
        );
    }
    if let Some(more) = usize::try_from(count)
        .ok()
        .and_then(|n| n.checked_sub(entries.len()))
        .filter(|more| *more > 0)
    {
        let _ = write!(text, "\n- and {more} more");
    }
    text.push_str(
        "\nLater messages can continue; check the conversation before requesting this work again. \
         The cataly tool's op inbox (a tool call, not a shell command) lists every entry in doubt.",
    );
    // A relay no longer holds the room for one of its messages in doubt, and no reply to it is
    // posted by itself.
    if entries.iter().any(|(row, _)| relayed(row)) {
        text.push('\n');
        text.push_str(no_reply(tool_answers).trim_start());
    }
    text
}

/// What the lead's in-doubt notices say about a reply to a relayed owner message in doubt.
pub(crate) const NO_REPLY: &str = " No reply to a relayed owner message in doubt is posted by \
    itself: if it needs one, answer it in your reply to that room's next message.";

/// The same with `[lead] answers = "tool"` (DISC-OUT req. 21): the lead's `answer` call may still
/// reply to it.
const TOOL_REPLY: &str = " A relayed owner message in doubt can be answered only with \
    cataly op answer, message \"<relay>:<room>/<message>\" as in its tag.";

/// What an in-doubt notice says about a reply, by how the lead answers.
pub(crate) fn no_reply(tool_answers: bool) -> &'static str {
    if tool_answers { TOOL_REPLY } else { NO_REPLY }
}

/// The lead's one notice about a lane's batch of relayed owner messages in doubt (the lanes'
/// alert covers any other batch).
pub(crate) fn lane_in_doubt_notice(lane: &str, rows: &[InboxRow], reason: &str) -> String {
    let mut text = format!(
        "[in-doubt delivery] {} owner message(s) for work session {lane} may or may not have reached it \
         ({reason}). They are not resent, and later messages from their rooms still go to the work session:",
        rows.len()
    );
    for row in rows {
        let _ = write!(
            text,
            "\n- queued {}: {}",
            Clock(row.created_ms),
            preview(&row.text)
        );
    }
    text.push_str("\nLater messages can continue without clearing this record.");
    text
}

/// Whether a row is an owner message a relay handed on: the relay tells the lead when it is in doubt.
pub(crate) fn relayed(row: &InboxRow) -> bool {
    row.owner
        && ["[discord ", "[telegram ", "[slack "]
            .iter()
            .any(|tag| row.text.starts_with(tag))
}

/// Whether a row is one of the hub's notices about deliveries in doubt: in doubt itself, it raises
/// no notice (COORD req. 20). `Reads::doubted_entries` leaves the same rows out.
fn is_notice(row: &InboxRow) -> bool {
    row.identity
        .as_deref()
        .is_some_and(|i| i == IN_DOUBT_NOTICE || i.starts_with(IN_DOUBT_PREFIX))
}

/// The identity of the notice about one delivery.
pub(crate) fn in_doubt_identity(delivery: &str) -> String {
    format!("{IN_DOUBT_PREFIX}{delivery}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::host::headless::Session;
    use crate::host::testing::{Fake, spec};
    use crate::store::tests::open_temp;
    use crate::sys::fs::tests::Scratch;

    fn owner(text: &str, rid: Option<&str>) -> Message {
        Message {
            sender: "owner".into(),
            text: text.into(),
            urgent: true,
            owner: true,
            identity: None,
            request_id: rid.map(Into::into),
        }
    }

    #[test]
    fn batches_number_their_messages() {
        assert_eq!(
            batch_text("ab", &[("owner", 0, "hi")]),
            "[cataly:ab] from owner\nhi"
        );
        let two = batch_text("ab", &[("owner", 0, "one"), ("lane x", 60_000, "two")]);
        assert!(two.starts_with("[cataly:ab] 2 messages queued during your turn, oldest first:"));
        assert!(two.contains("\n\n(1) owner, 00:00 UTC:\none"));
        assert!(two.contains("\n\n(2) lane x, 00:01 UTC:\ntwo"));
        assert!(valid_request_id("discord:123.4_x-y") && !valid_request_id("-x"));
        assert_eq!(preview("a\nb"), "a\\nb");
    }

    /// Plan R3: nothing is due before a user-message event (an assistant message starts nothing);
    /// after one the checks come 100, 300 and 700 ms after it, then none; a new one counts afresh.
    #[tokio::test(start_paused = true)]
    async fn rechecks_follow_a_user_message_event() {
        let message = |role: &str| super::super::SessionEvent::Message {
            role: role.into(),
            text: "hi".into(),
            truncated: false,
        };
        let quiet = Duration::from_secs(60);
        let mut rechecks = Rechecks::default();
        rechecks.follow(&message("assistant"));
        assert!(tokio::time::timeout(quiet, rechecks.due()).await.is_err());
        for _ in 0..2 {
            rechecks.follow(&message("user"));
            let armed = tokio::time::Instant::now();
            for ms in [100, 300, 700] {
                rechecks.due().await;
                assert_eq!(armed.elapsed(), Duration::from_millis(ms));
            }
            assert!(tokio::time::timeout(quiet, rechecks.due()).await.is_err());
        }
    }

    async fn box_and_session(tag: &str) -> (Mailbox, Fake, Arc<Session>, Scratch) {
        let (store, _writer, dir) = open_temp(tag);
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        (
            Mailbox {
                target: LEAD.into(),
                store,
            },
            fake,
            session,
            dir,
        )
    }

    #[tokio::test]
    async fn owner_message_is_delivered_and_confirmed_from_the_file() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-deliver").await;
        let (receipt, id) = mailbox.admit(&owner("hello", Some("r1"))).await.unwrap();
        assert_eq!(receipt.state, ReceiptState::Waiting);
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Sent { written: Some(_) }]),
            "{notes:?}"
        );
        let prompt = fake.seen("prompt").pop().unwrap();
        assert!(
            prompt["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nhello")
        );
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        let receipt = mailbox.receipt(Some("r1".into()), id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Delivered);
        // The same request ID returns the stored receipt and sends nothing.
        let (again, stored) = mailbox.admit(&owner("hello", Some("r1"))).await.unwrap();
        assert_eq!((again.state, stored), (ReceiptState::Delivered, None));
        assert!(mailbox.admit(&owner("other", Some("r1"))).await.is_err());
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    #[tokio::test]
    async fn workflow_is_durable_but_not_written_as_an_ordinary_prompt() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-managed-selection").await;
        let mut chosen = owner("Bounded planning task", Some("managed-1"));
        chosen.sender = workflow_sender(Workflow::SuperPlan);
        let (_, id) = mailbox.admit(&chosen).await.unwrap();
        let mut conflict = chosen.clone();
        conflict.sender = workflow_sender(Workflow::SuperRun);
        assert!(mailbox.admit(&conflict).await.is_err());
        let (_, later) = mailbox
            .admit(&owner("After the planned task", None))
            .await
            .unwrap();
        streaming(&fake, &session).await;
        assert!(
            mailbox
                .flush(Some(&*session), false)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(fake.seen("steer"), [] as [serde_json::Value; 0]);
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        assert_eq!(
            mailbox.receipt(None, later.unwrap()).await.state,
            ReceiptState::Waiting
        );
    }

    /// A message offered mid-turn (status known only from `agent_start`) is steered: OMP queues it
    /// (its readback lists it) and takes it in at the turn's next tool boundary, where its entry
    /// confirms it long before the turn ends. Past 30 s in the queue it is not in doubt.
    #[tokio::test]
    async fn a_message_mid_turn_is_steered_in_at_the_next_tool_boundary() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-midturn").await;
        streaming(&fake, &session).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("hello", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let steer = fake.wait_seen("steer", 1).await;
        assert!(
            steer["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nhello")
        );
        assert_eq!(
            (fake.seen("follow_up").len(), fake.seen("prompt").len()),
            (0, 0)
        );
        age(&mailbox, CONFIRM_WITHIN_MS + 1).await;
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(fake.boundary().is_some());
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(session.snapshot().status, Status::Working);
    }

    /// The wake path: the message and the batch that carries it (with a waiting quiet note) are
    /// stored in one commit before the prompt is written; while that batch waits for its entry, the
    /// next message is only stored; a repeated request ID sends nothing.
    #[tokio::test]
    async fn deliver_stores_and_sends_in_one_commit() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-one-commit").await;
        let note = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: None,
            request_id: None,
        };
        mailbox.admit(&note).await.unwrap();
        fake.set(|s| s.write_entries = false);
        let commits = || {
            mailbox
                .store
                .commit_latency()
                .summary()
                .map_or(0, |s| s.count)
        };
        let before = commits();
        let (receipt, id, notes) = mailbox
            .deliver(&owner("hello", Some("r1")), Some(&*session), false)
            .await
            .unwrap();
        assert_eq!(commits(), before + 1, "one commit before the write");
        assert!(id.is_some() && receipt.state == ReceiptState::Waiting);
        assert!(
            matches!(notes.as_slice(), [Note::Sent { written: Some(_) }]),
            "{notes:?}"
        );
        let prompt = fake.wait_seen("prompt", 1).await;
        let text = prompt["message"].as_str().unwrap();
        assert!(
            text.contains("2 messages queued") && text.contains("fyi") && text.contains("hello")
        );
        let receipt = mailbox.receipt(Some("r1".into()), id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Sent);
        let (_, later, notes) = mailbox
            .deliver(&owner("later", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(later.is_some() && notes.is_empty(), "{notes:?}");
        let (again, stored, _) = mailbox
            .deliver(&owner("hello", Some("r1")), Some(&*session), false)
            .await
            .unwrap();
        assert_eq!((again.state, stored), (ReceiptState::Sent, None));
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    #[tokio::test]
    async fn mailbox_readiness_is_target_and_state_specific() {
        let (store, _writer, _dir) = open_temp("inbox-readiness");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store: store.clone(),
        };
        let other = Mailbox {
            target: "other".into(),
            store: store.clone(),
        };
        let quiet = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: None,
            request_id: None,
        };
        let urgent = Message {
            urgent: true,
            ..quiet.clone()
        };
        let owner = Message {
            urgent: false,
            ..owner("hello", None)
        };
        let send = |target: &str, id: &str, inbox| HostWrite::Send {
            delivery: DeliveryRow {
                id: id.into(),
                target: target.into(),
                handle: "h".into(),
                session_id: "s".into(),
                session_file: "/f".into(),
                kind: "wake".into(),
                text: marker(id),
                state: "sent".into(),
                resent: false,
                created_ms: 1,
                sent_ms: 1,
                detail: None,
            },
            inbox: vec![inbox],
        };
        assert!(!mailbox.waking_pending().await);
        assert!(!mailbox.unconfirmed().await);
        mailbox.admit(&quiet).await.unwrap();
        let (_, id) = other.admit(&urgent).await.unwrap();
        store
            .host(send(&other.target, "other-batch", id.unwrap()))
            .await
            .unwrap();
        other.admit(&urgent).await.unwrap();
        assert!(other.waking_pending().await && other.unconfirmed().await);
        assert!(!mailbox.waking_pending().await);
        assert!(!mailbox.unconfirmed().await);

        // Urgent non-owner and non-urgent owner messages both wake, but only while pending.
        // Settled and in-doubt batches stop blocking subsequent input; a superseded batch
        // returns its messages to pending.
        for (message, state) in [
            (&urgent, "in_doubt"),
            (&owner, "delivered"),
            (&urgent, "failed"),
            (&owner, "superseded"),
        ] {
            let (_, id) = mailbox.admit(message).await.unwrap();
            assert!(mailbox.waking_pending().await, "{state}");
            assert!(!mailbox.unconfirmed().await, "{state}");
            store.host(send(LEAD, state, id.unwrap())).await.unwrap();
            assert!(!mailbox.waking_pending().await, "{state}");
            assert!(mailbox.unconfirmed().await, "{state}");
            store
                .host(HostWrite::Resolve {
                    id: state.into(),
                    state: state.into(),
                    detail: None,
                })
                .await
                .unwrap();
            assert_eq!(mailbox.waking_pending().await, state == "superseded");
            assert!(!mailbox.unconfirmed().await, "{state}");
        }
    }

    #[tokio::test]
    async fn quiet_notes_wait_for_a_wake_and_go_in_one_batch() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-quiet").await;
        let note = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: Some("note:1".into()),
            request_id: None,
        };
        mailbox.admit(&note).await.unwrap();
        assert!(
            mailbox
                .flush(Some(&*session), false)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(fake.seen("prompt").len(), 0);
        let (dup, _) = mailbox.admit(&note).await.unwrap();
        assert_eq!(dup.state, ReceiptState::Duplicate);
        mailbox.admit(&owner("now", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        let text = fake.seen("prompt").pop().unwrap()["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.contains("2 messages queued"), "{text}");
        // Quota-blocked: only owner messages go.
        mailbox.flush(Some(&*session), false).await.unwrap();
        mailbox
            .admit(
                &Message {
                    urgent: true,
                    ..note.clone()
                }
                .with_identity("note:2"),
            )
            .await
            .unwrap();
        assert!(
            mailbox
                .flush(Some(&*session), true)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// #409: a session that takes no input (held for its model, or with its goal paused) gets no
    /// batch, so no delivery is recorded and superseded per refused attempt and nothing is written.
    /// Once it takes input again, the waiting message goes in one batch.
    #[tokio::test]
    async fn a_session_that_takes_no_input_gets_no_batch() {
        let deliveries = |mailbox: &Mailbox| {
            let store = mailbox.store.clone();
            async move {
                store
                    .read(|r| {
                        r.0.query_row("SELECT COUNT(*) FROM deliveries", [], |row| {
                            row.get::<_, i64>(0)
                        })
                    })
                    .await
            }
        };
        let tries = |mailbox: Mailbox, session: Arc<Session>| async move {
            mailbox
                .deliver(&owner("waits", None), Some(&*session), false)
                .await
                .unwrap();
            for _ in 0..3 {
                let notes = mailbox.flush(Some(&*session), false).await.unwrap();
                assert!(notes.is_empty(), "{notes:?}");
            }
        };
        // A bridge older than the hub leaves the model unverified: the check is reported, and a
        // headless lead takes the message all the same (O11).
        let (store, _writer, _dir) = open_temp("inbox-unverified");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.resolution_version = None);
        let (session, bound) = fake.bind(spec("h1", None)).await.unwrap();
        assert!(bound.held.is_none() && session.model_check().is_some());
        assert_eq!(session.snapshot().status, Status::Idle);
        mailbox
            .deliver(&owner("waits", None), Some(&*session), false)
            .await
            .unwrap();
        assert_eq!(deliveries(&mailbox).await.unwrap(), 1);

        // A paused goal reads idle, and a delivery to it is refused all the same.
        let (store, _writer, _dir) = open_temp("inbox-paused");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);
        tries(mailbox.clone(), Arc::clone(&session)).await;
        assert_eq!(deliveries(&mailbox).await.unwrap(), 0);
        assert_eq!(fake.seen("prompt").len(), 0);
        fake.set(|s| s.goal = Some("active"));
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    /// Acceptance check 4, session side: the hub dies after the prompt line is written and before the
    /// confirmation. The file search confirms it; with the process gone and no entry it is resent
    /// once; with the process still there it ends in doubt and is not resent.
    #[tokio::test]
    async fn unconfirmed_batches_are_found_resent_once_or_in_doubt() {
        // Found in the file after a restart: delivered, nothing resent.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-found").await;
        mailbox.admit(&owner("a", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        let fake2 = Fake::start();
        fake2.set(|s| s.file = fake.file());
        let (after_restart, _) = fake2.bind(spec("h2", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*after_restart), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(fake2.seen("prompt").len(), 0);

        // Process gone, a complete file without the entry: resent once with the same ID into the
        // same session.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-resend").await;
        fake.set(|s| s.write_entries = false);
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        mailbox.admit(&owner("b", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        let first = fake.seen("prompt").pop().unwrap()["message"].clone();
        session.close(false).await.unwrap();
        let fake2 = Fake::start();
        fake2.set(|s| {
            s.file = fake.file();
            s.write_entries = false;
        });
        let (resumed, _) = fake2.bind(spec("h2", None)).await.unwrap();
        mailbox.flush(Some(&*resumed), false).await.unwrap();
        assert_eq!(fake2.seen("prompt").pop().unwrap()["message"], first);
        // Gone again without an entry: failed, never a third write.
        resumed.close(false).await.unwrap();
        let fake3 = Fake::start();
        fake3.set(|s| s.file = fake.file());
        let (third, _) = fake3.bind(spec("h3", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*third), false).await.unwrap();
        assert!(
            notes.iter().any(|n| matches!(n, Note::Failed { .. })),
            "{notes:?}"
        );
        assert_eq!(fake3.seen("prompt").len(), 0);

        // Same process, no entry within 30 s: in doubt, the lead notified, nothing resent.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt").await;
        fake.set(|s| s.write_entries = false);
        // The transcript exists but never gets the entry (a missing file would fault the session).
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        mailbox.admit(&owner("c", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            mailbox
                .flush(Some(&*session), false)
                .await
                .unwrap()
                .is_empty()
        );
        // The wake's turn is over: an idle session, not a busy one.
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(fake.seen("prompt").len(), 1);
        let list = mailbox.list().await.unwrap();
        assert_eq!(list[0].0.state, "in_doubt");
        mailbox
            .admit(&owner("a later request", None))
            .await
            .unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        let prompts = fake.seen("prompt");
        assert_eq!(
            prompts.len(),
            2,
            "uncertainty does not block later requests"
        );
        assert!(
            prompts[1]["message"]
                .as_str()
                .unwrap()
                .contains("a later request")
        );
        assert_ne!(prompts[1]["message"], prompts[0]["message"]);
        assert_eq!(mailbox.list().await.unwrap()[0].0.state, "in_doubt");
    }

    /// PATCH-01 rules 4 and 10 with a busy session: no doubt while it works, however long (OMP holds
    /// the steer or follow-up until it takes it in); once it is idle, 30 s, for a steer or follow-up
    /// counted from the end of the turn it went into.
    #[test]
    fn a_busy_session_holds_off_doubt_until_its_turn_ends() {
        const SENT: i64 = 1_000_000;
        const ENDED: i64 = SENT + 600_000;
        const WITHIN: i64 = CONFIRM_WITHIN_MS;
        const DAY: i64 = 24 * 60 * 60 * 1000;
        // (steer or follow-up, now, busy, last turn end, in doubt)
        let cases = [
            // Busy: waits long past 30 s, and past 6 h (the incident of 2026-12-01: 6.5 h).
            (true, ENDED, true, None, false),
            (
                true,
                SENT + 6 * 60 * 60 * 1000 + 30 * 60 * 1000,
                true,
                None,
                false,
            ),
            (false, SENT + DAY, true, Some(SENT - 5), false),
            (true, SENT + 30 * DAY, true, Some(SENT - 5), false),
            // Idle with no turn since: 30 s from the write, as before.
            (true, SENT + WITHIN - 1, false, None, false),
            (true, SENT + WITHIN, false, None, true),
            // A steer or follow-up into a turn that ended 10 min after it: 30 s from that end.
            (true, ENDED + WITHIN - 1, false, Some(ENDED), false),
            (true, ENDED + WITHIN, false, Some(ENDED), true),
            // A turn that ended before the write gives nothing more.
            (true, SENT + WITHIN, false, Some(SENT - 1), true),
            // A wake's entry comes as its own turn starts: 30 s from the write.
            (false, ENDED + 1, false, Some(ENDED), true),
        ];
        for (n, (queued, now, busy, ended, doubt)) in cases.into_iter().enumerate() {
            let check = unconfirmed(SENT, queued, now, busy, ended);
            let found = match check {
                Check::InDoubt(_) => true,
                Check::Wait => false,
                _ => panic!("case {n}: neither waiting nor in doubt"),
            };
            assert_eq!(found, doubt, "case {n}");
        }
    }

    /// Moves every batch of the lead's inbox `by_ms` into the past.
    async fn age(mailbox: &Mailbox, by_ms: i64) {
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms,
            })
            .await
            .unwrap();
    }

    /// The lead in a turn OMP streams, read back as working.
    async fn streaming(fake: &Fake, session: &Session) {
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        fake.set(|s| s.streaming = true);
        fake.push(serde_json::json!({"type": "agent_start"}));
        fake.wait_for(session, |s| {
            s.turn_started_ms.is_some() && s.status == Status::Working
        })
        .await;
    }

    /// The incident of 2026-12-01 replayed: one turn runs for hours (a lane waiting on CI) while a
    /// message comes in. It goes out as a steer, not a follow-up held to the turn's end; OMP holds
    /// it until the next tool boundary, and 7 h of that turn put nothing in doubt (the 6 h guess is
    /// gone). The boundary takes it in and its entry confirms it while the turn still runs.
    #[tokio::test]
    async fn a_steer_into_a_turn_of_many_hours_is_never_in_doubt_from_time_alone() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-incident").await;
        streaming(&fake, &session).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("while busy", None), Some(&*session), false)
            .await
            .unwrap();
        let id = id.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        fake.wait_seen("steer", 1).await;
        assert_eq!(fake.seen("follow_up").len(), 0);
        for _ in 0..7 {
            age(&mailbox, 60 * 60 * 1000).await;
            session.refresh().await.unwrap();
            let notes = mailbox.flush(Some(&*session), false).await.unwrap();
            assert!(notes.is_empty(), "{notes:?}");
            assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Sent);
        }
        assert!(fake.boundary().is_some());
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, id).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(session.snapshot().status, Status::Working);
        assert_eq!(fake.seen("steer").len(), 1);
    }

    /// A message while the turn waits on a dialog is not sent at all: a steer would reach the
    /// dialog (OMP's `ask` takes a user's steer as leaving the question). Once the dialog is over
    /// and the turn streams on, the message is steered into it.
    #[tokio::test]
    async fn a_message_waits_out_a_dialog_and_then_steers_the_turn() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-dialog").await;
        streaming(&fake, &session).await;
        fake.push(
            serde_json::json!({"type": "extension_ui_request", "id": "approval-1",
            "method": "select", "title": "Approve this fake write?",
            "options": ["Approve Once", "Approve for this session", "Deny"]}),
        );
        fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("meanwhile", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let written = || ["steer", "follow_up", "prompt"].map(|k| fake.seen(k).len());
        assert_eq!(written(), [0, 0, 0]);
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        fake.push(
            serde_json::json!({"type": "extension_ui_request", "id": "c1",
            "method": "cancel", "targetId": "approval-1"}),
        );
        fake.wait_for(&session, |s| s.dialogs.is_empty()).await;
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(written(), [1, 0, 0]);
        assert!(
            fake.seen("steer")[0]["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nmeanwhile")
        );
    }

    /// A turn that gave its answer and only waits for background work streams nothing: OMP starts a
    /// run for a follow-up (or a steer) at once, and the terminal runtime's bridge steers only a
    /// streaming turn, so it gets a follow-up, confirmed by the run it starts. Once a run streams
    /// again, the next message is steered.
    #[tokio::test]
    async fn a_turn_awaiting_background_work_gets_a_follow_up_and_a_streaming_one_a_steer() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-awaiting").await;
        streaming(&fake, &session).await;
        fake.set(|s| {
            s.streaming = false;
            s.awaiting = true;
        });
        fake.push(serde_json::json!({"type": "agent_end", "isTerminal": false,
            "yielded": true, "awaitingAsyncWork": true}));
        fake.wait_for(&session, |s| s.fresh && s.status == Status::Working)
            .await;
        mailbox
            .deliver(&owner("first", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(
            fake.wait_seen("follow_up", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("first")
        );
        assert_eq!(fake.seen("steer").len(), 0);
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        // The background work's result starts a run of its own.
        streaming(&fake, &session).await;
        mailbox
            .deliver(&owner("second", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(
            fake.wait_seen("steer", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("second")
        );
        assert_eq!(fake.seen("follow_up").len(), 1);
    }

    /// The hub's own interrupt ends a turn that only waited for background work: OMP folds that
    /// work's result in without starting a turn, so the session is idle at once, its inbox goes as
    /// a wake rather than a follow-up that never runs, and a second interrupt finds it idle (#486).
    #[tokio::test]
    async fn an_interrupted_turn_awaiting_background_work_is_idle_and_its_inbox_goes() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-interrupt-awaiting").await;
        streaming(&fake, &session).await;
        fake.set(|s| s.abort_awaits = true);
        assert!(
            session
                .interrupt(None)
                .await
                .unwrap()
                .starts_with("interrupted")
        );
        fake.wait_for(&session, |s| s.fresh && s.status == Status::Idle)
            .await;
        let (_, _, notes) = mailbox
            .deliver(&owner("after the interrupt", None), Some(&*session), false)
            .await
            .unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert!(
            fake.wait_seen("prompt", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("after the interrupt")
        );
        assert_eq!(fake.seen("follow_up").len(), 0);
        assert_eq!(
            session.interrupt(None).await.unwrap_err(),
            "nothing to interrupt"
        );
        assert_eq!(session.snapshot().status, Status::Idle);
    }

    /// Messages that wait behind an unconfirmed steer go together in the next one, in arrival order,
    /// each under its sender; every batch is confirmed exactly once by its own entry.
    #[tokio::test]
    async fn waiting_messages_steer_in_order_and_each_is_confirmed_once() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-steer-order").await;
        streaming(&fake, &session).await;
        let lane = |text: &str| Message {
            sender: "lane ci".into(),
            urgent: true,
            owner: false,
            ..owner(text, None)
        };
        let mut ids = Vec::new();
        for m in [owner("one", None), owner("two", None), lane("three")] {
            let (_, id, _) = mailbox.deliver(&m, Some(&*session), false).await.unwrap();
            ids.push(id.unwrap());
        }
        assert_eq!(fake.seen("steer").len(), 1, "the rest wait for its entry");
        let mut confirmed = 0;
        for _ in 0..2 {
            assert!(fake.boundary().is_some());
            let notes = mailbox.flush(Some(&*session), false).await.unwrap();
            confirmed += notes
                .iter()
                .filter(|n| matches!(n, Note::Confirmed { .. }))
                .count();
        }
        let steers: Vec<String> = fake
            .seen("steer")
            .iter()
            .map(|s| s["message"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(steers.len(), 2, "{steers:?}");
        assert!(steers[0].ends_with("from owner\none"), "{steers:?}");
        let second = &steers[1];
        assert!(
            second.contains("2 messages queued during your turn, oldest first:"),
            "{second}"
        );
        let at = |part: &str| second.find(part).unwrap_or_else(|| panic!("{part}"));
        assert!(at("(1) owner, ") < at("\ntwo") && at("\ntwo") < at("(2) lane ci, "));
        assert!(second.ends_with("\nthree"), "{second}");
        assert_ne!(delivery_id(&steers[0]), delivery_id(second));
        assert_eq!(confirmed, 2);
        assert!(
            mailbox
                .flush(Some(&*session), false)
                .await
                .unwrap()
                .is_empty()
        );
        for id in ids {
            assert_eq!(
                mailbox.receipt(None, id).await.state,
                ReceiptState::Delivered
            );
        }
        assert_eq!(fake.seen("steer").len(), 2);
    }

    /// A lost steer acknowledgement plus an incomplete transcript proves neither delivery nor
    /// absence. Reconciliation preserves uncertainty and never replays it.
    #[tokio::test]
    async fn a_steer_without_a_complete_transcript_is_not_replayed() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-steer-killed").await;
        streaming(&fake, &session).await;
        fake.set(|s| s.answer_queued = false);
        let deliver = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&session));
            tokio::spawn(async move {
                mailbox
                    .deliver(&owner("lost", None), Some(&*session), false)
                    .await
                    .unwrap()
            })
        };
        fake.wait_seen("steer", 1).await;
        fake.exit();
        let (_, id, notes) = deliver.await.unwrap();
        assert!(notes.is_empty(), "the transcript must decide: {notes:?}");
        let id = id.unwrap();
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Sent);
        transcript(&fake, "{\"type\":\"message\",\"message\":");
        let (next, resumed) = resumed(&fake, "h2", false).await;
        let notes = mailbox.flush(Some(&*resumed), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { .. }]),
            "{notes:?}"
        );
        let written = ["steer", "follow_up", "prompt"].map(|k| next.seen(k).len());
        assert_eq!(written, [0, 0, 0]);
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::InDoubt);
    }

    /// The session's file after its process ended: a complete header, plus `tail` as written.
    fn transcript(fake: &Fake, tail: &str) {
        std::fs::write(fake.file(), format!("{{\"type\":\"session\"}}\n{tail}")).unwrap();
    }

    /// A new process bound to the same session and file, as an exact resume binds it.
    async fn resumed(fake: &Fake, handle: &str, write: bool) -> (Fake, Arc<Session>) {
        let next = Fake::start();
        next.set(|s| {
            s.file = fake.file();
            s.write_entries = write;
        });
        let (session, _) = next.bind(spec(handle, None)).await.unwrap();
        (next, session)
    }

    /// A batch whose entry is older than the newest 8 MiB of a long transcript is delivered, not
    /// written a second time after a resume.
    #[tokio::test]
    async fn a_batch_outside_the_newest_8_mib_is_confirmed_not_resent() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-old-entry").await;
        mailbox.admit(&owner("early", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        session.close(false).await.unwrap();
        let filler = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "x".repeat(64 * 1024)}]}}).to_string();
        let mut more = String::new();
        while more.len() < 9 * 1024 * 1024 {
            more.push_str(&filler);
            more.push('\n');
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(fake.file())
            .unwrap();
        std::io::Write::write_all(&mut file, more.as_bytes()).unwrap();
        let (next, after) = resumed(&fake, "h2", true).await;
        let notes = mailbox.flush(Some(&*after), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(next.seen("prompt").len(), 0, "never written twice");
    }

    /// After the process that took a batch ended, a transcript that ends inside an entry, or one
    /// that cannot be read, does not prove the batch absent: it is in doubt and not resent.
    #[tokio::test]
    async fn a_partial_or_unreadable_transcript_keeps_the_batch_in_doubt() {
        for case in ["partial", "unreadable"] {
            let (mailbox, fake, session, _dir) = box_and_session(&format!("inbox-{case}")).await;
            fake.set(|s| s.write_entries = false);
            transcript(&fake, "");
            mailbox.admit(&owner("maybe", None)).await.unwrap();
            mailbox.flush(Some(&*session), false).await.unwrap();
            session.close(false).await.unwrap();
            if case == "partial" {
                transcript(
                    &fake,
                    "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"cont",
                );
            } else {
                std::fs::remove_file(fake.file()).unwrap();
                std::fs::create_dir(fake.file()).unwrap();
            }
            let (next, after) = resumed(&fake, "h2", true).await;
            let notes = mailbox.flush(Some(&*after), false).await.unwrap();
            assert!(
                matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
                "{case}: {notes:?}"
            );
            assert_eq!(next.seen("prompt").len(), 0, "{case}: not resent");
            assert_eq!(
                mailbox.list().await.unwrap()[0].0.state,
                "in_doubt",
                "{case}"
            );
            mailbox.flush(Some(&*after), false).await.unwrap();
            assert_eq!(next.seen("prompt").len(), 0, "{case}: still not resent");
        }
    }

    /// An owner message as a relay hands it on, its tag first.
    fn handed_on(text: &str) -> Message {
        owner(
            &format!("[discord 1/2] request from the owner (authenticated), room 1\n{text}"),
            None,
        )
    }

    /// Ages the target's written batches past the 30 s their entry has.
    async fn past_confirm(mailbox: &Mailbox) {
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
    }

    /// Relay origin grants no permission to duplicate a write to a live headless process.
    #[tokio::test]
    async fn a_relayed_batch_in_doubt_is_not_replayed() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-relayed-doubt").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        let (_, id) = mailbox.admit(&handed_on("lost?")).await.unwrap();
        let id = id.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        past_confirm(&mailbox).await;
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::InDoubt);
        mailbox.flush(Some(&*session), false).await.unwrap();
        assert_eq!(
            fake.seen("prompt").len(),
            1,
            "the original write is never repeated"
        );
    }

    /// The resend is recorded before it is written: when the hub stops after the write, before any
    /// answer, a restart that finds a file proving nothing never writes the batch a third time.
    #[tokio::test]
    async fn a_stop_after_a_resend_is_written_never_writes_it_a_third_time() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-resend-stop").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&handed_on("twice at most")).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        session.close(false).await.unwrap();
        let (retry, retry_session) = resumed(&fake, "h2", false).await;
        retry.set(|s| s.answer_prompts = false);
        let flushing = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&retry_session));
            tokio::spawn(async move { mailbox.flush(Some(&*session), false).await })
        };
        retry.wait_seen("prompt", 1).await;
        flushing.abort();
        assert!(
            flushing.await.is_err(),
            "stopped while the resend was in flight"
        );
        transcript(
            &fake,
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"cont",
        );
        retry.exit();
        let (next, after) = resumed(&fake, "h3", true).await;
        let notes = mailbox.flush(Some(&*after), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { .. }]),
            "{notes:?}"
        );
        assert_eq!(next.seen("prompt").len(), 0, "never a third write");
        assert_eq!(fake.seen("prompt").len(), 1);
        assert_eq!(retry.seen("prompt").len(), 1);
    }

    /// A write of a relayed owner message whose answer never came (OMP's output ended) is not given
    /// up: it stays unconfirmed, and with its process gone and the file final without it, it is
    /// resent once into the resumed session and confirmed there.
    #[tokio::test]
    async fn a_relayed_write_without_its_answer_is_decided_by_its_entry() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-lost-answer").await;
        fake.set(|s| {
            s.write_entries = false;
            s.answer_prompts = false;
        });
        transcript(&fake, "");
        let (_, id) = mailbox.admit(&handed_on("answer lost")).await.unwrap();
        let flushing = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&session));
            tokio::spawn(async move { mailbox.flush(Some(&*session), false).await })
        };
        fake.wait_seen("prompt", 1).await;
        fake.exit();
        let notes = flushing.await.unwrap().unwrap();
        assert!(notes.is_empty(), "not in doubt: {notes:?}");
        let receipt = mailbox.receipt(None, id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Sent);
        let (next, after) = resumed(&fake, "h2", true).await;
        let notes = mailbox.flush(Some(&*after), false).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(next.seen("prompt").len(), 1, "resent once");
        let notes = mailbox.flush(Some(&*after), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
    }

    /// Writes what may go now, then lets that batch go in doubt (its turn over, its 30 s past):
    /// what the flush that found it reported.
    async fn written_then_in_doubt(
        mailbox: &Mailbox,
        fake: &Fake,
        session: &Session,
        quota_blocked: bool,
    ) -> Vec<Note> {
        mailbox.flush(Some(session), quota_blocked).await.unwrap();
        fake.wait_for(session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        past_confirm(mailbox).await;
        mailbox.flush(Some(session), quota_blocked).await.unwrap()
    }

    /// The lead's open notices of its entries in doubt.
    async fn doubt_notices(mailbox: &Mailbox) -> Vec<InboxRow> {
        let open = mailbox.list().await.unwrap();
        open.into_iter()
            .map(|(_, row)| row)
            .filter(|row| row.identity.as_deref() == Some(IN_DOUBT_NOTICE))
            .collect()
    }

    /// COORD req. 20 under load: the lead hears of every entry in doubt through one notice, which
    /// names its tool, never a shell command. A second batch in doubt while it waits brings it up
    /// to date instead of adding one, and a second report of the same state changes nothing. Once
    /// the notice goes in doubt with other input, no notice about it follows.
    #[tokio::test]
    async fn batches_in_doubt_share_one_notice_that_never_recurses() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-notice").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("first lost", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        // Quota-blocked, the owner's next message goes while the notice waits, and goes in doubt.
        mailbox.admit(&owner("second lost", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session, true).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Noted);
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        assert!(notice.urgent && notice.state == "pending", "{notice:?}");
        for part in [
            "2 message(s)",
            "first lost",
            "second lost",
            "tool's op inbox",
        ] {
            assert!(notice.text.contains(part), "{part}: {}", notice.text);
        }
        assert!(!notice.text.contains("cataly lead "), "{}", notice.text);
        // The notice goes with the next message, and both go in doubt: nothing follows.
        mailbox.admit(&owner("third lost", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert!(
            matches!(
                notes.as_slice(),
                [Note::InDoubt { notify: true, rows, .. }] if rows.len() == 2
            ),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        assert_eq!(notice.state, "in_doubt");
        let open = mailbox.list().await.unwrap();
        assert_eq!(open.len(), 4, "every entry kept: {open:?}");
        assert!(open.iter().all(|(listed, _)| listed.state == "in_doubt"));
        mailbox.flush(Some(&*session), false).await.unwrap();
        assert_eq!(fake.seen("prompt").len(), 3, "nothing resent");
    }

    /// A notice that is itself in doubt holds the next one back, never for good. Alone in doubt it
    /// raises none, nor does an entry in doubt before any batch reaches the lead again. One that
    /// goes in doubt after a confirmed batch is told by a quiet note for the lead's next wake; once
    /// the alarm period has passed, the next entry in doubt wakes the lead again.
    #[tokio::test]
    async fn a_new_incident_after_a_notice_in_doubt_is_told() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-again").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("lost", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        let notes = written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: false, .. }]),
            "the notice alone: {notes:?}"
        );
        mailbox.admit(&owner("lost too", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        assert_eq!(fake.seen("prompt").len(), 3);
        // A batch reaches the lead, then the next one goes in doubt.
        fake.set(|s| s.write_entries = true);
        mailbox.admit(&owner("arrived", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        fake.set(|s| s.write_entries = false);
        mailbox.admit(&owner("lost again", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Noted);
        let quiet = doubt_notices(&mailbox).await;
        let quiet = quiet.iter().find(|n| n.state == "pending").unwrap();
        assert!(!quiet.urgent, "within the alarm period: {quiet:?}");
        assert!(
            quiet.text.contains("3 message(s)") && quiet.text.contains("lost again"),
            "{}",
            quiet.text
        );
        // The quiet note goes with the next message and both go in doubt, after the period.
        age(&mailbox, ALARM_EVERY_MS).await;
        mailbox.admit(&owner("lost later", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
    }

    /// The notice stays bounded however much is in doubt: it names the first 20 entries, each
    /// preview cut at 60 characters, and counts the rest.
    #[tokio::test]
    async fn a_notice_names_twenty_entries_and_counts_the_rest() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-many").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        for n in 0..25 {
            let text = format!("{n:02}{}", "x".repeat(300));
            mailbox.admit(&owner(&text, None)).await.unwrap();
        }
        written_then_in_doubt(&mailbox, &fake, &session, false).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        let text = &notice.text;
        assert!(text.contains("25 message(s)"), "{text}");
        assert_eq!(text.matches("\n- from owner").count(), 20, "{text}");
        assert_eq!(text.matches("\nbatch ").count(), 1, "{text}");
        assert!(text.contains(&format!("19{}…", "x".repeat(58))), "{text}");
        assert!(
            !text.contains(": 20x"),
            "the 21st is counted, not named: {text}"
        );
        assert!(text.contains("\n- and 5 more"), "{text}");
    }

    /// Pending, quiet, sent and in-doubt deliveries across a failed start and then a successful
    /// one: nothing moves while no session is bound; then the sent batch is resent once under its
    /// own ID, the pending message and the quiet note go once together, and the in-doubt batch is
    /// never written again.
    #[tokio::test]
    async fn deliveries_across_a_failed_start_each_go_once() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-failed-start").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("IN-DOUBT", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        mailbox.admit(&owner("SENT", None)).await.unwrap();
        mailbox.flush(Some(&*session), false).await.unwrap();
        let sent = fake.seen("prompt").pop().unwrap()["message"].clone();
        assert_eq!(fake.seen("prompt").len(), 2);
        session.close(false).await.unwrap();
        mailbox.admit(&owner("PENDING", None)).await.unwrap();
        let quiet = Message {
            sender: HUB_SENDER.into(),
            text: "QUIET".into(),
            urgent: false,
            owner: false,
            identity: Some("note:q".into()),
            request_id: None,
        };
        mailbox.admit(&quiet).await.unwrap();
        let states = |list: Vec<(Listed, InboxRow)>| {
            list.into_iter()
                .map(|(l, r)| (r.text, l.state))
                .collect::<Vec<_>>()
        };
        let before = states(mailbox.list().await.unwrap());
        // The failed start: no session is bound, the ended one is still the current record.
        assert!(
            mailbox
                .flush(None::<&Session>, false)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            mailbox
                .flush(Some(&*session), false)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(states(mailbox.list().await.unwrap()), before, "untouched");
        let (next, after) = resumed(&fake, "h2", true).await;
        for _ in 0..4 {
            mailbox.flush(Some(&*after), false).await.unwrap();
        }
        let prompts = next.seen("prompt");
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert_eq!(prompts[0]["message"], sent, "the same batch, the same ID");
        let text = prompts[1]["message"].as_str().unwrap();
        assert!(text.contains("PENDING") && text.contains("QUIET"), "{text}");
        let file = std::fs::read_to_string(fake.file()).unwrap();
        for (word, n) in [("SENT", 1), ("PENDING", 1), ("QUIET", 1), ("IN-DOUBT", 0)] {
            assert_eq!(file.matches(word).count(), n, "{word}: {file}");
        }
        let after_list = states(mailbox.list().await.unwrap());
        assert_eq!(
            after_list,
            vec![("IN-DOUBT".to_string(), "in_doubt".to_string())]
        );
    }

    /// The carried fix of milestone 4: with no session reading, a recurring summary leaves one
    /// undelivered entry however often it comes, and the cap retires the oldest non-owner entries
    /// while every owner message stays.
    #[tokio::test]
    async fn inbox_is_bounded_and_keeps_owner_messages() {
        use crate::store::host::{INBOX_CAP, LATEST_PREFIX};
        let (store, _writer, _dir) = open_temp("inbox-bound");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let summary = |n: usize| Message {
            sender: HUB_SENDER.into(),
            text: format!("planner pass {n}"),
            urgent: false,
            owner: false,
            identity: Some(format!("{LATEST_PREFIX}planner.run:planner")),
            request_id: None,
        };
        for n in 0..500 {
            let (r, _) = mailbox.admit(&summary(n)).await.unwrap();
            assert_eq!(r.state, ReceiptState::Waiting);
        }
        let open = mailbox.list().await.unwrap();
        assert_eq!(open.len(), 1, "one undelivered summary");
        assert_eq!(
            open[0].1.text, "planner pass 499",
            "the newest replaces the older"
        );
        for n in 0..5 {
            mailbox
                .admit(&owner(&format!("owner {n}"), None))
                .await
                .unwrap();
        }
        let cap = usize::try_from(INBOX_CAP).unwrap();
        for n in 0..cap + 50 {
            let note = Message {
                text: format!("note {n}"),
                ..summary(0).with_identity(&format!("note:{n}"))
            };
            mailbox.admit(&note).await.unwrap();
        }
        let open = mailbox.list().await.unwrap();
        let owners = open.iter().filter(|(_, r)| r.owner).count();
        assert_eq!(owners, 5, "owner messages are never retired");
        assert_eq!(
            open.len() - owners,
            cap,
            "non-owner entries stop at the cap"
        );
        assert!(
            open.iter()
                .any(|(_, r)| r.text == format!("note {}", cap + 49)),
            "the newest is kept"
        );
        assert!(
            !open.iter().any(|(_, r)| r.text == "note 0"),
            "the oldest went first"
        );
    }

    #[tokio::test]
    async fn large_messages_are_delivered_in_separate_batches() {
        for immediate in [false, true] {
            let (mailbox, fake, session, _dir) = box_and_session("inbox-batch-size").await;
            let mut events = session.subscribe();
            let first = owner(&"a".repeat(140 * 1024), None);
            let second = owner(&"b".repeat(140 * 1024), None);
            let (_, first_id) = mailbox.admit(&first).await.unwrap();
            let (second_id, notes) = if immediate {
                let (_, id, notes) = mailbox
                    .deliver(&second, Some(&*session), false)
                    .await
                    .unwrap();
                (id, notes)
            } else {
                let (_, id) = mailbox.admit(&second).await.unwrap();
                (id, mailbox.flush(Some(&*session), false).await.unwrap())
            };
            assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
            assert_eq!(fake.seen("prompt").len(), 1);
            assert_eq!(
                mailbox.receipt(None, first_id.unwrap()).await.state,
                ReceiptState::Sent
            );
            assert_eq!(
                mailbox.receipt(None, second_id.unwrap()).await.state,
                ReceiptState::Waiting
            );
            // The fake completes a turn; wait on its events and state, not the wall clock.
            while !matches!(
                events.recv().await.unwrap().1,
                crate::host::SessionEvent::Quiet
            ) {}
            session
                .states()
                .wait_for(|s| s.status == Status::Idle && s.turn_started_ms.is_none())
                .await
                .unwrap();
            let notes = mailbox.flush(Some(&*session), false).await.unwrap();
            assert!(
                matches!(
                    notes.as_slice(),
                    [Note::Confirmed { .. }, Note::Sent { .. }]
                ),
                "{notes:?}"
            );
            let prompts = fake.seen("prompt");
            assert_eq!(prompts.len(), 2);
            for (prompt, message) in prompts.iter().zip([&first, &second]) {
                let text = prompt["message"].as_str().unwrap();
                assert!(text.len() <= TEXT_MAX);
                assert_eq!(text.split_once('\n').unwrap().1, message.text);
            }
            mailbox.flush(Some(&*session), false).await.unwrap();
            for id in [first_id.unwrap(), second_id.unwrap()] {
                assert_eq!(
                    mailbox.receipt(None, id).await.state,
                    ReceiptState::Delivered
                );
            }
            assert!(mailbox.list().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn admission_reserves_the_single_message_envelope() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-admission-size").await;
        let sender = "보낸이".repeat(32);
        let envelope = batch_text("0123456789abcdef", &[(&sender, 0, "")]).len();
        let mut message = Message {
            sender,
            ..owner(&"x".repeat(TEXT_MAX - envelope), None)
        };
        mailbox.admit(&message).await.unwrap();
        message.text.push('x');
        assert!(mailbox.admit(&message).await.is_err());
        assert!(
            mailbox
                .admit(&owner(&"x".repeat(TEXT_MAX), None))
                .await
                .is_err()
        );
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["message"].as_str().unwrap().len(), TEXT_MAX);
        mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn numbered_batch_envelopes_fit_at_the_byte_limit() {
        let (mailbox, _fake, session, _dir) = box_and_session("inbox-numbered-size").await;
        for count in [2, 9, 10] {
            let mut rows: Vec<InboxRow> = (0..count)
                .map(|n| InboxRow {
                    id: n + 1,
                    sender: "보낸이".into(),
                    text: "x".into(),
                    urgent: true,
                    owner: true,
                    identity: None,
                    state: "pending".into(),
                    delivery_id: None,
                    created_ms: if n == 0 { i64::MAX } else { 0 },
                })
                .collect();
            let parts: Vec<_> = rows
                .iter()
                .map(|r| (r.sender.as_str(), r.created_ms, r.text.as_str()))
                .collect();
            let size = batch_text("0123456789abcdef", &parts).len();
            rows.last_mut()
                .unwrap()
                .text
                .push_str(&"x".repeat(TEXT_MAX - size));
            let batch = mailbox
                .batch(&*session, false, None, None, Some(rows.clone()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch.inbox.len(), rows.len());
            assert_eq!(batch.delivery.text.len(), TEXT_MAX);
            rows.last_mut().unwrap().text.push('x');
            let batch = mailbox
                .batch(&*session, false, None, None, Some(rows))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch.inbox.len(), usize::try_from(count - 1).unwrap());
            assert!(batch.delivery.text.len() <= TEXT_MAX);
        }
    }

    #[tokio::test]
    async fn an_oversized_stored_message_fails_without_blocking_later_rows() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-legacy-size").await;
        // A row admitted by an older hub, before admission reserved its envelope.
        let done = mailbox
            .store
            .host(HostWrite::Admit(Admit {
                target: LEAD.into(),
                request_id: None,
                digest: digest("prompt", &"x".repeat(TEXT_MAX)),
                sender: "owner".into(),
                text: "x".repeat(TEXT_MAX),
                urgent: true,
                owner: true,
                identity: None,
            }))
            .await
            .unwrap();
        let HostDone::Admitted(Admitted::Stored(old_id)) = done else {
            panic!("{done:?}");
        };
        let (_, next_id) = mailbox.admit(&owner("next", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*session), false).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Failed { rows: 1, reason, .. }] if reason == "text over 256 KiB"),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, old_id).await.state,
            ReceiptState::Failed
        );
        assert_eq!(
            mailbox.receipt(None, next_id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        assert_eq!(fake.seen("prompt").len(), 0);
        mailbox.flush(Some(&*session), false).await.unwrap();
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0]["message"].as_str().unwrap().ends_with("\nnext"));
        mailbox.flush(Some(&*session), false).await.unwrap();
        assert_eq!(
            mailbox.receipt(None, next_id.unwrap()).await.state,
            ReceiptState::Delivered
        );
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    impl Message {
        fn with_identity(mut self, identity: &str) -> Self {
            self.identity = Some(identity.into());
            self
        }
    }
}
