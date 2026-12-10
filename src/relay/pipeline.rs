//! The shared relay pipeline (DESIGN 5.1): after a relay's owner gate has queued a message durably,
//! this hands it to the lead through the lead's inbox (owner messages, `owner: true`, the relay
//! message ID as request ID), adds the seen mark in parallel (DESIGN 12.2 C9), records the owed
//! reply, finishes the queue item in one transaction once the session file confirms the hand-off
//! (DISC-IN req. 49), gives up a hand-off still in doubt after the inbox's one resend while the room
//! goes on (the lead hears of it once), holds the room when the hand-off failed and tells the owner
//! (DESIGN 9.3), and posts the lead's final answer as a linked reply in parts from a durable outbox
//! (DISC-OUT req. 20-29, DESIGN 12.2 A16). Answers and later turns have credential-shaped strings
//! masked before splitting and storage, so retries use the same safe parts (OPC req. 66).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::{Notify, RwLock, watch};

use super::context::{self, Context};
use super::intake::{AnswerLatency, LeadAnswer, Shared};
use super::stop::{self, Aim, Refusal};
use super::superkit::Command;
use super::{Inbound, PartOutcome, Relay};
use crate::config::{Config, Language};
use crate::host::inbox::{self, Message, Receipt, ReceiptState};
use crate::host::lead::{Events, Lead};
use crate::host::{Runtime, SessionEvent, Snapshot, Status};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::lanes::MadeThread;
use crate::log;
use crate::omp::transcript::{self, Reply};
use crate::store::Store;
use crate::store::lead::SuperkitSource;
use crate::store::relay::{
    Arrived, HandoffRow, OWED_WINDOW_MS, OwedReply, PartRow, QueueKey, QueueRow,
    RESTART_RESULT_SUFFIX, RelayDone, RelayWrite, STOP_TARGET, SUPERKIT_TARGET, done_mark,
};
use crate::sys::latency::Latency;
use crate::sys::{now_ms, secrets};

/// Delivered text over this size goes to a private file (DISC-IN req. 45).
const SPILL_BYTES: usize = 64 * 1024;
/// The owed reply keeps this much of the request (DISC-OUT req. 32).
const OWED_UNITS: usize = 500;
/// Lookups of an answer room that may fail per request before its answer stays in the request's
/// room (DISC-OUT req. 25).
const LOOKUP_TRIES: usize = 3;

pub(super) fn superkit_notice(command: Command, language: Language) -> &'static str {
    let english = language == Language::English;
    match command {
        Command::Set(enabled) => crate::omp::superkit::setting_reply(language, enabled),
        Command::Help if english => "Usage: /superkit on|off",
        Command::Help => "사용법: /superkit on|off",
        Command::OwnerOnly if english => "Only the owner can change Superkit.",
        Command::OwnerOnly => "소유자만 Superkit 설정을 변경할 수 있습니다.",
        Command::OutsideWatch if english => "Use /superkit in a watched Discord room.",
        Command::OutsideWatch => "감시 중인 Discord 채널에서 /superkit을 사용하세요.",
    }
}

/// Where a hand-off stands after a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Finished: confirmed in the session file, or still in doubt after its one resend and given up.
    Done,
    /// In the lead's inbox or written; not confirmed yet.
    Waiting,
    /// Failed or conflicting: the room is held.
    Held(String),
    /// Not handed yet and to be tried again next round; later messages of its room wait behind it.
    Deferred,
}

/// An owner message for the arrival queue, live or found by a catch-up read.
pub(crate) struct Arrival {
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) seq: i64,
    pub(crate) parent: Option<String>,
    pub(crate) raw: String,
}

/// A message by room and message ID.
type Key = (String, String);

/// A live message not handed off yet.
enum Live {
    /// Its arrival commit runs and may not queue it: a round that finds the message queued
    /// meanwhile waits for the commit instead of handing it off as not read live.
    Committing(Instant),
    /// Its queue item, which goes to the round while its arrival commits (decision 15).
    Early(Instant, QueueRow),
    /// Queued by its arrival: its hand-off takes the read time.
    Queued(Instant),
}

/// A message whose live arrival still commits: its hand-off waits for the commit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Committing;

/// Live messages not handed off yet, with the time each frame or poll response was read, for the
/// wake latency. No entry outlives its message: its hand-off takes it, an arrival that did not
/// queue the message or was cancelled before its commit told drops it, and a round drops a queued
/// one whose queue item left without a hand-off.
#[derive(Default)]
struct LiveMessages(HashMap<Key, Live>);

impl LiveMessages {
    /// A live read starts its arrival. `false` when the message has an entry already (an earlier
    /// read of it), which stays as it is.
    fn begin(&mut self, key: Key, at: Instant) -> bool {
        match self.0.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(Live::Committing(at));
                true
            }
        }
    }

    /// Decision 15: the arrival's queue item goes to the round before its commit.
    fn early(&mut self, key: &Key, row: QueueRow) {
        if let Some(live) = self.0.get_mut(key)
            && let Live::Committing(at) = *live
        {
            *live = Live::Early(at, row);
        }
    }

    /// The arrival committed: queued by it, the hand-off takes the read time; otherwise (or when
    /// the store failed) the entry goes. A round that took its early item already left none.
    fn settle(&mut self, key: &Key, queued: bool) {
        let at = match self.0.get(key) {
            Some(Live::Committing(at) | Live::Early(at, _)) if queued => *at,
            Some(Live::Committing(_) | Live::Early(..)) => {
                self.0.remove(key);
                return;
            }
            Some(Live::Queued(_)) | None => return,
        };
        self.0.insert(key.clone(), Live::Queued(at));
    }

    /// The arrival was cancelled before its commit told: its entry goes, unless the round still
    /// takes its early item.
    fn abandon(&mut self, key: &Key) {
        if matches!(self.0.get(key), Some(Live::Committing(_))) {
            self.0.remove(key);
        }
    }

    /// The hand-off takes the read time: `None` when the message was not read live in this run.
    fn take(&mut self, key: &Key) -> Result<Option<Instant>, Committing> {
        match self.0.get(key) {
            None => Ok(None),
            Some(Live::Committing(_)) => Err(Committing),
            Some(Live::Early(..) | Live::Queued(_)) => {
                Ok(self.0.remove(key).map(|live| match live {
                    Live::Committing(at) | Live::Early(at, _) | Live::Queued(at) => at,
                }))
            }
        }
    }

    /// The messages queued by their arrival now: each is in a queue read after this, unless it
    /// left the queue since.
    fn queued(&self) -> Vec<Key> {
        self.0
            .iter()
            .filter(|(_, live)| matches!(live, Live::Queued(_)))
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Drops the entries of `queued` (taken before `queue` was read) whose message is not in
    /// `queue`: it left without a hand-off (dropped out of scope, a reset).
    fn prune(&mut self, queued: &[Key], queue: &[QueueKey]) {
        for key in queued {
            if !queue.iter().any(|q| q.room == key.0 && q.message == key.1) {
                self.0.remove(key);
            }
        }
    }

    /// The early queue items not in `queue` yet (decision 15).
    fn early_rows(&self, queue: &[QueueKey]) -> Vec<QueueRow> {
        self.0
            .values()
            .filter_map(|live| match live {
                Live::Early(_, row) => Some(row),
                Live::Committing(_) | Live::Queued(_) => None,
            })
            .filter(|row| {
                !queue
                    .iter()
                    .any(|q| q.room == row.room && q.message == row.message)
            })
            .cloned()
            .collect()
    }
}

/// One message of a round: its place in the stored queue, or an early queue item (decision 15).
enum RoundItem {
    Stored(QueueKey),
    Early(QueueRow),
}

impl RoundItem {
    fn room(&self) -> &str {
        match self {
            Self::Stored(key) => &key.room,
            Self::Early(row) => &row.room,
        }
    }

    fn seq(&self) -> i64 {
        match self {
            Self::Stored(key) => key.seq,
            Self::Early(row) => row.seq,
        }
    }
}

/// Drops a live read's entry when its arrival is cancelled before its commit told.
struct Arriving<'a> {
    live: &'a Mutex<LiveMessages>,
    key: Option<Key>,
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.live
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .abandon(&key);
        }
    }
}

/// Where one answer goes (DISC-OUT req. 25).
#[derive(Debug, Clone, Default)]
struct Target {
    /// The room bound to the request that takes the whole answer ([`Relay::answer_room`]); `None`
    /// for the linked reply in the request's room.
    room: Option<String>,
    /// The rest moved to the request's room from this room after a part was out there: the next
    /// part posted in the request's room is the reply to the request, after a note pointing back
    /// here ([`Relay::moved_note`]).
    moved_from: Option<String>,
    /// The note for `moved_from` was tried (once per delivery, whatever came of it).
    noted: bool,
}

/// The answer room of one request, shared by typing and posting: a found room (or none) is kept,
/// a failed one is tried again, [`LOOKUP_TRIES`] lookups in all.
type Lookup = Arc<tokio::sync::Mutex<LookupState>>;

#[derive(Debug, Default)]
struct LookupState {
    /// A lookup answered (or the lookups ran out): `room` is kept for the request.
    settled: bool,
    /// The answer room found; `None` keeps the answer in the request's room.
    room: Option<String>,
    /// Lookups that failed so far.
    failed: usize,
    /// The last call found the work session that makes the answer's thread still being opened
    /// ([`Core::made_room`]).
    waiting: bool,
}

/// Following the later turns of the newest answered request (DISC-OUT req. 21): the transcript is
/// read again only when it or the request changed.
#[derive(Debug, Default)]
struct LaterTurns {
    /// The request, session file, its length and whether the session was idle at the last read.
    read: Option<(String, PathBuf, u64, bool)>,
    /// The request whose turns ended (an input followed), so it is not read for them again.
    ended: Option<String>,
    /// The later turn last refused by the outgoing checks, logged once.
    refused: Option<(String, usize)>,
}

/// The pipeline of one relay: the posting of an answer's parts, which calls the relay itself, and
/// everything else in [`Core`].
pub(crate) struct Pipeline<R: Relay, T: Runtime> {
    pub(crate) relay: Arc<R>,
    pub(crate) core: Arc<Core<T>>,
}

/// The part of a relay's pipeline that does not depend on the relay's type: the relay's facts are
/// values here and its calls go through [`super::AnyRelay`], so this is built once for every relay.
pub(crate) struct Core<T: Runtime> {
    relay: Arc<dyn super::AnyRelay>,
    /// [`Relay::NAME`].
    name: &'static str,
    /// [`Relay::LIVE_ONCE`].
    live_once: bool,
    /// [`Relay::POSITION_DEDUPE`].
    position_dedupe: bool,
    store: Store,
    lead: Arc<Lead<T>>,
    /// The owning lane of a thread takes its owner messages (DISC-IN-14).
    lanes: Arc<crate::lanes::Lanes<T>>,
    spill_dir: PathBuf,
    events: Events,
    /// `[context]` is read from here at each hand-off.
    config: watch::Receiver<Arc<Config>>,
    context: Context,
    /// Sources whose stuck delivery was logged (once per request, DISC-OUT req. 27).
    stuck: Mutex<HashSet<String>>,
    /// Where each answer being posted goes, by source, decided before its first part.
    targets: Mutex<HashMap<String, Target>>,
    /// The answer room looked up per open request, by source.
    lookups: Mutex<HashMap<String, Lookup>>,
    /// The newest answered request's later turns.
    later: Mutex<LaterTurns>,
    /// Request positions retained only while their answer or later turns are being read.
    reply_offsets: Arc<Mutex<transcript::ReplyOffsets>>,
    /// A failed seen mark is logged once per run (MSG-04).
    seen_failed: AtomicBool,
    /// A failed done mark is logged once per run (MSG-04).
    done_failed: AtomicBool,
    /// Requests whose done mark is being added, so it is added once.
    marking: Mutex<HashSet<Key>>,
    /// The done marks owed from before this run were looked for.
    swept: AtomicBool,
    /// Live messages not handed off yet.
    live: Mutex<LiveMessages>,
    /// Frame read time of a wake still waiting for its turn to start.
    wake: Mutex<Option<Instant>>,
    /// The hub's stop: once raised, no new try of a part starts.
    stop: watch::Receiver<bool>,
    /// Held by a part's try until its outcome is stored; the stop waits for it ([`Shared::tries`]).
    tries: Arc<RwLock<()>>,
    /// Relay frame read to OMP `agent_start` (DESIGN 2.3, wake end to end).
    pub(crate) wake_latency: Latency,
    /// The answer path by stage.
    answer_latency: AnswerLatency,
    /// When each answer being posted was handed to the store, by source, until its first part
    /// is out.
    stored: Mutex<HashMap<String, Instant>>,
}

/// What a relay's pipeline needs from the hub besides the relay itself.
pub(crate) struct Parts<T: Runtime> {
    pub(crate) store: Store,
    pub(crate) lead: Arc<Lead<T>>,
    pub(crate) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(crate) spill_dir: PathBuf,
    pub(crate) events: Events,
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) stop: watch::Receiver<bool>,
}

impl<R: Relay, T: Runtime> Pipeline<R, T> {
    pub(crate) fn new(relay: Arc<R>, parts: Parts<T>, shared: &Shared) -> Self {
        let any: Arc<dyn super::AnyRelay> = Arc::<R>::clone(&relay);
        let core = Core {
            relay: any,
            name: R::NAME,
            live_once: R::LIVE_ONCE,
            position_dedupe: R::POSITION_DEDUPE,
            store: parts.store,
            lead: parts.lead,
            lanes: parts.lanes,
            spill_dir: parts.spill_dir,
            events: parts.events,
            config: parts.config,
            context: Context::default(),
            stuck: Mutex::default(),
            targets: Mutex::default(),
            lookups: Mutex::default(),
            later: Mutex::default(),
            reply_offsets: Arc::default(),
            seen_failed: AtomicBool::new(false),
            done_failed: AtomicBool::new(false),
            marking: Mutex::default(),
            swept: AtomicBool::new(false),
            live: Mutex::default(),
            wake: Mutex::new(None),
            wake_latency: shared.wake_latency.clone(),
            answer_latency: shared.answer.clone(),
            stored: Mutex::default(),
            stop: parts.stop,
            tries: Arc::clone(&shared.tries),
        };
        Self {
            relay,
            core: Arc::new(core),
        }
    }

