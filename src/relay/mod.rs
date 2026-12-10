//! Relays (DESIGN 5.1): one trait per chat platform and one shared pipeline. A relay normalises what
//! it receives into an [`Inbound`] owner message (MSG-01) after its owner gate (MSG-02); everything
//! after that is shared ([`pipeline`], [`intake`]): the durable arrival queue, hand-off to the lead
//! through its inbox, the read mark, the owed reply, the answer posted as a reply in parts, the
//! optional channel facts and earlier-conversation lines ([`context`]), and fencing a room when a
//! hand-off failed; one in doubt is given up, the lead told, and the room goes on (DESIGN 9.3).
//! Discord, Telegram and Slack implement the same [`Relay`] trait.

pub(crate) mod context;
pub(crate) mod discord;
pub(crate) mod http;
pub(crate) mod intake;
pub(crate) mod pipeline;
pub(crate) mod slack;
pub(crate) mod stop;
pub(crate) mod superkit;
pub(crate) mod telegram;
pub(crate) mod text;

use crate::lanes::BoxFut;

/// One admitted message, normalised (MSG-01; DISC-IN req. 35-39).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inbound {
    pub(crate) room: String,
    /// The watched parent of a followed thread.
    pub(crate) parent: Option<String>,
    pub(crate) message: String,
    /// Orders messages within the room.
    pub(crate) seq: i64,
    pub(crate) reply_to: Option<String>,
    /// The owner's own text, exactly.
    pub(crate) text: String,
    /// Lines the owner did not write (reply context): passed as data, never as the request
    /// (OPC-08, OPC-11).
    pub(crate) data: Vec<String>,
    /// One line per attachment.
    pub(crate) attachments: Vec<String>,
    /// No reference, no forward, no attachment (DISC-IN req. 39).
    pub(crate) plain: bool,
    /// The platform author is the configured human owner, not just a permitted participant.
    pub(crate) authenticated_owner: bool,
    /// An edit of an earlier message, including edited content returned by history reads.
    /// An edit is never a stop word (DISC-IN req. 43a).
    pub(crate) edited: bool,
    /// The same message with expiring URL parts removed, for the hand-off digest (DISC-IN req. 47).
    pub(crate) stable: String,
}

/// How posting one part ended (MSG-05; DISC-OUT req. 5-6, 16, 26).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PartOutcome {
    /// Created; `linked` when it is a confirmed reply to the requested message.
    Posted { id: String, linked: bool },
    /// The message to reply to no longer exists: nothing more is posted for it.
    SourceGone,
    /// Nothing was created.
    Rejected(String),
    /// Nothing was created and the room takes no posts from the bot: it is gone, locked or out of
    /// reach (Discord: 403, unknown channel, archived thread).
    Closed(String),
    /// It may exist; a part with a deterministic enforced nonce may be posted again.
    Uncertain(String),
}

/// What a relay knows about one room, for the channel facts line (DISC-IN req. 53).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) name: Option<String>,
    pub(crate) topic: Option<String>,
    /// A direct conversation with the owner.
    pub(crate) dm: bool,
}

/// One chat platform (DESIGN 5.1).
pub(crate) trait Relay: Send + Sync + 'static {
    /// Store key and envelope label: `discord`, `telegram`, `slack`.
    const NAME: &'static str;
    /// A part whose post ended uncertain may be posted again: the platform enforces the nonce
    /// (Discord). Elsewhere an uncertain part is never repeated (MSG req. 8, DESIGN 5.1).
    const REPEATABLE: bool;
    /// A live message is never received live again once the hub restarts: one whose arrival did
    /// not commit before a crash comes back only through the catch-up read, as a message not read
    /// live, so the lead's transcript is searched before any send (Discord: a new Gateway session
    /// replays nothing). The round may then hand it off while its arrival commits (decision 15).
    /// Telegram and Slack redeliver what was not acknowledged as live messages: they commit first.
    const LIVE_ONCE: bool;
    /// A first part refused in the answer room ([`Relay::answer_room`]) is posted as the linked
    /// reply in the request's room instead (Discord). Slack's answer room is the thread that reply
    /// would open anyway, and a refusal there is mostly a rate limit: it keeps the room and retries.
    const REFUSED_FALLBACK: bool = true;
    /// The room's position proves that older arrivals are already handled. Slack can redeliver
    /// an unadmitted older message after a newer one; it needs a queue or hand-off record instead.
    const POSITION_DEDUPE: bool = true;

    /// The answer text as the parts this platform takes (outgoing checks applied, tables rendered,
    /// split at its limit), or why it cannot be posted.
    fn parts(&self, text: &str) -> Result<Vec<String>, String>;

    /// The deterministic nonce of part `index` of the reply to `source` in `room`.
    fn nonce(&self, room: &str, source: &str, index: usize) -> String;

    /// The queued raw message as the normalised owner message (MSG-01).
    fn normalise(&self, row: &crate::store::relay::QueueRow) -> Result<Inbound, String>;

    /// Recognizes local control text after the transport admitted and normalized a message.
    fn superkit_command(
        &self,
        row: &crate::store::relay::QueueRow,
        inbound: &Inbound,
    ) -> Option<superkit::Command> {
        superkit::Command::message(self.control_text(row, &inbound.text)?, None)
    }

    /// The message's own text without an address to this bot, when the relay uses one.
    /// `None` means the text cannot establish authority for either form of control.
    fn control_text<'a>(
        &self,
        _row: &crate::store::relay::QueueRow,
        text: &'a str,
    ) -> Option<&'a str> {
        Some(text)
    }

    /// When the platform says the queued message was first sent, in epoch milliseconds (an edit
    /// keeps the time of the message it edits); `None` when it does not say.
    fn sent_ms(&self, row: &crate::store::relay::QueueRow) -> Option<i64>;

    /// Another room bound to `source` that takes the whole answer to it instead of a reply in `room`
    /// (Discord: the thread started from that message). `None` keeps the reply in `room`; `Err`
    /// when the lookup failed for now, which the pipeline asks again a bounded number of times.
    fn answer_room(
        &self,
        _room: &str,
        _source: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send {
        async { Ok(None) }
    }

    /// Whether `thread`, a work session's thread made from the message `source`, is the thread
    /// started from it that may take the answer to it ([`Relay::answer_room`]), known without a
    /// lookup. False (the default) leaves it to the lookup.
    fn started_from(&self, _thread: &str, _source: &str) -> bool {
        false
    }

    /// A short message posted in the request's room just before the rest of an answer begun in
    /// the bound room `from` continues there, pointing back to it; `None` posts none. It is its
    /// own message, so no part's text ever changes with where it goes.
    fn moved_note(&self, _from: &str) -> Option<String> {
        None
    }

    /// Posts one part; the first part of an answer replies to `reply_to`.
    fn post(
        &self,
        room: &str,
        reply_to: Option<&str>,
        text: &str,
        nonce: &str,
    ) -> impl Future<Output = PartOutcome> + Send;

    /// Posts one part carrying the files at `paths` (a lead answer's, EVR req. 68), read now;
    /// those that fail their checks now are left out and named under `text`. Only Discord takes
    /// files, and the lead's tool names none elsewhere.
    fn post_files(
        &self,
        _room: &str,
        _text: &str,
        _nonce: &str,
        _paths: &[String],
    ) -> impl Future<Output = PartOutcome> + Send {
        async { PartOutcome::Rejected(format!("{} takes no files", Self::NAME)) }
    }

    /// Adds the seen mark to an admitted message (MSG-04).
    fn seen(&self, room: &str, message: &str) -> impl Future<Output = Result<(), String>> + Send;

    /// Replaces the seen mark with the done mark once the request's answer was posted (MSG-04):
    /// the done mark first, then the seen mark removed, so the request never shows neither.
    fn done(&self, room: &str, message: &str) -> impl Future<Output = Result<(), String>> + Send;

    /// Shows that an answer is being written; relays without such a signal say so.
    fn typing(&self, room: &str) -> impl Future<Output = Result<(), String>> + Send;

    /// The room's name, topic and kind, one bounded lookup (DISC-IN req. 53).
    fn facts(&self, room: &str) -> impl Future<Output = Result<Facts, String>> + Send;
}