    /// Local controls precede question answers, lane routing and lead wakes. The source message
    /// has already gone through the relay's owner gate (Slack also admits allowlisted senders).
    pub(super) async fn superkit(
        &self,
        row: &QueueRow,
        inbound: &Inbound,
    ) -> Result<Option<Step>, String> {
        if inbound.edited || !inbound.attachments.is_empty() {
            return Ok(None);
        }
        let Some(command) = self.relay.superkit_command(row, inbound) else {
            return Ok(None);
        };
        // Slack admits allowlisted participants to converse, not to change host settings.
        let command = if inbound.authenticated_owner {
            command
        } else {
            Command::OwnerOnly
        };
        self.core.superkit_message(row, inbound, command).await?;
        Ok(Some(Step::Done))
    }

    /// Reads finished answers from the lead's session file and posts them (DISC-OUT req. 21-28),
    /// and after each answer the final text of every later turn OMP started by itself.
    /// `turn_over` is true when the lead's last turn ended and nothing started since, which the
    /// idle readback may not show yet ([`Core::store_answers`]).
    pub(crate) async fn answers(self: &Arc<Self>, turn_over: bool) -> Result<(), String> {
        let controls = self
            .core
            .store
            .read(|r| r.controls_posting(R::NAME))
            .await
            .map_err(|e| e.to_string())?;
        for control in &controls {
            // These receipts are already written, not requests to look up in the lead transcript.
            self.post_parts(control, &control.message, false).await?;
        }
        match self.core.store_answers(turn_over).await? {
            Some(restart_results) => self.post_answers(&restart_results).await,
            None => Ok(()),
        }
    }

    /// Posts the answers being posted, one delivery at a time in request order (DISC-OUT req. 28).
    async fn post_answers(self: &Arc<Self>, restart_results: &[HandoffRow]) -> Result<(), String> {
        let (posting, restart_sources) = self.core.posting(restart_results).await?;
        for h in posting.iter().filter(|h| h.answer == "posting") {
            if !self.post_parts(h, &h.message, true).await? {
                break;
            }
        }
        for (h, source) in restart_results.iter().zip(&restart_sources) {
            if !self.post_parts(h, source, true).await? {
                break;
            }
        }
        Ok(())
    }

    /// Takes the answers the lead gave with its tool and tells it each outcome (DISC-OUT req. 21).
    pub(crate) async fn lead_answers(self: &Arc<Self>, shared: &super::intake::Shared) {
        for a in shared.take_answers() {
            let outcome = self.lead_answer(&a).await;
            // The lead stopped waiting (its call timed out): the outcome is only logged.
            if let Err(Err(why) | Ok(why)) = a.done.send(outcome) {
                log::info(
                    "answer outcome not read by Cataly",
                    &[("message", &a.message), ("outcome", &why)],
                );
            }
        }
    }

    /// The lead's answer to the owner message `message` in `room`, posted where its auto answer
    /// would go (or in `to`). The first is stored in the outbox like an auto answer, so it is posted
    /// once, in parts, and settles the owed reply; a later one is a follow-up posted at once. Named
    /// `files` go as one more part after the text: the line naming them (EVR req. 68). With an
    /// `occurrence` (a timer's), the answer is a follow-up of its own: the same text under another
    /// occurrence posts again, under the same one it is a repeat.
    async fn lead_answer(self: &Arc<Self>, answer: &LeadAnswer) -> Result<String, String> {
        let (room, message) = (answer.room.as_str(), answer.message.as_str());
        let tag = tag(R::NAME, room, message);
        // A message in doubt may have reached the lead, which was told of it: it may answer.
        let h = self
            .core
            .handoff(room, message)
            .await?
            .filter(|h| {
                h.target == inbox::LEAD
                    && matches!(h.state.as_str(), "handed" | "delivered" | "in_doubt")
            })
            .ok_or_else(|| format!("{tag} is not an owner message handed to Cataly"))?;
        // Masked before it is split, stored or compared, as an automatic answer is.
        let masked = secrets::mask(&answer.text);
        let text: &str = &masked;
        let mut parts = self.relay.parts(text)?;
        let files = (!answer.files.is_empty()).then(|| {
            parts.push(secrets::mask(&crate::lanes::attach::caption(&answer.files)).into_owned());
            serde_json::to_string(&answer.files).unwrap_or_default()
        });
        let named = answer.to.as_deref();
        let to = named.filter(|t| *t != room);
        // A refused post never moves to the request's room on such a relay (Slack), so a room
        // the bot cannot post in would hold its answers for good: none is taken.
        if to.is_some() && !R::REFUSED_FALLBACK {
            return Err(format!(
                "room: an answer on {} goes only where the request is; nothing posted",
                R::NAME
            ));
        }
        if h.answer == "dropped" {
            return Err(format!("{tag} was deleted: nothing posted"));
        }
        // An answer with its own occurrence is always a follow-up, kept under that occurrence: the
        // first call posts it, any later one with the same occurrence is its repeat, whatever its
        // text (never the request's reply, which a plain answer gives).
        let occurrence = answer.occurrence.is_some();
        if !occurrence && !answer.restart_result && h.answer == "waiting" {
            return self.first_answer(h, parts, text, to, files).await;
        }
        if occurrence && h.answer == "posting" {
            return Err(format!(
                "the answer to {tag} is still being posted: call again for a follow-up once it is out"
            ));
        }
        // The answer's own parts: a later turn's (#313, with `answers = "final"`) follow them under
        // the same source and are no part of the answer a repeat is compared with.
        let first: Vec<PartRow> = self
            .core
            .parts_of(room, message)
            .await?
            .into_iter()
            .filter(|p| p.turn == 0)
            .collect();
        if occurrence {
            return self.follow_up(h, &first, &parts, text, answer, files).await;
        }
        if answer.restart_result {
            let allowed = self
                .core
                .restart_result_allowed(&h.room, &h.message)
                .await?;
            if !allowed {
                return Err(format!("{tag} has no dispatched restart follow-up"));
            }
            return self.follow_up(h, &first, &parts, text, answer, files).await;
        }
        // An owed reply let go with nothing posted (DISC-OUT req. 21): a late answer is still the
        // reply, and settles the request as posted.
        if h.answer == "abandoned" && first.is_empty() {
            return self.first_answer(h, parts, text, to, files).await;
        }
        // The same answer again (a retry after a timeout) posts nothing new, and only where it
        // went.
        if !first.is_empty()
            && first.iter().map(|p| &p.text).eq(parts.iter())
            && first.last().and_then(|p| p.files.as_ref()) == files.as_ref()
        {
            if let Some(named) = named {
                let went = match last_tried(&first) {
                    Some(part) => placed(part, room).map(str::to_string),
                    None => self.core.answer_went(&h, &first).await.map_err(|why| {
                        format!(
                            "where the answer to {tag} went cannot be read now ({why}): try again"
                        )
                    })?,
                };
                same_room(&tag, named, went.as_deref().unwrap_or(room))?;
            }
            return if first.iter().all(|p| p.state == "confirmed") {
                Ok(format!(
                    "this answer to {tag} is already posted: nothing posted again"
                ))
            } else if h.answer == "posting" {
                Ok(format!(
                    "this answer to {tag} is already stored and still being posted by itself"
                ))
            } else {
                Err(format!(
                    "this answer to {tag} may already be posted, in part or whole (its outcome was uncertain): check the room before posting it again; nothing posted again"
                ))
            };
        }
        // Nothing goes ahead of the answer's remaining parts.
        if h.answer == "posting" {
            return Err(format!(
                "the answer to {tag} is still being posted: call again for a follow-up once it is out"
            ));
        }
        self.follow_up(h, &first, &parts, text, answer, files).await
    }

    /// The first answer: stored in the outbox and posted now, so the owed reply is settled before
    /// the lead's turn goes on; what is not posted now is retried like an auto answer.
    async fn first_answer(
        self: &Arc<Self>,
        h: HandoffRow,
        parts: Vec<String>,
        text: &str,
        to: Option<&str>,
        files: Option<String>,
    ) -> Result<String, String> {
        let count = parts.len();
        let posting = self
            .core
            .store_first_answer(h, parts, text, to, files)
            .await?;
        self.post_parts(&posting, &posting.message, true).await?;
        self.core.first_answer_outcome(&posting, count).await
    }

    /// A later answer: stored as its own outbox entry ([`Core::store_follow_up`]) and posted now.
    /// A room that refuses the bot as such sends it to the request's room (DISC-OUT req. 21a).
    async fn follow_up(
        self: &Arc<Self>,
        h: HandoffRow,
        first: &[PartRow],
        parts: &[String],
        text: &str,
        answer: &LeadAnswer,
        files: Option<String>,
    ) -> Result<String, String> {
        // An occurrence's follow-up (a timer's) answers no request: it neither marks the message
        // answered nor settles one let go.
        let answers = answer.occurrence.is_none();
        let abandoned = h.answer == "abandoned";
        let stored = self
            .core
            .store_follow_up(h, first, parts, text, answer, files)
            .await?;
        let (posting, source) = match stored {
            FollowUp::Stored(posting, source) => (posting, source),
            FollowUp::Posted(said) => return Ok(said),
        };
        self.post_parts(&posting, &source, answers).await?;
        self.core
            .follow_up_outcome(&posting, &source, abandoned && answers)
            .await
    }

    /// Posts `part` in `room`, with the files it carries (EVR req. 68).
    async fn send(&self, room: &str, reply_to: Option<&str>, part: &PartRow) -> PartOutcome {
        match &part.files {
            Some(files) => {
                let paths: Vec<String> = serde_json::from_str(files).unwrap_or_default();
                self.relay
                    .post_files(room, &part.text, &part.nonce, &paths)
                    .await
            }
            None => {
                self.relay
                    .post(room, reply_to, &part.text, &part.nonce)
                    .await
            }
        }
    }

    /// Posts one part where the answer goes: in the room bound to the request without a reply, else
    /// in the request's room with the first part (or the first part moved there, after a note
    /// pointing back to where the answer began) as the reply. A later turn's part is never a reply.
    async fn post_part(
        &self,
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        target: &mut Target,
    ) -> Result<Option<PartOutcome>, String> {
        let duplicate_safe = R::REPEATABLE
            && part.attempted_ms.is_some_and(|at| {
                (0..crate::relay::discord::NONCE_RETRY_MS).contains(&(now_ms() - at))
            });
        if part.uncertain && !crate::sys::retry_once(part.retry_done, duplicate_safe) {
            return Ok(Some(PartOutcome::Uncertain(
                "earlier attempt is in doubt".into(),
            )));
        }
        loop {
            // A try the exit would cut leaves its part in doubt for no reason; one under way
            // finishes, and the rest waits for the next start.
            if *self.core.stop.borrow() {
                return Ok(None);
            }
            let moved = target.room.is_none() && target.moved_from.is_some();
            if moved && !target.noted {
                self.core.post_moved_note(h, source, target).await;
            }
            let (room, reply_to) = target.room.as_deref().map_or_else(
                || {
                    let reply = part.turn == 0 && (part.idx == 0 || moved);
                    (h.room.as_str(), reply.then_some(h.message.as_str()))
                },
                |room| (room, None),
            );
            let state = |uncertain| Self::part_state(h, source, part, room, uncertain);
            // Commit before the external effect. A crash at any later point keeps this pin.
            self.core
                .store
                .relay(state(true))
                .await
                .map_err(|e| e.to_string())?;
            let posting = Instant::now();
            let outcome = self.send(room, reply_to, part).await;
            if matches!(outcome, PartOutcome::Posted { .. }) {
                self.core.answer_latency.post.record(posting.elapsed());
            }
            if !part.uncertain
                && matches!(
                    outcome,
                    PartOutcome::Rejected(_) | PartOutcome::Closed(_) | PartOutcome::SourceGone
                )
            {
                self.core
                    .store
                    .relay(state(false))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let bound = target.room.is_some();
            match outcome {
                PartOutcome::Closed(why) | PartOutcome::Rejected(why) if part.uncertain => {
                    return Ok(Some(PartOutcome::Uncertain(format!(
                        "earlier attempt in {room} remains in doubt: {why}"
                    ))));
                }
                PartOutcome::SourceGone if part.uncertain => {
                    return Ok(Some(PartOutcome::Uncertain(
                        "the source is gone but the earlier attempt remains in doubt".into(),
                    )));
                }
                // The room bound to the request takes no posts at all (gone, locked, no access):
                // this part and the rest go to the request's room, this part as the reply.
                PartOutcome::Closed(why) if bound => {
                    log::warn(
                        "answer room closed; the rest of the answer goes to the request's room",
                        &[
                            ("message", &h.message),
                            ("part", &part.idx),
                            ("reason", &why),
                        ],
                    );
                    let from = target.room.take().filter(|_| part.idx > 0);
                    *target = Target {
                        room: None,
                        moved_from: from,
                        noted: false,
                    };
                    self.core.set_target(source, target);
                }
                // Nothing was created there and nothing is in doubt: the first part goes as the
                // linked reply in the request's room after all, with the same nonce.
                PartOutcome::Rejected(why) if bound && part.idx == 0 && R::REFUSED_FALLBACK => {
                    log::warn(
                        "answer room refused the answer; replying in the request's room",
                        &[("message", &h.message), ("reason", &why)],
                    );
                    *target = Target::default();
                    self.core.set_target(source, target);
                }
                PartOutcome::Posted { id, linked } => {
                    // In the room bound to the request the first part answers it as a linked
                    // reply would (DISC-OUT req. 25, 33).
                    let linked = linked || (bound && part.idx == 0);
                    if !bound && target.moved_from.is_some() {
                        target.moved_from = None;
                        self.core.set_target(source, target);
                    }
                    return Ok(Some(PartOutcome::Posted { id, linked }));
                }
                other => return Ok(Some(other)),
            }
        }
    }

    /// The pin of `part` in `destination` before its try: committed before the external effect, so
    /// a crash at any later point keeps it (`uncertain` while the try runs).
    fn part_state(
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        destination: &str,
        uncertain: bool,
    ) -> RelayWrite {
        RelayWrite::PartState {
            relay: R::NAME.into(),
            room: h.room.clone(),
            source: source.to_string(),
            idx: part.idx,
            destination: destination.to_string(),
            uncertain,
        }
    }

    /// Posts the pending parts of one answer to `h` in order: the answer itself (`source` is its
    /// message) or a follow-up (its own source); `false` when it stopped on a failure. The
    /// answer's last part confirmed adds the done mark, when it `answers` the request (a timer
    /// occurrence's follow-up does not).
    async fn post_parts(
        self: &Arc<Self>,
        h: &HandoffRow,
        source: &str,
        answers: bool,
    ) -> Result<bool, String> {
        let parts = self.core.parts_of(&h.room, source).await?;
        if !parts.iter().any(|p| p.state == "pending") {
            return Ok(true);
        }
        let mut target = match self.core.target(h, source, &parts).await {
            Ok(target) => target,
            Err(why) => {
                if self.core.first_stuck(source) {
                    log::warn(
                        "where the answer goes is not known yet; retrying",
                        &[("message", &h.message), ("reason", &why)],
                    );
                }
                return Ok(false);
            }
        };
        let mut unresolved = parts
            .iter()
            .any(|p| p.turn == 0 && p.uncertain && p.state == "dropped");
        let control = h.target == SUPERKIT_TARGET;
        for part in parts.iter().filter(|p| p.state == "pending") {
            // The hub's stop waits for this try and the store of its outcome.
            let _try = self.core.tries.read().await;
            let Some(outcome) = self.post_part(h, source, part, &mut target).await? else {
                return Ok(false);
            };
            match outcome {
                PartOutcome::Posted { id, linked } => {
                    self.core
                        .record_posted_part(h, source, part, id, linked)
                        .await?;
                    if answers
                        && !source.ends_with(RESTART_RESULT_SUFFIX)
                        && !unresolved
                        && answered(&parts, part.idx)
                    {
                        self.core.mark_done(&h.room, &h.message);
                    }
                }
                PartOutcome::SourceGone => {
                    log::info(
                        "answer dropped: its request was deleted",
                        &[("message", &h.message)],
                    );
                    self.core.drop_answer(&h.room, source).await?;
                    return Ok(true);
                }
                PartOutcome::Rejected(why) | PartOutcome::Closed(why) if control => {
                    // The transport's bounded attempt ended without creating a message.
                    // The control has already finished; its receipt must not retry every round.
                    log::warn(
                        "control receipt not posted; dropped",
                        &[
                            ("relay", &R::NAME),
                            ("room", &h.room),
                            ("message", &h.message),
                            ("reason", &why),
                        ],
                    );
                    self.core.drop_answer(&h.room, source).await?;
                    return Ok(true);
                }
                PartOutcome::Uncertain(why) if part.uncertain || !R::REPEATABLE => {
                    // No safe replay, or the one durable retry already ended without a receipt.
                    log::warn(
                        "answer part uncertain; not posted again",
                        &[
                            ("relay", &R::NAME),
                            ("message", &h.message),
                            ("part", &part.idx),
                            ("reason", &why),
                        ],
                    );
                    self.core.record_uncertain_answer(h, source).await?;
                    unresolved |= part.turn == 0;
                    if source != h.message {
                        return Ok(true);
                    }
                }
                PartOutcome::Rejected(why)
                | PartOutcome::Closed(why)
                | PartOutcome::Uncertain(why) => {
                    if self.core.first_stuck(source) {
                        log::warn(
                            "answer part not posted; retrying with the same nonce",
                            &[
                                ("message", &h.message),
                                ("part", &part.idx),
                                ("reason", &why),
                            ],
                        );
                    }
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl<T: Runtime> Core<T> {
    fn live(&self) -> MutexGuard<'_, LiveMessages> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues an owner message durably (DISC-IN req. 22, MSG req. 4): its position moves only after
    /// the hand-off. `read_at` is when a live message's frame or poll response was read, `None`
    /// for one found by a catch-up read; `wake` starts the handling round. A live read is known
    /// before its commit, so a round that finds the message queued first waits for the commit
    /// and its hand-off still takes the read time.
    ///
    /// Decision 15: on a relay whose live messages never come back live after a restart
    /// ([`Relay::LIVE_ONCE`]), a live message the store would queue now goes to the round at once
    /// and its arrival commits alongside the hand-off. The arrival is queued in the writer before
    /// the round can see the message, so the hand-off record and the lead's records commit with or
    /// after it, never before. A crash before it commits leaves the room's position below the
    /// message: the catch-up read finds it again, and the lead's transcript decides before any send.
    pub(crate) async fn arrive(
        &self,
        arrival: Arrival,
        read_at: Option<Instant>,
        wake: &Notify,
    ) -> Result<Arrived, String> {
        let Arrival {
            room,
            message,
            seq,
            parent,
            raw,
        } = arrival;
        let key = (room.clone(), message.clone());
        let mut arriving = Arriving {
            live: &self.live,
            key: read_at
                .filter(|at| self.live().begin(key.clone(), *at))
                .map(|_| key.clone()),
        };
        let early = match arriving.key {
            Some(_) if self.live_once && !Self::commit_first() => {
                let (name, r, m, bytes) = (self.name, room.clone(), message.clone(), raw.len());
                self.store
                    .read(move |reads| reads.arrives_at_once(name, &r, &m, seq, bytes))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        let row = early.map(|position_at| QueueRow {
            room: room.clone(),
            message: message.clone(),
            seq,
            parent: parent.clone(),
            position_at,
            raw: raw.clone(),
            created_ms: now_ms(),
        });
        let write = RelayWrite::Arrive {
            relay: self.name.into(),
            position_dedupe: self.position_dedupe,
            room,
            message,
            seq,
            parent,
            raw,
        };
        let done = match row {
            Some(row) => {
                // Debug builds only: the crash test of a hand-off written before its arrival
                // commits holds the arrival back.
                #[cfg(debug_assertions)]
                if crate::sys::fault::named("arrival_after_write") {
                    self.live().early(&key, row);
                    wake.notify_one();
                    return std::future::pending().await;
                }
                let committed = self
                    .store
                    .relay_queued(write)
                    .await
                    .map_err(|e| e.to_string())?;
                self.live().early(&key, row);
                wake.notify_one();
                committed.await
            }
            None => self.store.relay(write).await,
        };
        let arrived = done.map(|d| match d {
            RelayDone::Arrived(a) => a,
            _ => Arrived::Handled,
        });
        // Debug builds only: the crash test of acceptance check 4 stops here, after the arrival
        // commit and before the hand-off.
        #[cfg(debug_assertions)]
        if matches!(arrived, Ok(Arrived::Queued)) {
            crate::sys::fault::point("relay_after_arrival");
        }
        if let Some(key) = arriving.key.take() {
            self.live()
                .settle(&key, matches!(arrived, Ok(Arrived::Queued)));
            // Also for a round that found the message queued and waits for this commit.
            wake.notify_one();
        }
        arrived.map_err(|e| e.to_string())
    }

    /// Debug builds only: the crash test that stops after the arrival commit and before the
    /// hand-off needs that order.
    #[cfg(debug_assertions)]
    fn commit_first() -> bool {
        crate::sys::fault::named("relay_after_arrival")
    }

    #[cfg(not(debug_assertions))]
    const fn commit_first() -> bool {
        false
    }

    /// The read time of a live message, taken by its hand-off: `None` for anything else, and
    /// [`Committing`] while its arrival commit runs (the hand-off waits for the next round).
    pub(crate) fn read_at(&self, room: &str, message: &str) -> Result<Option<Instant>, Committing> {
        self.live().take(&(room.to_string(), message.to_string()))
    }

    /// Hands queued messages on, lowest first per room; a room with a held or failed message is
    /// skipped for the rest of the round (DISC-IN req. 26-27, 43). `handle` takes one queue row.
    /// Live messages whose arrival still commits take their place in the queue (decision 15), and a
    /// queued live message no longer in the queue is forgotten. The round reads the queue's order
    /// only: a message is read when its turn comes and its room is not held, so a held room's
    /// backlog is never loaded and the round holds one message at a time. One that left the queue
    /// since is passed over.
    pub(crate) async fn drain<F, Fut>(&self, mut handle: F) -> Result<(), String>
    where
        F: FnMut(QueueRow) -> Fut,
        Fut: Future<Output = Result<Step, String>>,
    {
        let (round, mut blocked) = self.round().await?;
        for item in round {
            if blocked.contains(item.room()) {
                continue;
            }
            let row = match item {
                RoundItem::Early(row) => row,
                RoundItem::Stored(QueueKey { room, message, .. }) => {
                    let found = self.queue_row(room, message).await?;
                    let Some(row) = found else {
                        continue;
                    };
                    row
                }
            };
            let room = row.room.clone();
            match handle(row).await {
                Ok(Step::Done | Step::Waiting) => {}
                Ok(Step::Held(_) | Step::Deferred) => {
                    blocked.insert(room);
                }
                Err(e) => {
                    log::warn(
                        "hand-off not made",
                        &[("relay", &self.name), ("room", &room), ("error", &e)],
                    );
                    blocked.insert(room);
                }
            }
        }
        Ok(())
    }

    /// The messages of a round in queue order, the live ones whose arrival still commits among
    /// them, and the rooms held now. A queued live message no longer in the queue is forgotten.
    async fn round(&self) -> Result<(Vec<RoundItem>, HashSet<String>), String> {
        let name = self.name;
        let queued = self.live().queued();
        let (keys, positions) = self
            .store
            .read(move |r| Ok((r.queue_keys(name)?, r.positions(name)?)))
            .await
            .map_err(|e| e.to_string())?;
        let committing = {
            let mut live = self.live();
            live.prune(&queued, &keys);
            live.early_rows(&keys)
        };
        let mut round: Vec<RoundItem> = keys.into_iter().map(RoundItem::Stored).collect();
        if !committing.is_empty() {
            round.extend(committing.into_iter().map(RoundItem::Early));
            round.sort_by_key(RoundItem::seq);
        }
        let blocked: HashSet<String> = positions
            .into_iter()
            .filter(|p| p.held.is_some())
            .map(|p| p.room)
            .collect();
        Ok((round, blocked))
    }

    /// The queue item of `message` in `room`; `None` when it left the queue.
    async fn queue_row(&self, room: String, message: String) -> Result<Option<QueueRow>, String> {
        let name = self.name;
        self.store
            .read(move |r| r.queue_row(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    /// A queued message whose hand-off exists: its receipt is read again, it is finished, or it is
    /// handed off again. `None` when it has no hand-off yet.
    pub(crate) async fn resume(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
    ) -> Result<Option<Step>, String> {
        let found = self.handoff(&row.room, &row.message).await?;
        Ok(Some(match found {
            Some(h) if h.target == SUPERKIT_TARGET || h.state == "delivered" => {
                self.finish(&row.room, &row.message, Some("delivered"))
                    .await?;
                Step::Done
            }
            Some(h) if h.state == "handed" => self.recheck(row, &h, inbound).await?,
            Some(h) => self.hand_off(row, inbound, read_at, Some(&h)).await?,
            None => return Ok(None),
        }))
    }

    fn prefix(&self) -> String {
        format!("[{} ", self.name)
    }

    fn request_id(&self, room: &str, message: &str) -> String {
        format!("{}:{room}:{message}", self.name)
    }

    /// The envelope with the optional context lines (DISC-IN req. 53-58).
    async fn text_for(&self, inbound: &Inbound) -> String {
        let settings = self.config.borrow().context.clone();
        let mut text = envelope(self.name, inbound);
        let mut extra = Vec::new();
        if settings.facts {
            extra.push(
                self.context
                    .facts_line(&*self.relay, self.name, &settings, inbound)
                    .await,
            );
        }
        if settings.lookup && context::refers_back(&inbound.text) {
            let (name, space, since) = (
                self.name,
                context::space(inbound).to_string(),
                now_ms() - settings.lookup_days * 86_400_000,
            );
            let rows = self
                .store
                .read(move |r| r.recall(name, &space, since, context::RANKED_ROWS))
                .await;
            match rows {
                Ok(rows) => {
                    let picked = context::rank(&inbound.text, &inbound.message, &rows);
                    if let Some(line) = context::recall_line(&picked) {
                        extra.push(line);
                    }
                }
                Err(e) => extra.push(format!("[earlier] error {e}")),
            }
        }
        for line in extra {
            text.push('\n');
            text.push_str(&line);
        }
        text
    }

    /// Stores one owner message or lead reply for the earlier-conversation lookup when it is on
    /// (DISC-IN req. 55-56); the space is the room's listed parent, else the room.
    async fn remember(&self, room: &str, message: &str, who: &str, text: &str) {
        let settings = self.config.borrow().context.clone();
        if !settings.lookup {
            return;
        }
        let (name, room_key) = (self.name, room.to_string());
        let space = self
            .store
            .read(move |r| r.recall_space(name, &room_key))
            .await
            .unwrap_or_else(|_| room.to_string());
        let write = RelayWrite::Recall {
            relay: self.name.into(),
            space,
            who: who.into(),
            conversation: room.into(),
            message: message.into(),
            text: context::stored(text),
            keep_ms: settings.lookup_days * 86_400_000,
        };
        if let Err(e) = self.store.relay(write).await {
            log::warn("earlier conversation not stored", &[("error", &e)]);
        }
    }

    /// Writes an oversized text to a private file and says where it is.
    fn spill(&self, inbound: &Inbound, text: String) -> String {
        if text.len() <= SPILL_BYTES {
            return text;
        }
        let path = self.spill_dir.join(format!(
            "{}-{}-{}.txt",
            self.name, inbound.room, inbound.message
        ));
        let written = crate::sys::fs::ensure_private_dir(&self.spill_dir)
            .and_then(|()| crate::sys::fs::write_atomic(&path, text.as_bytes()));
        match written {
            Ok(()) => format!(
                "{} request from the owner (authenticated), room {}\nThe message is {} bytes; read it \
                 from {}",
                tag(self.name, &inbound.room, &inbound.message),
                inbound.room,
                text.len(),
                path.display()
            ),
            Err(e) => {
                log::warn("oversized message not saved", &[("error", &e)]);
                let mut cut = text;
                let mut end = SPILL_BYTES;
                while !cut.is_char_boundary(end) {
                    end -= 1;
                }
                cut.truncate(end);
                cut.push_str("\n[cut: the message was too long and could not be saved]");
                cut
            }
        }
    }

    /// Adds the seen mark in the background and records it (MSG-04, DISC-OUT req. 30).
    pub(crate) fn mark_seen(self: &Arc<Self>, room: &str, message: &str) {
        let me = Arc::clone(self);
        let (room, message) = (room.to_string(), message.to_string());
        tokio::spawn(async move {
            let marked = me
                .store
                .read({
                    let (name, room, message) = (me.name, room.clone(), message.clone());
                    move |r| r.read_marked(name, &room, &message)
                })
                .await
                .unwrap_or(false);
            if marked {
                return;
            }
            match me.relay.seen(&room, &message).await {
                Ok(()) => {
                    let write = RelayWrite::ReadMark {
                        relay: me.name.into(),
                        room,
                        message,
                    };
                    if let Err(e) = me.store.relay(write).await {
                        log::warn("read mark not recorded", &[("error", &e)]);
                    }
                }
                Err(e) => {
                    if !me.seen_failed.swap(true, Ordering::AcqRel) {
                        log::warn("seen mark failed", &[("relay", &me.name), ("error", &e)]);
                    }
                }
            }
        });
    }

    fn marking(&self) -> MutexGuard<'_, HashSet<Key>> {
        self.marking.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the seen mark with the done mark in the background once the answer to a request
    /// was posted, and records it (MSG-04, DISC-OUT req. 30): after the answer, never holding it
    /// up, and once per request, also across a restart, which repeats both steps when a stop came
    /// before the record. A failure is logged once per run and recorded all the same, so it is
    /// never tried again.
    fn mark_done(self: &Arc<Self>, room: &str, message: &str) {
        let key = (room.to_string(), message.to_string());
        if !self.marking().insert(key.clone()) {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let (room, message) = &key;
            let mark = done_mark(message);
            let marked = {
                let (name, room, mark) = (me.name, room.clone(), mark.clone());
                me.store
                    .read(move |r| r.read_marked(name, &room, &mark))
                    .await
                    .unwrap_or(false)
            };
            if !marked {
                // Debug builds only: the crash test of a restart between the answer and its mark.
                #[cfg(debug_assertions)]
                crate::sys::fault::point("answer_before_done");
                if let Err(e) = me.relay.done(room, message).await
                    && !me.done_failed.swap(true, Ordering::AcqRel)
                {
                    log::warn("done mark failed", &[("relay", &me.name), ("error", &e)]);
                }
                let write = RelayWrite::ReadMark {
                    relay: me.name.into(),
                    room: room.clone(),
                    message: mark,
                };
                if let Err(e) = me.store.relay(write).await {
                    log::warn("done mark not recorded", &[("error", &e)]);
                }
            }
            me.marking().remove(&key);
        });
    }

    /// A queued message taken by another route (an answer to a question): finished, marked seen.
    pub(crate) async fn taken(self: &Arc<Self>, row: &QueueRow) -> Result<(), String> {
        self.mark_seen(&row.room, &row.message);
        self.finish(&row.room, &row.message, None).await
    }

    /// Removes a queue item and moves the position; `state` sets the hand-off's.
    pub(crate) async fn finish(
        &self,
        room: &str,
        message: &str,
        state: Option<&str>,
    ) -> Result<(), String> {
        self.store
            .relay(RelayWrite::Finish {
                relay: self.name.into(),
                room: room.into(),
                message: message.into(),
                state: state.map(str::to_string),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Hands a queued owner message to the lead (DISC-IN req. 46-47). `read_at` is its frame's read
    /// time when it came live, for the wake latency; `found` is its hand-off record as the caller
    /// just read it (`None`: it has none).
    pub(crate) async fn hand_off(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
        found: Option<&HandoffRow>,
    ) -> Result<Step, String> {
        let digest = inbox::digest("relay", &inbound.stable);
        if let Some(h) = found {
            // Never handed again, whatever its content now.
            if h.state == "in_doubt" {
                return self.given_up(row, inbound, h).await;
            }
            if h.digest != digest {
                // The same message with other content: never resent silently (DISC-IN req. 51).
                return self
                    .hold(
                        &row.room,
                        &row.message,
                        "the message changed since its hand-off",
                    )
                    .await;
            }
            if h.state == "failed" {
                return Ok(Step::Held("an earlier hand-off failed".into()));
            }
        }
        // A message once taken as a stop stays one, whatever the stop words are now.
        let taken_as_stop = found.is_some_and(|h| h.target == STOP_TARGET);
        if taken_as_stop || (found.is_none() && self.stop_word(inbound)) {
            return self.stop(row, inbound, read_at).await;
        }
        let mut text = self.spill(inbound, self.text_for(inbound).await);
        self.remember(&inbound.room, &inbound.message, "owner", &inbound.text)
            .await;
        let request_id = self.request_id(&row.room, &row.message);
        let bounded = |text: &str| -> String {
            let mut units = 0;
            text.chars()
                .take_while(|c| {
                    units += c.len_utf16();
                    units <= OWED_UNITS
                })
                .collect()
        };
        let owed = || {
            let proof = if inbound.authenticated_owner && !inbound.edited {
                self.relay
                    .control_text(row, &inbound.text)
                    .zip(self.relay.sent_ms(row))
            } else {
                None
            };
            OwedReply {
                text: bounded(&inbound.text),
                original_owner_sent_ms: proof.map(|(_, sent)| sent),
                superkit_text: proof
                    .filter(|(control, _)| *control != inbound.text.as_str())
                    .map(|(control, _)| bounded(control)),
            }
        };
        // A thread one open lane names goes to that lane; two claimants hold the room (DISC-IN
        // req. 41-42). Lanes never answer the owner, so no reply is owed for it (OPC-57).
        let mut route = self.lanes.route(self.name, &row.room).await;
        // With `[lead] lane_threads = "lead"` the lead takes a lane's thread too, told whose it is
        // (or which lanes claim it), and passes the lane its part with `lane.send`.
        if self.config.borrow().lead_takes_lane_threads()
            && let Some(owner) = route.take()
        {
            text.push_str(&lane_line(owner));
        }
        if let Some(Err(why)) = &route {
            return self.hold(&row.room, &row.message, why).await;
        }
        let lane = route.and_then(Result::ok);
        let handed = RelayWrite::Handed {
            relay: self.name.into(),
            room: row.room.clone(),
            message: row.message.clone(),
            seq: row.seq,
            target: lane.clone().unwrap_or_else(|| inbox::LEAD.into()),
            request_id: request_id.clone(),
            digest,
            owed: lane.is_none().then(owed),
        };
        if let Some(key) = lane {
            self.store.relay(handed).await.map_err(|e| e.to_string())?;
            self.mark_seen(&row.room, &row.message);
            let message = Message {
                sender: "owner".into(),
                text,
                urgent: true,
                owner: true,
                identity: None,
                request_id: Some(request_id),
            };
            return match self.lanes.hand_off(&key, message).await {
                Ok(r) => self.apply(row, &r, &key).await,
                Err(refused) => self.hold(&row.room, &row.message, &refused).await,
            };
        }
        let text = self.answer_notice(row, text);
        self.lead_hand_off(row, handed, text, request_id, read_at)
            .await
    }

    /// Whether the message is only one of `[cataly] stop_words`, with no file and not an edit of an
    /// earlier message: a stop, not a request.
    pub(crate) fn stop_word(&self, inbound: &Inbound) -> bool {
        inbound.attachments.is_empty()
            && !inbound.edited
            && self
                .config
                .borrow()
                .lead
                .as_ref()
                .is_some_and(|l| l.is_stop_word(&inbound.text))
    }

    pub(super) fn superkit_language(&self) -> Language {
        self.config.borrow().hub.language
    }

    /// Uses the same owner admission for text and native commands. An interaction uses an ID
    /// assigned by its platform, never an identity taken from the text of the command.
    pub(super) async fn superkit_reply(
        &self,
        command: Command,
        room: &str,
        message: &str,
        sent_ms: i64,
    ) -> String {
        let language = self.superkit_language();
        if let Command::Set(enabled) = command {
            crate::omp::superkit::set(
                &self.store,
                enabled,
                self.superkit_source(room, message),
                sent_ms,
                false,
                language,
            )
            .await
            .unwrap_or_else(|why| secrets::mask(&why).into_owned())
        } else {
            superkit_notice(command, language).into()
        }
    }

    fn superkit_source(&self, room: &str, message: &str) -> SuperkitSource {
        SuperkitSource {
            relay: self.name.into(),
            room: room.into(),
            message: message.into(),
        }
    }

    async fn superkit_message(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        command: Command,
    ) -> Result<(), String> {
        let language = self.superkit_language();
        let render = |text: &str| -> Result<Vec<_>, String> {
            let source = format!("{}~superkit", row.message);
            Ok(self
                .relay
                .parts(text)?
                .into_iter()
                .enumerate()
                .map(|(i, part)| (self.relay.nonce(&row.room, &source, i), part))
                .collect())
        };
        let accepted = render(superkit_notice(command, language));
        let (setting, refused) = if let Command::Set(enabled) = command {
            let text = match language {
                Language::English => {
                    "Superkit was not changed: that request was already used, was no longer fresh, or was superseded by a newer setting change."
                }
                Language::Korean => {
                    "이미 처리되었거나, 너무 오래되었거나, 더 최근 설정 요청이 있어 Superkit을 변경하지 않았습니다."
                }
            };
            let sent = self.relay.sent_ms(row).unwrap_or(row.created_ms);
            (Some((enabled, sent)), render(text))
        } else {
            (None, Ok(Vec::new()))
        };
        // The receipt, one-use identity, setting, and queue advancement commit together.
        let done = self
            .store
            .relay(RelayWrite::SuperkitCommand {
                source: self.superkit_source(&row.room, &row.message),
                seq: row.seq,
                request_id: self.request_id(&row.room, &row.message),
                digest: inbox::digest("relay", &inbound.stable),
                setting,
                accepted,
                refused,
            })
            .await
            .map_err(|e| e.to_string())?;
        if let RelayDone::ControlUnpostable(why) = done {
            log::warn(
                "control receipt refused by rendering; dropped",
                &[
                    ("relay", &self.name),
                    ("room", &row.room),
                    ("message", &row.message),
                    ("reason", &why),
                ],
            );
        }
        #[cfg(debug_assertions)]
        crate::sys::fault::point("superkit_receipt_committed_stop");
        Ok(())
    }

    /// A stop word stops the current turn of the room's session (the work session whose thread it
    /// is, else Cataly) instead of reaching it, and the reply says what came of it. Its record goes
    /// first, so it is taken once however often it is delivered, and a restart never applies it
    /// again. It acts only when [`stop::fresh`] (sent within a minute) and only on a turn already
    /// running when it was sent ([`stop::meant`]): a stop sent long ago, a turn that started after
    /// it or one that ended meanwhile is not stopped. The interrupt and the reply run beside the
    /// round.
    async fn stop(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
    ) -> Result<Step, String> {
        let taken = RelayWrite::Handed {
            relay: self.name.into(),
            room: row.room.clone(),
            message: row.message.clone(),
            seq: row.seq,
            target: STOP_TARGET.into(),
            request_id: self.request_id(&row.room, &row.message),
            digest: inbox::digest("relay", &inbound.stable),
            owed: None,
        };
        self.store.relay(taken).await.map_err(|e| e.to_string())?;
        self.finish(&row.room, &row.message, Some("delivered"))
            .await?;
        // A sending time after the hub had the message is the platform's clock running ahead: the
        // hub's reading (live), else its queueing (found again later), bounds it, so a turn begun
        // after the stop arrived is never its aim.
        let now = now_ms();
        let had_ms = read_at.map_or(row.created_ms, |at| {
            now - i64::try_from(at.elapsed().as_millis()).unwrap_or(i64::MAX)
        });
        let sent = self.relay.sent_ms(row).map(|sent| sent.min(had_ms));
        let aim = match sent.filter(|_| stop::fresh(sent, now)) {
            None => Aim::None(None, Refusal::Late),
            Some(sent) => match self.lanes.owner(self.name, &row.room).await {
                Err(why) => Aim::None(
                    None,
                    Refusal::Session(format!("this room's work session could not be read: {why}")),
                ),
                Ok(Some(Err(why))) => Aim::None(None, Refusal::Session(why)),
                Ok(Some(Ok(key))) => match stop::meant(self.lanes.running_turn(&key), sent) {
                    Ok(turn) => Aim::Work(key, turn),
                    Err(why) => Aim::None(Some(key), why),
                },
                Ok(None) => match stop::meant(self.lead.running_turn(), sent) {
                    Ok(turn) => Aim::Lead(turn),
                    Err(why) => Aim::None(None, why),
                },
            },
        };
        let me = Arc::clone(self);
        let (room, message) = (row.room.clone(), row.message.clone());
        tokio::spawn(async move {
            let english = me.config.borrow().hub.language == crate::config::Language::English;
            let (what, outcome) = match aim {
                Aim::Lead(turn) => (None, stop::outcome(me.lead.interrupt_turn(turn).await)),
                Aim::Work(key, turn) => {
                    let done = stop::outcome(me.lanes.interrupt_turn(&key, turn).await);
                    (Some(key), done)
                }
                Aim::None(what, why) => (what, Err(why)),
            };
            log::info(
                "stop word",
                &[
                    ("relay", &me.name),
                    ("room", &room),
                    ("work", &what.as_deref().unwrap_or("Cataly")),
                    (
                        "outcome",
                        &match &outcome {
                            Ok(()) => "stopped".to_string(),
                            Err(e) => e.why(),
                        },
                    ),
                ],
            );
            let text = stop::reply(what.as_deref(), &outcome, english);
            me.control_reply(&room, &message, "stop", &text).await;
        });
        Ok(Step::Done)
    }

    /// A short local command reply, independent of the lead's outbox and the current turn.
    async fn control_reply(&self, room: &str, message: &str, command: &str, text: &str) {
        let parts = match self.relay.parts(text) {
            Ok(parts) => parts,
            Err(why) => {
                log::warn(
                    "control reply refused",
                    &[
                        ("relay", &self.name),
                        ("command", &command),
                        ("error", &why),
                    ],
                );
                return;
            }
        };
        let Some(first) = parts.first() else { return };
        let nonce = self.relay.nonce(room, &format!("{message}~{command}"), 0);
        match self.relay.post(room, Some(message), first, &nonce).await {
            PartOutcome::Posted { .. } | PartOutcome::SourceGone => {}
            outcome => log::warn(
                "control reply not posted",
                &[
                    ("relay", &self.name),
                    ("command", &command),
                    ("outcome", &format!("{outcome:?}")),
                ],
            ),
        }
    }

    /// A queued message whose hand-off is in doubt is never handed again. It is still queued after
    /// a stop between the lead's notice and the finish (`lead_hand_off`), or in a room an earlier
    /// version held for it: the lead's notice is made, once by its identity, and the item goes.
    async fn given_up(
        &self,
        row: &QueueRow,
        inbound: &Inbound,
        h: &HandoffRow,
    ) -> Result<Step, String> {
        let receipt = if h.target == inbox::LEAD {
            self.lead.receipt(&h.request_id).await?
        } else {
            self.lanes.receipt(&h.target, &h.request_id).await
        };
        match receipt {
            // Confirmed or released meanwhile: its target has it, or gets it again.
            Some(r)
                if matches!(
                    r.state,
                    ReceiptState::Delivered
                        | ReceiptState::Duplicate
                        | ReceiptState::Waiting
                        | ReceiptState::Sent
                ) => {}
            // The inbox found its batch in doubt: that batch's notice.
            Some(Receipt {
                state: ReceiptState::InDoubt,
                delivery_id: Some(delivery),
                reason,
                ..
            }) => {
                let why = reason.as_deref().unwrap_or("its batch was not confirmed");
                self.inbox_notice(row, &h.target, &delivery, why).await?;
            }
            // No inbox entry tells of it (the lead's transcript could not be searched): the
            // relay's notice, with its text.
            _ if h.target == inbox::LEAD => {
                let text = self.spill(inbound, self.text_for(inbound).await);
                let why = "an earlier attempt could not confirm it";
                self.tell_lead(&row.room, &row.message, why, &text).await?;
            }
            _ => {}
        }
        self.finish(&row.room, &row.message, None).await?;
        Ok(Step::Done)
    }

    /// With `[lead] answers = "tool"` the lead's final message is not posted (DISC-OUT req. 21):
    /// the text handed to it says how to answer instead.
    fn answer_notice(&self, row: &QueueRow, mut text: String) -> String {
        if self.lead.tool_answers() {
            let id = format!("{}/{}", row.room, row.message);
            let _ = write!(
                text,
                "\n{}\n{}",
                transcript::tool_request(self.name, &id),
                transcript::TOOL_REQUEST_NAME
            );
        }
        text
    }
    /// The lead's part of a hand-off. Decision 15: the lead's wake can be written before any record
    /// of it lands, so a message not read live in this run (a restart, a catch-up, a hand-off made
    /// again) may already be in the lead's transcript, and the transcript decides before any send.
    /// Otherwise the hand-off record commits alongside the wake instead of before it.
    async fn lead_hand_off(
        self: &Arc<Self>,
        row: &QueueRow,
        handed: RelayWrite,
        text: String,
        request_id: String,
        read_at: Option<Instant>,
    ) -> Result<Step, String> {
        if read_at.is_none() {
            match self.lead.written_earlier(&request_id).await {
                Err(e) => {
                    // No inbox entry tells the lead of this one: the relay does. The hand-off reads
                    // in doubt before the notice and its queue item goes after it, so a stop in
                    // between neither hands it again nor loses the notice (see `hand_off`). The
                    // seen mark shows the owner it was read.
                    let why = format!("Cataly's transcript could not be searched ({e})");
                    self.store.relay(handed).await.map_err(|e| e.to_string())?;
                    self.mark_seen(&row.room, &row.message);
                    self.store
                        .relay(RelayWrite::Doubt {
                            relay: self.name.into(),
                            room: row.room.clone(),
                            message: row.message.clone(),
                            state: "in_doubt".into(),
                            reason: None,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    self.tell_lead(&row.room, &row.message, &why, &text).await?;
                    // Debug builds only: the crash test of a stop between the notice and the
                    // finish.
                    #[cfg(debug_assertions)]
                    crate::sys::fault::point("transcript_unsearchable_stop");
                    return self.doubt(&row.room, &row.message, &why).await;
                }
                Ok(None) => return Ok(Step::Deferred),
                Ok(Some(true)) => {
                    self.store.relay(handed).await.map_err(|e| e.to_string())?;
                    self.mark_seen(&row.room, &row.message);
                    self.finish(&row.room, &row.message, Some("delivered"))
                        .await?;
                    return Ok(Step::Done);
                }
                Ok(Some(false)) => {}
            }
        }
        self.mark_seen(&row.room, &row.message);
        let (recorded, step) = tokio::join!(
            self.store.relay(handed),
            self.to_lead(row, text, request_id, read_at)
        );
        recorded.map_err(|e| e.to_string())?;
        step
    }

    /// Delivers a handed-off owner message to the lead and records its receipt. The lead may write
    /// it before its records commit: it was read live in this run, or the transcript showed it was
    /// not written earlier (decision 15).
    async fn to_lead(
        self: &Arc<Self>,
        row: &QueueRow,
        text: String,
        request_id: String,
        read_at: Option<Instant>,
    ) -> Result<Step, String> {
        let idle = self
            .lead
            .snapshot()
            .is_some_and(|s| s.status == Status::Idle);
        let receipt = self
            .lead
            .deliver_live(Message {
                sender: "owner".into(),
                text,
                urgent: true,
                owner: true,
                identity: None,
                request_id: Some(request_id),
            })
            .await;
        let receipt = match receipt {
            Ok(r) => r,
            Err(refused) => {
                return self.hold(&row.room, &row.message, &refused).await;
            }
        };
        if idle
            && let Some(at) = read_at
            && matches!(receipt.state, ReceiptState::Sent | ReceiptState::Delivered)
        {
            let mut wake = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
            *wake = Some(at);
            // The turn may have started while the delivery's records committed, its event seen
            // before this wake was set.
            self.settle_wake(&mut wake);
        }
        self.apply(row, &receipt, inbox::LEAD).await
    }

    /// Reads a hand-off's receipt again; a hand-off the inbox never got is made again.
    pub(crate) async fn recheck(
        self: &Arc<Self>,
        row: &QueueRow,
        h: &HandoffRow,
        inbound: &Inbound,
    ) -> Result<Step, String> {
        let receipt = if h.target == inbox::LEAD {
            self.lead.receipt(&h.request_id).await?
        } else {
            self.lanes.receipt(&h.target, &h.request_id).await
        };
        match receipt {
            Some(r) => self.apply(row, &r, &h.target).await,
            None => self.hand_off(row, inbound, None, Some(h)).await,
        }
    }

    /// Acts on the receipt of a hand-off to `target`, the lead or a lane key.
    async fn apply(&self, row: &QueueRow, r: &Receipt, target: &str) -> Result<Step, String> {
        let (room, message) = (row.room.as_str(), row.message.as_str());
        match r.state {
            ReceiptState::Delivered | ReceiptState::Duplicate => {
                self.finish(room, message, Some("delivered")).await?;
                Ok(Step::Done)
            }
            ReceiptState::Waiting | ReceiptState::Sent => Ok(Step::Waiting),
            ReceiptState::InDoubt => {
                let reason = r.reason.as_deref().unwrap_or("its batch was not confirmed");
                if let Some(delivery) = &r.delivery_id {
                    self.inbox_notice(row, target, delivery, reason).await?;
                }
                self.doubt(room, message, reason).await
            }
            ReceiptState::Failed => {
                let reason = r.reason.as_deref().unwrap_or("the hand-off failed");
                self.hold(room, message, reason).await
            }
        }
    }

    /// The lead's notice of the batch `delivery` to `target` in doubt, stored before the queue item
    /// goes, so a stop in between cannot lose it. For the lead it is the inbox's one notice of what
    /// is in doubt there, made or brought up to date as the inbox makes it just after the doubt
    /// commits ([`inbox::Mailbox::notify_in_doubt`]). For a lane it is the notice the lanes make
    /// after their fence, under the same identity, so it is made once; the lanes' own handling is
    /// made sure of first.
    async fn inbox_notice(
        &self,
        row: &QueueRow,
        target: &str,
        delivery: &str,
        reason: &str,
    ) -> Result<(), String> {
        let identity = inbox::in_doubt_identity(delivery);
        let (id, known_id) = (delivery.to_string(), identity.clone());
        let (rows, state, known) = self
            .store
            .read(move |r| {
                Ok((
                    r.inbox_rows_of(&id)?,
                    r.delivery_state(&id)?,
                    r.identity_known(inbox::LEAD, &known_id)?,
                ))
            })
            .await
            .map_err(|e| e.to_string())?;
        // Found in the file of the session now current (PATCH-01 rule 9): its target has it, and
        // nothing is to be released or resent.
        if state.as_deref() == Some("misdelivered") {
            return Ok(());
        }
        if target != inbox::LEAD {
            // A stop, or a caller that dropped what its flush found, may have left the lanes'
            // handling undone: the fence, then the lead told (the notice below, or for any other
            // batch the lanes' alert). Done already when the fence names the batch or its notice
            // exists (the lead may have released the fence since).
            let relayed = !rows.is_empty() && rows.iter().all(inbox::relayed);
            if !known {
                let (d, r) = (delivery.to_string(), reason.to_string());
                self.lanes.relay_doubt(target, d, rows.clone(), r).await;
            }
            // A batch that mixes relayed messages with other lane input is the lanes' to report:
            // `relay_doubt` above fences the lane and raises its "delivery in doubt" alert, which
            // has the lead read the lane and release it; a notice from here would only repeat it.
            if !relayed {
                return Ok(());
            }
        }
        let tool_answers = self.lead.tool_answers();
        if target == inbox::LEAD && !rows.is_empty() {
            return self
                .lead
                .notify_relay_doubt()
                .await
                .map_err(|e| format!("the in-doubt notice was not stored: {e}"));
        }
        let text = if rows.is_empty() {
            // Written, but the batch's records were not stored: only the tag names it.
            let mut text = format!(
                "[in-doubt delivery] The owner's message {} may or may not have reached {target} \
                 ({reason}). It is not resent; later messages from room {} still come on.",
                tag(self.name, &row.room, &row.message),
                row.room
            );
            if target == inbox::LEAD {
                text.push_str(inbox::no_reply(tool_answers));
            }
            text
        } else {
            inbox::lane_in_doubt_notice(target, &rows, reason)
        };
        let note = Message {
            sender: inbox::HUB_SENDER.into(),
            text,
            urgent: true,
            owner: false,
            identity: Some(identity),
            request_id: None,
        };
        self.lead
            .deliver(note)
            .await
            .map(drop)
            .map_err(|e| format!("the in-doubt notice was not stored: {e}"))
    }

    /// A hand-off still in doubt after the inbox's one resend (or one it could not resend) is given
    /// up, and the room goes on: its next messages are handed on as usual. Nothing is posted in the
    /// room; the lead hears of it once.
    async fn doubt(&self, room: &str, message: &str, reason: &str) -> Result<Step, String> {
        self.finish(room, message, Some("in_doubt")).await?;
        log::warn(
            "relay hand-off in doubt; not sent again",
            &[
                ("relay", &self.name),
                ("room", &room),
                ("message", &message),
                ("reason", &reason),
            ],
        );
        Ok(Step::Done)
    }

    /// The lead's one notice of an owner message in doubt that no inbox found in doubt, with the
    /// `text` it would have received, which is kept nowhere else.
    async fn tell_lead(
        &self,
        room: &str,
        message: &str,
        reason: &str,
        text: &str,
    ) -> Result<(), String> {
        let note = Message {
            sender: inbox::HUB_SENDER.into(),
            text: format!(
                "[in-doubt delivery] The owner's message {} may or may not have reached you \
                 ({reason}). It is not handed to you again as a request; later messages from room \
                 {room} still come to you.{} It read:\n{text}",
                tag(self.name, room, message),
                inbox::no_reply(self.lead.tool_answers())
            ),
            urgent: true,
            owner: false,
            identity: Some(inbox::in_doubt_identity(&self.request_id(room, message))),
            request_id: None,
        };
        self.lead
            .deliver(note)
            .await
            .map(drop)
            .map_err(|e| format!("the in-doubt notice was not stored: {e}"))
    }

    /// Holds the room after a failed hand-off and tells the owner once, in the room and as an
    /// urgent event (DESIGN 9.3).
    async fn hold(&self, room: &str, message: &str, reason: &str) -> Result<Step, String> {
        let why = format!("message {message}: {reason}");
        self.store
            .relay(RelayWrite::Doubt {
                relay: self.name.into(),
                room: room.into(),
                message: message.into(),
                state: "failed".into(),
                reason: Some(why.clone()),
            })
            .await
            .map_err(|e| e.to_string())?;
        log::warn(
            "relay room held",
            &[("relay", &self.name), ("room", &room), ("reason", &why)],
        );
        (self.events)(
            Emit::new(EventKind::RelayHeld, Severity::Warning, true, self.name)
                .with("relay", self.name)
                .with("room", room)
                .with("reason", &why),
        );
        let language = self.config.borrow().hub.language;
        let note = match language {
            crate::config::Language::Korean => format!(
                "이 메시지는 전달되지 않았습니다({reason}). 이 방은 보류 중입니다. `cataly {} status`로 확인하세요.",
                self.name
            ),
            crate::config::Language::English => format!(
                "This message was not handed on ({reason}). This room is held; check `cataly {} status`.",
                self.name
            ),
        };
        let nonce = self.relay.nonce(room, message, 9_999);
        if let PartOutcome::Rejected(e) | PartOutcome::Closed(e) | PartOutcome::Uncertain(e) =
            self.relay.post(room, Some(message), &note, &nonce).await
        {
            log::warn("hold notice not posted", &[("error", &e)]);
        }
        Ok(Step::Held(why))
    }

    /// Follows the lead's events: a turn start after a wake records the wake latency, up to when
    /// the lead read OMP's `agent_start` (this round may follow its events later). A turn start
    /// from before the wake leaves it waiting for the next one.
    pub(crate) fn on_event(&self, event: &SessionEvent) {
        if *event != SessionEvent::TurnStarted {
            return;
        }
        let mut wake = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        self.settle_wake(&mut wake);
    }

    /// Records the wake latency once the lead's turn started at or after the wake.
    fn settle_wake(&self, wake: &mut Option<Instant>) {
        let Some(at) = *wake else {
            return;
        };
        if let Some(started) = self.lead.turn_started().filter(|s| *s >= at) {
            *wake = None;
            self.wake_latency.record(started - at);
        }
    }

    /// The room and message of the newest request whose answer is still being written, for typing.
    pub(crate) async fn typing_room(&self) -> Option<(String, String)> {
        let name = self.name;
        let open = self.store.read(move |r| r.answers_open(name)).await.ok()?;
        open.into_iter()
            .rev()
            .find(|h| h.answer == "waiting")
            .map(|h| (h.room, h.message))
    }

    /// Reads finished answers from the lead's session file and stores them for posting, and after
    /// each answer the final text of every later turn OMP started by itself: the restart results
    /// owed to be posted after them, or `None` when no answer is open, followed or owed, so nothing
    /// is posted. `turn_over` is true when the lead's last turn ended and nothing started since,
    /// which the idle readback may not show yet. The first call of a run adds the done marks that
    /// a stop left owed on answers posted within the owed window.
    async fn store_answers(
        self: &Arc<Self>,
        turn_over: bool,
    ) -> Result<Option<Vec<HandoffRow>>, String> {
        let name = self.name;
        if !self.swept.load(Ordering::Acquire) {
            let since = now_ms() - OWED_WINDOW_MS;
            let owed = self
                .store
                .read(move |r| r.done_owed(name, since))
                .await
                .map_err(|e| e.to_string())?;
            for h in owed {
                self.mark_done(&h.room, &h.message);
            }
            self.swept.store(true, Ordering::Release);
        }
        let (open, restart_results) = self
            .store
            .read(move |r| Ok((r.answers_open(name)?, r.restart_results_pending(name)?)))
            .await
            .map_err(|e| e.to_string())?;
        // Lookups are kept while their request's answer is open.
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|m, _| open.iter().any(|h| h.message == *m));
        let newest = self
            .store
            .read(move |r| r.answer_newest(name, inbox::LEAD))
            .await
            .map_err(|e| e.to_string())?
            .filter(|h| self.later().ended.as_deref() != Some(h.message.as_str()));
        if open.is_empty() && newest.is_none() && restart_results.is_empty() {
            *self
                .reply_offsets
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = transcript::ReplyOffsets::default();
            return Ok(None);
        }
        let waiting: Vec<&HandoffRow> = open
            .iter()
            // A hand-off not yet confirmed by its receipt counts once its tag is in a user entry of
            // the session file: that entry is the confirmation itself.
            .filter(|h| h.answer == "waiting" && matches!(h.state.as_str(), "delivered" | "handed"))
            .collect();
        if let Some(snap) = self.lead.snapshot()
            && let Some(file) = snap.session_file.clone()
        {
            let settled = turn_over || snap.status == Status::Idle;
            let file = PathBuf::from(file);
            let metadata = std::fs::metadata(&file).ok();
            let worked = last_work(&snap, settled, metadata.as_ref());
            // The newest answered request's later turns: read again only when something changed.
            let length = metadata.map(|m| m.len());
            let later = newest.filter(|h| {
                let seen = &self.later().read;
                !matches!((seen, length), (Some((m, f, l, s)), Some(length))
                    if *m == h.message && *f == file && *l == length && *s == settled)
            });
            if !waiting.is_empty() || later.is_some() {
                let tags = waiting
                    .iter()
                    .copied()
                    .chain(later.as_ref())
                    .map(|h| tag(self.name, &h.room, &h.message))
                    .collect();
                let reading = Instant::now();
                let mut replies = transcript::read_replies(
                    file.clone(),
                    tags,
                    self.prefix(),
                    settled,
                    Arc::clone(&self.reply_offsets),
                )
                .await
                .map_err(|e| e.to_string())?;
                self.answer_latency.read.record(reading.elapsed());
                self.archived_replies(
                    &file,
                    waiting.iter().copied().chain(later.as_ref()),
                    &mut replies,
                )
                .await?;
                let later_reply = later.as_ref().and_then(|_| replies.pop());
                for (h, reply) in waiting.iter().zip(replies) {
                    self.settle_reply(h, reply, worked).await?;
                }
                if let (Some(h), Some(reply)) = (later, later_reply) {
                    self.later_turns(&h, reply).await?;
                    if let Some(length) = length {
                        self.later().read = Some((h.message, file, length, settled));
                    }
                }
            }
        }
        Ok(Some(restart_results))
    }

    /// A rollover can bind the successor before a relay reads the previous turn's final answer.
    /// Look up that request's recorded delivery rather than searching unrelated conversations.
    async fn archived_replies<'a>(
        &self,
        current: &std::path::Path,
        rows: impl Iterator<Item = &'a HandoffRow>,
        replies: &mut [Reply],
    ) -> Result<(), String> {
        if !replies
            .iter()
            .any(|r| matches!(r, Reply::NotFound | Reply::Pending))
        {
            return Ok(());
        }
        let (name, since) = (self.name, now_ms() - OWED_WINDOW_MS);
        let files = self
            .store
            .read(move |r| r.retired_answer_files(name, since))
            .await
            .map_err(|e| e.to_string())?;
        let mut groups: HashMap<&str, Vec<_>> = HashMap::new();
        for (row, reply) in rows
            .zip(replies)
            .filter(|(_, r)| matches!(r, Reply::NotFound | Reply::Pending))
        {
            if let Some(file) = files
                .get(&row.request_id)
                .filter(|file| std::path::Path::new(file) != current)
            {
                groups.entry(file).or_default().push((row, reply));
            }
        }
        for (file, group) in groups {
            let tags = group
                .iter()
                .map(|(row, _)| tag(self.name, &row.room, &row.message))
                .collect();
            let archived =
                transcript::read_replies(file.into(), tags, self.prefix(), true, Arc::default())
                    .await;
            match archived {
                Ok(archived) => {
                    for ((_, reply), mut found) in group.into_iter().zip(archived) {
                        if let Reply::Answer { open, .. } = &mut found {
                            *open = false;
                        }
                        if !matches!(found, Reply::NotFound | Reply::Pending) {
                            *reply = found;
                        }
                    }
                }
                Err(error) => log::warn(
                    "archived lead answer could not be read",
                    &[("error", &error)],
                ),
            }
        }
        Ok(())
    }

    /// The answers open now, the sources of `restart_results`, and the delivery state kept only for
    /// sources still being posted: what [`Pipeline::post_answers`] posts.
    async fn posting(
        &self,
        restart_results: &[HandoffRow],
    ) -> Result<(Vec<HandoffRow>, Vec<String>), String> {
        let name = self.name;
        let posting = self
            .store
            .read(move |r| r.answers_open(name))
            .await
            .map_err(|e| e.to_string())?;
        let restart_sources: Vec<String> = restart_results
            .iter()
            .map(|h| format!("{}{RESTART_RESULT_SUFFIX}", h.message))
            .collect();
        let still: HashSet<&str> = posting
            .iter()
            .filter(|h| h.answer == "posting")
            .map(|h| h.message.as_str())
            .chain(restart_sources.iter().map(String::as_str))
            .collect();
        keep_only(&self.stuck, &still);
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|m, _| still.contains(m.as_str()));
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|m, _| still.contains(m.as_str()));
        Ok((posting, restart_sources))
    }

    async fn handoff(&self, room: &str, message: &str) -> Result<Option<HandoffRow>, String> {
        let (name, room, message) = (self.name, room.to_string(), message.to_string());
        self.store
            .read(move |r| r.handoff(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    /// Whether the request `message` in `room` has a dispatched restart follow-up.
    async fn restart_result_allowed(&self, room: &str, message: &str) -> Result<bool, String> {
        let (name, room, message) = (self.name, room.to_string(), message.to_string());
        self.store
            .read(move |r| r.restart_result_allowed(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    /// The first answer stored in the outbox, so it is posted like an auto answer: `h` as it is
    /// being posted.
    async fn store_first_answer(
        &self,
        h: HandoffRow,
        parts: Vec<String>,
        text: &str,
        to: Option<&str>,
        files: Option<String>,
    ) -> Result<HandoffRow, String> {
        if let Some(to) = to {
            let target = Target {
                room: Some(to.to_string()),
                ..Target::default()
            };
            self.set_target(&h.message, &target);
        }
        let parts = parts
            .into_iter()
            .enumerate()
            .map(|(i, p)| (self.relay.nonce(&h.room, &h.message, i), p))
            .collect();
        self.stored_now(&h.message);
        self.store
            .relay(RelayWrite::Outbox {
                relay: self.name.into(),
                room: h.room.clone(),
                source: h.message.clone(),
                parts,
                to: to.map(str::to_string),
                files,
            })
            .await
            .map_err(|e| e.to_string())?;
        // Kept for the earlier-conversation lookup once the answer is stored, so a call repeated
        // after a failed store keeps it once.
        self.remember(&h.room, &format!("{}:answer", h.message), "lead", text)
            .await;
        Ok(HandoffRow {
            answer: "posting".into(),
            ..h
        })
    }

    /// What came of the first answer to `posting`, `count` parts, once they were tried.
    async fn first_answer_outcome(
        &self,
        posting: &HandoffRow,
        count: usize,
    ) -> Result<String, String> {
        let tag = tag(self.name, &posting.room, &posting.message);
        let now = self.handoff(&posting.room, &posting.message).await?;
        match now.map(|h| h.answer).as_deref() {
            Some("posted") => Ok(format!(
                "answer to {tag} posted as its reply ({count} part(s))"
            )),
            Some("dropped") => Err(format!("{tag} was deleted: nothing more posted")),
            Some("abandoned") => Err(format!(
                "answer to {tag} may not have been posted (uncertain): check before repeating it"
            )),
            _ if self.lookup(&posting.message).lock().await.waiting => Ok(format!(
                "answer to {tag} stored ({count} part(s)); it goes into the thread the work session being opened makes from it, after its kickoff, once that open is done: do not repeat it"
            )),
            _ => Ok(format!(
                "answer to {tag} stored ({count} part(s)); posting failed for now and is retried by itself: do not repeat it"
            )),
        }
    }

    /// A later answer stored as its own outbox entry (the request's message and a digest of its
    /// text) for the room the answer went to, unless it was stored already: the same text again
    /// posts only what is missing, also after a restart. With an `occurrence` (a timer's) the
    /// entry is that occurrence's, whatever the text: another occurrence is another follow-up, the
    /// same one a repeat.
    async fn store_follow_up(
        &self,
        h: HandoffRow,
        first: &[PartRow],
        parts: &[String],
        text: &str,
        answer: &LeadAnswer,
        files: Option<String>,
    ) -> Result<FollowUp, String> {
        let tag = tag(self.name, &h.room, &h.message);
        let suffix = if answer.restart_result {
            RESTART_RESULT_SUFFIX.to_string()
        } else {
            // Without an occurrence the digest is the text and files, as before; with one, the
            // occurrence alone (marked so no text can take its digest).
            let said = answer.occurrence.as_deref().map_or_else(
                || format!("{text}{}", files.as_deref().unwrap_or_default()),
                |occurrence| format!("\u{0}occurrence\u{0}{occurrence}"),
            );
            let digest = ring::digest::digest(&ring::digest::SHA256, said.as_bytes());
            format!(
                "~{}",
                crate::sys::hex(digest.as_ref().get(..6).unwrap_or_default())
            )
        };
        let source = format!("{}{suffix}", h.message);
        let stored = self.parts_of(&h.room, &source).await?;
        let dest = match (last_tried(&stored), answer.to.as_deref()) {
            (Some(part), named) => {
                // The same follow-up again goes only where it went.
                let went = placed(part, &h.room).map(str::to_string);
                if let Some(named) = named {
                    same_room(&tag, named, went.as_deref().unwrap_or(&h.room))?;
                }
                went
            }
            // A room named now goes first, the request's own room included.
            (None, Some(named)) => (named != h.room).then(|| named.to_string()),
            (None, None) => self.answer_went(&h, first).await.map_err(|why| {
                format!("where the answer to {tag} went cannot be read now ({why}): try again, or name the room")
            })?,
        };
        if stored.is_empty() {
            let parts = parts
                .iter()
                .enumerate()
                .map(|(i, p)| (self.relay.nonce(&h.room, &source, i), p.clone()))
                .collect();
            self.store
                .relay(RelayWrite::Outbox {
                    relay: self.name.into(),
                    room: h.room.clone(),
                    source: source.clone(),
                    parts,
                    // Stored with its room, the request's own included: a follow-up never looks
                    // the answer room up again.
                    to: Some(dest.unwrap_or_else(|| h.room.clone())),
                    files,
                })
                .await
                .map_err(|e| e.to_string())?;
            // Kept for the earlier-conversation lookup like the answer, once (DISC-IN req. 55).
            self.remember(
                &h.room,
                &format!("{}:answer{suffix}", h.message),
                "lead",
                text,
            )
            .await;
        } else if stored.iter().all(|p| p.state == "confirmed") {
            return Ok(FollowUp::Posted(format!(
                "this follow-up to {tag} is already posted: nothing posted again"
            )));
        } else if stored.iter().any(|p| p.state == "dropped") {
            return Err(unsure(&tag));
        }
        let posting = HandoffRow {
            answer: "posting".into(),
            ..h
        };
        Ok(FollowUp::Stored(posting, source))
    }

    /// What came of the follow-up `source` to `posting` once its parts were tried; `settles` when
    /// it answers a request let go after an answer of uncertain outcome.
    async fn follow_up_outcome(
        &self,
        posting: &HandoffRow,
        source: &str,
        settles: bool,
    ) -> Result<String, String> {
        let tag = tag(self.name, &posting.room, &posting.message);
        let now = self.parts_of(&posting.room, source).await?;
        if now.is_empty() {
            return Err(format!(
                "the follow-up to {tag} was no longer pending when it was stored"
            ));
        }
        let out = now.iter().filter(|p| p.state == "confirmed").count();
        if out == now.len() {
            // A request let go after an answer of uncertain outcome is answered now.
            if settles {
                self.store
                    .relay(RelayWrite::Answer {
                        relay: self.name.into(),
                        room: posting.room.clone(),
                        message: posting.message.clone(),
                        answer: "posted".into(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(format!("follow-up to {tag} posted ({out} part(s))"))
        } else if now.iter().any(|p| p.state == "dropped") {
            Err(unsure(&tag))
        } else {
            Err(format!(
                "follow-up to {tag}: {out} of {} part(s) posted; repeating the same text with no room posts only what is missing",
                now.len()
            ))
        }
    }

    /// The room the answer to `h` went to, from its stored parts: the room its last confirmed part
    /// was posted in (`None` for the request's room); with no part out, the room its parts were
    /// last tried in or are stored for; with none, where an answer would go now.
    async fn answer_went(
        &self,
        h: &HandoffRow,
        first: &[PartRow],
    ) -> Result<Option<String>, String> {
        let saved = first
            .iter()
            .rev()
            .find(|p| p.state == "confirmed")
            .or_else(|| first.iter().rev().find(|p| p.destination.is_some()));
        match saved {
            Some(part) => Ok(placed(part, &h.room).map(str::to_string)),
            None => self.answer_room(&h.room, &h.message).await,
        }
    }

    /// Stores what one read found for `h`, a request to the lead. With no answer it stops waiting
    /// only once both its hand-off and the lead's last work (`worked`) are older than the owed
    /// window: while a turn runs, an unfinished turn (`Pending`) and a request still queued behind
    /// it (`NotFound`) keep waiting, and a request queued behind it keeps the window after the turn
    /// ends to reach the transcript (DISC-OUT req. 21-22). A request a later one joined in its turn
    /// is answered by that turn's final message, posted as the later one's reply: it is settled as
    /// posted with its done mark, so nothing reminds the lead of it.
    async fn settle_reply(
        self: &Arc<Self>,
        h: &HandoffRow,
        reply: Reply,
        worked: Option<i64>,
    ) -> Result<(), String> {
        let answer = |answer: &str| RelayWrite::Answer {
            relay: self.name.into(),
            room: h.room.clone(),
            message: h.message.clone(),
            answer: answer.into(),
        };
        match reply {
            Reply::Answer { text, more, .. } => match self.relay.parts(&secrets::mask(&text)) {
                Ok(parts) => {
                    self.remember(&h.room, &format!("{}:answer", h.message), "lead", &text)
                        .await;
                    let parts = parts
                        .into_iter()
                        .enumerate()
                        .map(|(i, p)| (self.relay.nonce(&h.room, &h.message, i), p))
                        .collect();
                    self.stored_now(&h.message);
                    self.store
                        .relay(RelayWrite::Outbox {
                            relay: self.name.into(),
                            room: h.room.clone(),
                            source: h.message.clone(),
                            parts,
                            to: None,
                            files: None,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    self.store_later(h, &more).await?;
                }
                Err(why) => {
                    log::warn(
                        "answer not posted",
                        &[("message", &h.message), ("reason", &why)],
                    );
                    self.store
                        .relay(answer("abandoned"))
                        .await
                        .map_err(|e| e.to_string())?;
                }
            },
            Reply::Joined => {
                self.store
                    .relay(answer("posted"))
                    .await
                    .map_err(|e| e.to_string())?;
                self.mark_done(&h.room, &h.message);
            }
            // With the lead idle that long, `Pending` is a turn that ended without an answer and
            // `NotFound` a request that never reached this transcript (another session file, or
            // outside the part read): neither waits on work still running. A request handed for an
            // `answer` call (21a) takes no turn text, also when the lead now runs with "final".
            Reply::NotFound | Reply::Pending | Reply::Tool => {
                let since = worked.map_or(h.created_ms, |w| w.max(h.created_ms));
                if now_ms() - since > OWED_WINDOW_MS {
                    self.store
                        .relay(answer("abandoned"))
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn later(&self) -> MutexGuard<'_, LaterTurns> {
        self.later.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows the newest answered request: its later turns not stored yet are stored, until an
    /// input ends them or the request leaves the session file. A turn still running after the
    /// answer (`Pending`: its final message not written yet) ends nothing.
    async fn later_turns(&self, h: &HandoffRow, reply: Reply) -> Result<(), String> {
        let ended = match reply {
            Reply::Answer { more, open, .. } => {
                self.store_later(h, &more).await?;
                !open
            }
            Reply::Pending => false,
            // A request handed for an `answer` call (21a) has no later turns to post.
            Reply::NotFound | Reply::Joined | Reply::Tool => true,
        };
        if ended {
            self.later().ended = Some(h.message.clone());
        }
        Ok(())
    }

    /// Stores the final text of each later turn of `h` (DISC-OUT req. 21) not stored yet, as its
    /// own parts after those already stored: posted after the answer where it went, never as the
    /// reply, settling nothing. A turn the outgoing checks refuse is skipped.
    async fn store_later(&self, h: &HandoffRow, more: &[String]) -> Result<(), String> {
        if more.is_empty() {
            return Ok(());
        }
        let stored = self.parts_of(&h.room, &h.message).await?;
        let (Some(last), Some(done)) = (stored.last(), stored.iter().map(|p| p.turn).max()) else {
            return Ok(());
        };
        let mut start = last.idx + 1;
        let done = usize::try_from(done).unwrap_or(usize::MAX);
        for (turn, text) in (1..).zip(more).skip(done) {
            let split = match self.relay.parts(&secrets::mask(text)) {
                Ok(split) => split,
                Err(why) => {
                    let mut later = self.later();
                    if !matches!(&later.refused, Some((m, t)) if *m == h.message && *t == turn) {
                        log::warn(
                            "later turn not posted",
                            &[("message", &h.message), ("turn", &turn), ("reason", &why)],
                        );
                        later.refused = Some((h.message.clone(), turn));
                    }
                    continue;
                }
            };
            self.remember(
                &h.room,
                &format!("{}:answer:{turn}", h.message),
                "lead",
                text,
            )
            .await;
            let parts: Vec<(String, String)> = (start..)
                .zip(split)
                .map(|(idx, p)| {
                    let idx = usize::try_from(idx).unwrap_or(usize::MAX);
                    (self.relay.nonce(&h.room, &h.message, idx), p)
                })
                .collect();
            let count = i64::try_from(parts.len()).unwrap_or(i64::MAX);
            self.store
                .relay(RelayWrite::Continue {
                    relay: self.name.into(),
                    room: h.room.clone(),
                    source: h.message.clone(),
                    turn: i64::try_from(turn).unwrap_or(i64::MAX),
                    start,
                    parts,
                })
                .await
                .map_err(|e| e.to_string())?;
            start = start.saturating_add(count);
        }
        Ok(())
    }

    /// Where the parts of `source` (the answer to `h`, or a follow-up) go: resume from the last
    /// attempted or confirmed destination, never a fresh lookup after a post. Parts stored for
    /// another room go there (DISC-OUT req. 21a).
    async fn target(
        &self,
        h: &HandoffRow,
        source: &str,
        parts: &[PartRow],
    ) -> Result<Target, String> {
        // Local receipts reply in their admitted room even if a lead answer elsewhere has the
        // same source ID (Telegram message IDs are chat-local).
        if h.target == SUPERKIT_TARGET {
            return Ok(Target::default());
        }
        let known = self
            .targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(source)
            .cloned();
        if let Some(target) = known {
            return Ok(target);
        }
        let saved = parts
            .iter()
            .rev()
            .find_map(|part| part.destination.as_deref());
        let room = match saved {
            Some(room) => (room != h.room).then(|| room.to_string()),
            None => self.answer_room(&h.room, &h.message).await?,
        };
        // A pending part pinned to the channel after a confirmed thread part is the first moved
        // reply. The note was attempted before its destination was committed.
        let moved_from = if room.is_none() {
            parts
                .iter()
                .rev()
                .find(|part| part.state == "confirmed")
                .and_then(|part| part.destination.as_ref())
                .filter(|previous| previous.as_str() != h.room)
                .cloned()
        } else {
            None
        };
        let target = Target {
            room,
            noted: moved_from.is_some(),
            moved_from,
        };
        if let Some(room) = &target.room {
            log::info(
                "the answer goes to the room bound to its request",
                &[("message", &h.message), ("room", room)],
            );
        }
        self.set_target(source, &target);
        Ok(target)
    }

    async fn parts_of(&self, room: &str, source: &str) -> Result<Vec<PartRow>, String> {
        let (name, room, source) = (self.name, room.to_string(), source.to_string());
        self.store
            .read(move |r| r.parts(name, &room, &source))
            .await
            .map_err(|e| e.to_string())
    }

    fn lookup(&self, source: &str) -> Lookup {
        Arc::clone(
            self.lookups
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(source.to_string())
                .or_default(),
        )
    }

    /// The answer room of a new answer to `source` in `room`; typing and posting share it, so they
    /// agree. A found room (or none) is kept for the request. A failed lookup is `Err` and is
    /// tried again on a later call, until [`LOOKUP_TRIES`] lookups failed: then the answer stays
    /// in `room`.
    ///
    /// When Cataly takes work threads (`[cataly] work_threads = "cataly"`) it speaks for the work
    /// there, so the thread a work session made from the request takes the answer like any thread
    /// started from it ([`Self::made_room`]), also over a lookup kept from before it was made.
    pub(crate) async fn answer_room(
        &self,
        room: &str,
        source: &str,
    ) -> Result<Option<String>, String> {
        let lookup = self.lookup(source);
        let mut state = lookup.lock().await;
        state.waiting = false;
        let cataly_threads = self.config.borrow().lead_takes_lane_threads();
        if cataly_threads && let Some(thread) = self.made_room(&mut state, room, source).await? {
            return Ok(Some(thread));
        }
        let looked = !state.settled;
        if looked {
            let looking = Instant::now();
            let found = self.relay.answer_room(room, source).await;
            self.answer_latency.room.record(looking.elapsed());
            match found {
                Ok(found) => {
                    state.settled = true;
                    state.room = found;
                }
                Err(why) => {
                    state.failed += 1;
                    if state.failed < LOOKUP_TRIES {
                        log::warn(
                            "answer room lookup failed; looking again on a later round",
                            &[("message", &source), ("reason", &why)],
                        );
                        return Err(why);
                    }
                    log::warn(
                        "answer room lookup failed again; the answer is a reply in the request's room",
                        &[
                            ("message", &source),
                            ("tries", &state.failed),
                            ("reason", &why),
                        ],
                    );
                    state.settled = true;
                }
            }
        }
        if cataly_threads {
            // An open that began while the lookup ran: its thread, or the wait for its kickoff.
            if looked && let Some(thread) = self.made_room(&mut state, room, source).await? {
                return Ok(Some(thread));
            }
        } else if let Some(thread) = &state.room
            && self
                .lanes
                .claims_thread(self.name, thread, room, source)
                .await
        {
            // Typing, or the answer while lane.open creates the thread, can find the thread before
            // the lane's record claims it. The kickoff stays first there and the lead's pointer
            // stays visible in the channel.
            state.room = None;
        }
        Ok(state.room.clone())
    }

    /// With Cataly taking work threads: the thread a work session made from the request `source`
    /// in `room` and started from it, kept for the request (`Some`). While the open making it
    /// runs and has its kickoff still to post there (or the thread is not made yet), the answer
    /// waits: `Err`, which counts as no failed lookup. Anything else is left to the lookup (`None`):
    /// no such thread, or one made beside the request (a forum post, a thread beside a thread's
    /// message), which never takes the answer.
    async fn made_room(
        &self,
        state: &mut LookupState,
        room: &str,
        source: &str,
    ) -> Result<Option<String>, String> {
        match self.lanes.made_thread(self.name, room, source).await {
            MadeThread::Opening(thread)
                if thread
                    .as_deref()
                    .is_none_or(|t| self.relay.started_from(t, source)) =>
            {
                state.waiting = true;
                Err(
                    "the work session making its thread from the request is still being opened"
                        .into(),
                )
            }
            MadeThread::Made(thread) if self.relay.started_from(&thread, source) => {
                state.settled = true;
                state.room = Some(thread.clone());
                Ok(Some(thread))
            }
            MadeThread::Opening(_) | MadeThread::Made(_) | MadeThread::None => Ok(None),
        }
    }

    /// Where the answer to `source` in `room` goes when that was looked up already (the room bound
    /// to it, else `room`); `None` while it is not (or a lookup runs).
    pub(crate) fn known_answer_room(&self, room: &str, source: &str) -> Option<String> {
        let lookup = self.lookup(source);
        let state = lookup.try_lock().ok()?;
        state
            .settled
            .then(|| state.room.clone().unwrap_or_else(|| room.to_string()))
    }

    /// Marks a delivery stuck; true the first time, so it is logged once (DISC-OUT req. 27).
    fn first_stuck(&self, source: &str) -> bool {
        self.stuck
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(source.to_string())
    }

    fn set_target(&self, source: &str, target: &Target) {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(source.to_string(), target.clone());
    }

    /// Starts the clock of an answer about to be stored.
    fn stored_now(&self, source: &str) {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(source.to_string(), Instant::now());
    }

    /// Stores the confirmation, then stops the first-part latency clock for a lead answer.
    async fn record_posted_part(
        &self,
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        remote: String,
        linked: bool,
    ) -> Result<(), String> {
        self.store
            .relay(RelayWrite::PartDone {
                relay: self.name.into(),
                room: h.room.clone(),
                source: source.into(),
                idx: part.idx,
                remote,
                linked,
            })
            .await
            .map_err(|e| e.to_string())?;
        if h.target == SUPERKIT_TARGET || part.turn != 0 || part.idx != 0 {
            return Ok(());
        }
        let stored = self
            .stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(source);
        if let Some(at) = stored {
            self.answer_latency.first_part.record(at.elapsed());
        }
        Ok(())
    }

    /// Posts the note pointing back to the room the rest of the answer to `h` moved from
    /// ([`Relay::moved_note`]): its own message with its own nonce, tried once per delivery and
    /// never in the place of a part, so no part's text changes and a failed note holds nothing up.
    async fn post_moved_note(&self, h: &HandoffRow, source: &str, target: &mut Target) {
        target.noted = true;
        self.set_target(source, target);
        let Some(note) = target
            .moved_from
            .as_deref()
            .and_then(|from| self.relay.moved_note(from))
        else {
            return;
        };
        let nonce = self.relay.nonce(&h.room, &format!("{source}~moved"), 0);
        let outcome = self.relay.post(&h.room, None, &note, &nonce).await;
        if !matches!(outcome, PartOutcome::Posted { .. }) {
            log::warn(
                "note on the moved answer not posted; the rest goes on",
                &[
                    ("message", &h.message),
                    ("outcome", &format!("{outcome:?}")),
                ],
            );
        }
    }

    /// A follow-up has no hand-off of its own; retain the uncertain answer or end that
    /// follow-up's parts so neither a handling round nor a repeated call can replay them.
    async fn record_uncertain_answer(&self, h: &HandoffRow, source: &str) -> Result<(), String> {
        if source != h.message {
            return self.drop_answer(&h.room, source).await;
        }
        self.store
            .relay(RelayWrite::Answer {
                relay: self.name.into(),
                room: h.room.clone(),
                message: source.to_string(),
                answer: "abandoned".into(),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    async fn drop_answer(&self, room: &str, source: &str) -> Result<(), String> {
        self.store
            .relay(RelayWrite::Answer {
                relay: self.name.into(),
                room: room.into(),
                message: source.into(),
                answer: "dropped".into(),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// A follow-up as [`Core::store_follow_up`] leaves it.
enum FollowUp {
    /// Stored and to be posted under its source (the second field): its request's hand-off as it
    /// is being posted.
    Stored(HandoffRow, String),
    /// Posted in whole already: nothing is posted again.
    Posted(String),
}

/// The tag that names a request of the relay `relay` in the envelope and the session file.
fn tag(relay: &str, room: &str, message: &str) -> String {
    format!("[{relay} {room}/{message}]")
}

/// The text the lead receives from the relay `relay` (DISC-IN req. 35-38): the tag and the owner's
/// authenticated origin, data lines the owner did not write, attachments, then the owner's own
/// words quoted.
pub(crate) fn envelope(relay: &str, inbound: &Inbound) -> String {
    let mut text = format!(
        "{}{} (authenticated), room {}",
        tag(relay, &inbound.room, &inbound.message),
        transcript::REQUEST_FROM_OWNER,
        inbound.room
    );
    if let Some(parent) = &inbound.parent {
        let _ = write!(text, " (a thread of {parent})");
    }
    for line in &inbound.data {
        text.push_str("\n[data] ");
        text.push_str(line);
    }
    for line in &inbound.attachments {
        text.push_str("\n[file] ");
        text.push_str(line);
    }
    text.push_str("\nThe owner wrote:\n");
    text.push_str(&super::discord::types::quote(&inbound.text));
    text
}

/// `Err` when a repeated answer names a room other than the one it `went` to.
fn same_room(tag: &str, named: &str, went: &str) -> Result<(), String> {
    if named == went {
        return Ok(());
    }
    Err(format!(
        "this answer to {tag} already went to {went}: repeat it naming that room, or with no room; nothing posted"
    ))
}

/// A follow-up whose outcome is unknown (no enforced nonce) or whose request was deleted.
fn unsure(tag: &str) -> String {
    format!(
        "this follow-up to {tag} may be posted, in part or whole (its outcome was uncertain, or the request was deleted): check the room before posting it again; nothing is posted again"
    )
}

/// When the lead last worked (ms): now while its turn runs or waits on a dialog, else the last
/// write to its session file, which ended its last turn. Nothing is kept, so a restart neither
/// loses the time nor gives an untouched transcript a fresh window.
fn last_work(snap: &Snapshot, settled: bool, file: Option<&std::fs::Metadata>) -> Option<i64> {
    if !settled && snap.in_turn() {
        return Some(now_ms());
    }
    file.and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|t| i64::try_from(t.as_millis()).ok())
}

/// The room other than the request's `room` a stored part names: where it was posted or last
/// tried, or (untried) the room it is stored for; `None` for the request's room.
fn placed<'a>(part: &'a PartRow, room: &str) -> Option<&'a str> {
    part.destination.as_deref().filter(|d| *d != room)
}

/// The last of `parts` with a destination (tried there, or stored for it): where the rest of them
/// go, as `target` reads it after a restart. A part moved from a closed thread changes it.
fn last_tried(parts: &[PartRow]) -> Option<&PartRow> {
    parts.iter().rev().find(|p| p.destination.is_some())
}

/// Keeps only the sources still being posted: a delivery that finished or was given up leaves no
/// entry behind.
fn keep_only(stuck: &Mutex<HashSet<String>>, still: &HashSet<&str>) {
    stuck
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|m| still.contains(m.as_str()));
}

/// Whether the answer is posted once its parts up to `idx` are: none of the answer's parts after it
/// is still pending. A later turn's parts follow the answer and never hold up its done mark.
fn answered(parts: &[PartRow], idx: i64) -> bool {
    !parts
        .iter()
        .any(|p| p.idx > idx && p.state == "pending" && p.turn == 0)
}

/// With `[lead] lane_threads = "lead"`, the line added to the lead's request in a lane's thread:
/// the lane that owns it, or why none does (the claimants).
fn lane_line(owner: Result<String, String>) -> String {
    match owner {
        Ok(key) => format!(
            "\n[work session] This room is the thread of work session {key}: answer the owner here and pass \
             its part on with op work.send of the cataly tool (cataly_lead in an older session)."
        ),
        Err(why) => format!("\n[work session] In this room {why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_deliveries_are_forgotten_once_settled() {
        let stuck = Mutex::new(HashSet::new());
        for n in 0..1000 {
            let message = format!("m{n}");
            stuck.lock().unwrap().insert(message.clone());
            keep_only(&stuck, &HashSet::from([message.as_str()]));
        }
        assert_eq!(stuck.lock().unwrap().len(), 1);
        keep_only(&stuck, &HashSet::new());
        assert!(stuck.lock().unwrap().is_empty());
    }

    fn part(idx: i64, turn: i64) -> PartRow {
        PartRow {
            idx,
            text: String::new(),
            nonce: format!("n{idx}"),
            destination: None,
            state: "pending".into(),
            uncertain: false,
            retry_done: false,
            attempted_ms: None,
            turn,
            files: None,
        }
    }

    #[test]
    fn the_done_mark_never_waits_behind_a_later_turn() {
        let parts = [part(0, 0), part(1, 0), part(2, 1), part(3, 2)];
        assert!(!answered(&parts, 0), "the answer's second part is pending");
        assert!(answered(&parts, 1), "only later turns are still to post");
        assert!(answered(&parts, 2));
    }

    fn key(message: &str) -> Key {
        ("C1".to_string(), message.to_string())
    }

    fn row(message: &str) -> QueueRow {
        QueueRow {
            room: "C1".into(),
            message: message.into(),
            seq: 1,
            parent: None,
            position_at: 0,
            raw: String::new(),
            created_ms: 0,
        }
    }

    fn stored(message: &str) -> QueueKey {
        QueueKey {
            room: "C1".into(),
            message: message.into(),
            seq: 1,
        }
    }

    /// The race: a live arrival commits and a round finds the message queued before the arrival
    /// settles. That round waits; the next takes the read time, and no entry is left.
    #[test]
    fn a_round_ahead_of_the_arrival_waits_and_keeps_the_read_time() {
        let mut live = LiveMessages::default();
        for n in 0..1000 {
            let at = Instant::now();
            let k = key(&format!("m{n}"));
            assert!(live.begin(k.clone(), at));
            assert_eq!(live.take(&k), Err(Committing), "the round waits");
            live.settle(&k, true);
            assert_eq!(live.take(&k), Ok(Some(at)));
        }
        assert!(live.0.is_empty());
        // The usual order keeps it too.
        let at = Instant::now();
        assert!(live.begin(key("m"), at));
        live.settle(&key("m"), true);
        assert_eq!(live.take(&key("m")), Ok(Some(at)));
        assert_eq!(live.take(&key("m")), Ok(None));
        assert!(live.0.is_empty());
    }

    #[test]
    fn no_live_entry_outlives_its_message() {
        let at = Instant::now();
        let mut live = LiveMessages::default();
        // Not queued by this read (a duplicate, already handled, a full queue, a store failure).
        assert!(live.begin(key("dup"), at));
        live.settle(&key("dup"), false);
        // Cancelled before its commit told.
        assert!(live.begin(key("cancelled"), at));
        live.abandon(&key("cancelled"));
        assert!(live.0.is_empty());
        // A second read of a message still waiting adds nothing and keeps the first read time.
        assert!(live.begin(key("again"), at));
        live.settle(&key("again"), true);
        assert!(!live.begin(key("again"), at + std::time::Duration::from_millis(5)));
        assert_eq!(live.take(&key("again")), Ok(Some(at)));
        // Decision 15: the round takes the early item before the commit settles, cancelled or not.
        for cancelled in [false, true] {
            assert!(live.begin(key("early"), at));
            live.early(&key("early"), row("early"));
            assert_eq!(live.early_rows(&[]).len(), 1);
            assert_eq!(live.early_rows(&[stored("early")]), Vec::<QueueRow>::new());
            if cancelled {
                live.abandon(&key("early"));
            }
            assert_eq!(live.take(&key("early")), Ok(Some(at)));
            if !cancelled {
                live.settle(&key("early"), true);
            }
        }
        assert!(live.0.is_empty());
        // Queued, then gone from the queue without a hand-off (out of scope, a reset): the next
        // round forgets it, but not one queued after that round read its queue.
        assert!(live.begin(key("dropped"), at));
        live.settle(&key("dropped"), true);
        assert!(live.begin(key("kept"), at));
        live.settle(&key("kept"), true);
        let queued = live.queued();
        assert!(live.begin(key("late"), at));
        live.settle(&key("late"), true);
        live.prune(&queued, &[stored("kept")]);
        assert_eq!(live.take(&key("dropped")), Ok(None));
        assert_eq!(live.take(&key("kept")), Ok(Some(at)));
        assert_eq!(live.take(&key("late")), Ok(Some(at)));
        assert!(live.0.is_empty());
    }
}