/// The calls a relay's pipeline makes of it away from posting an answer's parts, behind one vtable,
/// so the code that makes them is built once for every relay ([`pipeline::Core`]). Each call is
/// the [`Relay`] method of the same name.
pub(crate) trait AnyRelay: Send + Sync {
    fn parts(&self, text: &str) -> Result<Vec<String>, String>;

    fn nonce(&self, room: &str, source: &str, index: usize) -> String;

    fn sent_ms(&self, row: &crate::store::relay::QueueRow) -> Option<i64>;

    fn control_text<'a>(
        &self,
        row: &crate::store::relay::QueueRow,
        text: &'a str,
    ) -> Option<&'a str>;

    fn answer_room<'a>(
        &'a self,
        room: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, String>>;

    fn started_from(&self, thread: &str, source: &str) -> bool;

    fn moved_note(&self, from: &str) -> Option<String>;

    fn post<'a>(
        &'a self,
        room: &'a str,
        reply_to: Option<&'a str>,
        text: &'a str,
        nonce: &'a str,
    ) -> BoxFut<'a, PartOutcome>;

    fn seen<'a>(&'a self, room: &'a str, message: &'a str) -> BoxFut<'a, Result<(), String>>;

    fn done<'a>(&'a self, room: &'a str, message: &'a str) -> BoxFut<'a, Result<(), String>>;

    fn facts<'a>(&'a self, room: &'a str) -> BoxFut<'a, Result<Facts, String>>;
}

impl<R: Relay> AnyRelay for R {
    fn parts(&self, text: &str) -> Result<Vec<String>, String> {
        Relay::parts(self, text)
    }

    fn nonce(&self, room: &str, source: &str, index: usize) -> String {
        Relay::nonce(self, room, source, index)
    }

    fn sent_ms(&self, row: &crate::store::relay::QueueRow) -> Option<i64> {
        Relay::sent_ms(self, row)
    }

    fn control_text<'a>(
        &self,
        row: &crate::store::relay::QueueRow,
        text: &'a str,
    ) -> Option<&'a str> {
        Relay::control_text(self, row, text)
    }

    fn answer_room<'a>(
        &'a self,
        room: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, String>> {
        Box::pin(Relay::answer_room(self, room, source))
    }

    fn started_from(&self, thread: &str, source: &str) -> bool {
        Relay::started_from(self, thread, source)
    }

    fn moved_note(&self, from: &str) -> Option<String> {
        Relay::moved_note(self, from)
    }

    fn post<'a>(
        &'a self,
        room: &'a str,
        reply_to: Option<&'a str>,
        text: &'a str,
        nonce: &'a str,
    ) -> BoxFut<'a, PartOutcome> {
        Box::pin(Relay::post(self, room, reply_to, text, nonce))
    }

    fn seen<'a>(&'a self, room: &'a str, message: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(Relay::seen(self, room, message))
    }

    fn done<'a>(&'a self, room: &'a str, message: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(Relay::done(self, room, message))
    }

    fn facts<'a>(&'a self, room: &'a str) -> BoxFut<'a, Result<Facts, String>> {
        Box::pin(Relay::facts(self, room))
    }
}
