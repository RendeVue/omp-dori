//! One realtime session (VOICE-11, VOICE-13 to VOICE-18; VOICE req. 63-80), written once against a
//! [`Link`] so both transports share every rule: states and deadlines, delegated backend work and
//! tool calls, partial status, reply pieces with playback proof, the limit announcement, idle close
//! and usage.
//!
//! The call loop drives it: provider events through [`Session::on_link`], owner audio through
//! [`Session::input`], finished tools and client-delegation steps through [`Session::on_done`], and a 20 ms [`Session::tick`].
//! What the call must act on comes back as [`Effect`]s.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::backend::{self, StepDone};
use crate::host::{Passed, Reply, StatusPart, StatusRead, VoiceHost};
use crate::ledger::{self, Spend};
use crate::link::{self, Endpoint, Link, LinkEvent};
use crate::pace::Pacer;
use crate::playback::Playback;
use crate::settings::{DelegationMode, Provider, Settings, Transport};
use crate::text;
use crate::tools::{self, Call};

/// Starting longer than this closes the session with a timeout (VOICE req. 64).
const START: Duration = Duration::from_secs(30);
/// Closing longer than this terminates the transport.
const CLOSE: Duration = Duration::from_secs(15);
/// The limit announcement closes the session this long after it is sent (VOICE req. 80).
const WIND: Duration = Duration::from_secs(8);
/// A running delegation silent this long is a stall (VOICE req. 67).
const STALL: Duration = Duration::from_secs(120);
/// Finished work keeps blocking idle close for this long.
const AFTER_WORK: Duration = Duration::from_secs(10);
/// Pause rules for offers (VOICE req. 76, 78).
const OWNER_QUIET: Duration = Duration::from_millis(1500);
const OUTPUT_QUIET: Duration = Duration::from_millis(700);
const QUEUED_MAX: Duration = Duration::from_millis(100);
/// Reply piece deadlines (VOICE req. 79).
const ACK: Duration = Duration::from_secs(15);
const FINISH: Duration = Duration::from_secs(30);
/// Usage is recorded at least this often (VOICE req. 81).
const RECORD: Duration = Duration::from_secs(1);
/// Client delegation: backend requests per delegation at most.
const MAX_STEPS: u32 = 8;
/// Client delegation: characters of a result returned to GPT-Live (one append takes 500 tokens).
const RESULT_MAX: usize = 1200;
/// Transcript characters kept for client delegation, newest kept.
const SAID_KEPT: usize = 12_000;
/// Gemini: a model response expected this long without its turn ending no longer holds offers.
const MODEL_WAIT: Duration = Duration::from_secs(10);

/// Numbers sessions, so a tool that finishes after its session ended reaches no later one.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// Session states (VOICE req. 63).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Starting,
    Live,
    WindingDown,
    Closing,
    Closed,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Live => "live",
            Self::WindingDown => "winding down",
            Self::Closing => "closing",
            Self::Closed => "closed",
        }
    }
}

/// What the call must do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Effect {
    /// Add usage to the ledger.
    Record { seconds: f64, spend: f64 },
    /// A reply piece was spoken up to this byte offset.
    Spoken { reply: i64, upto: usize },
    /// A provider or safety failure: voice is held (VOICE req. 83).
    Fail(String),
    /// The session is over.
    Ended,
}

/// What finishes outside the session: a tool, or a client delegation's backend request.
#[derive(Debug)]
pub(crate) enum Done {
    Tool(ToolDone),
    Step(StepDone),
}

/// A finished tool.
#[derive(Debug)]
pub(crate) struct ToolDone {
    /// The session that ran it: one that finishes after its session ended belongs to no other.
    session: u64,
    delegation: String,
    call_id: String,
    output: String,
    /// The line kept for the summary post.
    outcome: String,
    /// An early partial status (VOICE req. 76).
    partial: Option<String>,
    status: bool,
}

/// A tool call not yet answered.
#[derive(Debug)]
struct OpenCall {
    id: String,
    /// The function name, which Gemini's tool response repeats.
    name: String,
    /// A status read.
    status: bool,
}

/// A delegated backend response (GPT-Live), or, under [`GEMINI_CALLS`], the tool calls Gemini's
/// speech model makes itself.
#[derive(Debug)]
struct Delegation {
    id: String,
    response: Option<String>,
    /// A backend response is in progress.
    responding: bool,
    failed: bool,
    last_event: Instant,
    /// Calls not yet answered.
    open_calls: Vec<OpenCall>,
    /// Calls answered since the last continuation request.
    answered: usize,
    finished: Option<Instant>,
    /// Client delegation: the next backend request's input (the transcript, then each step's
    /// calls and their results).
    input: Vec<Value>,
    /// Client delegation: backend requests sent.
    steps: u32,
}

impl Delegation {
    fn new(id: String, response: Option<String>, responding: bool, now: Instant) -> Self {
        Self {
            id,
            response,
            responding,
            failed: false,
            last_event: now,
            open_calls: Vec::new(),
            answered: 0,
            finished: None,
            input: Vec::new(),
            steps: 0,
        }
    }

    fn running(&self) -> bool {
        self.responding || !self.open_calls.is_empty()
    }
}

/// The delegation that holds a Gemini session's tool calls: Gemini has no backend responses, so
/// its calls share one entry, and running means a call is still unanswered.
const GEMINI_CALLS: &str = "gemini";

#[derive(Debug)]
struct Offer {
    event_id: String,
    reply: i64,
    upto: usize,
    needed: usize,
    sent: Instant,
    acked: bool,
    generation: u64,
    played_at_ack: u64,
    covered: usize,
    drained_since: Option<Instant>,
}

/// One realtime session.
pub(crate) struct Session<H: VoiceHost> {
    host: Arc<H>,
    settings: Arc<Settings>,
    link: Link,
    state: State,
    opened: Instant,
    closing_since: Option<Instant>,
    wind_since: Option<Instant>,
    pacer: Pacer,
    provider_seconds: f64,
    recorded_seconds: f64,
    last_record: Instant,
    unrecorded_spend: f64,
    counted: HashSet<String>,
    delegations: Vec<Delegation>,
    queue: VecDeque<(String, String, Call)>,
    tool_running: bool,
    tools_tx: mpsc::Sender<Done>,
    /// The provider key, for client delegation's backend requests.
    key: String,
    /// What each side said, in turns (`true` for the owner), for client delegation.
    said: Vec<(bool, String)>,
    pub(crate) owner_said: String,
    pub(crate) model_said: String,
    pub(crate) outcomes: Vec<String>,
    replies: VecDeque<Reply>,
    offer: Option<Offer>,
    /// A partial status waiting for a pause: its delegation, the status read's call ID and text.
    partial: Option<(String, String, String)>,
    last_owner_speech: Instant,
    last_output: Instant,
    next_id: u64,
    effects: Vec<Effect>,
    ended: bool,
    /// This session's number (see [`SERIAL`]).
    serial: u64,
    /// Gemini: the greeting, sent once the session is set up.
    greeting: Option<String>,
    /// Gemini: calls the provider cancelled while they ran; their results are not sent.
    cancelled: HashSet<String>,
    /// Gemini: search queries already charged in the current model turn.
    searched: HashSet<String>,
    /// Gemini: since when a model turn is expected (owner speech, a user turn or a tool result
    /// sent) and has not ended. Gemini acknowledges nothing, so a reply piece is offered only while
    /// the model is idle, and only output after it counts towards the piece.
    model_busy_since: Option<Instant>,
}

/// The session configuration: GPT-Live's `session` object (shared by `session.start` over the
/// WebSocket and the WebRTC POST), or Gemini's `setup`.
pub(crate) fn config(settings: &Settings, greeting: Option<&str>) -> Value {
    match &settings.provider {
        Provider::OpenAi {
            backend_model,
            reasoning_effort,
            ..
        } => gpt_live(settings, backend_model, reasoning_effort, greeting),
        Provider::Gemini { .. } => gemini_setup(settings),
    }
}

fn gpt_live(
    settings: &Settings,
    backend_model: &str,
    reasoning_effort: &str,
    greeting: Option<&str>,
) -> Value {
    // WebRTC negotiates the audio format in SDP; only the WebSocket names it.
    let audio = if settings.transport == Transport::WebSocket {
        json!({"output": {"voice": settings.voice},
            "format": {"type": "audio/pcm", "rate": 24000}})
    } else {
        json!({"output": {"voice": settings.voice}})
    };
    let mut session = serde_json::Map::new();
    session.insert("model".into(), json!(settings.speech_model));
    session.insert(
        "instructions".into(),
        json!(text::instructions(&settings.preferences, true)),
    );
    session.insert("store".into(), json!(false));
    session.insert("audio".into(), audio);
    let backend = match settings.provider {
        Provider::OpenAi {
            delegation: DelegationMode::Client,
            ..
        } => json!({"type": "client"}),
        _ => json!({
            "type": "responses",
            "responses": {
                "model": backend_model,
                "instructions": text::backend_instructions(),
                "tools": tools::definitions(),
                "tool_choice": "auto",
                "parallel_tool_calls": true,
                "reasoning": {"effort": reasoning_effort},
            }
        }),
    };
    session.insert("delegation".into(), backend);
    if let Some(g) = greeting {
        session.insert(
            "input".into(),
            json!([{
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": g}],
            }]),
        );
    }
    Value::Object(session)
}

/// Gemini Live's `setup`: audio out in the configured voice, both transcriptions (the summary and
/// the playback proof read them), the tools, and resumption with a sliding context window so a
/// call may outlast one connection and the 15-minute audio session limit.
fn gemini_setup(settings: &Settings) -> Value {
    json!({
        "model": format!("models/{}", settings.speech_model),
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": settings.voice}}},
        },
        "systemInstruction": {"parts": [{"text": text::instructions(&settings.preferences, false)}]},
        "tools": tools::gemini_definitions(),
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "sessionResumption": {},
        "contextWindowCompression": {"slidingWindow": {}},
    })
}

/// A Gemini user turn that the model answers at once.
fn gemini_turn(text: &str) -> Value {
    json!({"clientContent": {"turns": [{"role": "user", "parts": [{"text": text}]}],
        "turnComplete": true}})
}

impl<H: VoiceHost> Session<H> {
    /// Opens the configured transport. `lead_in` (wake on speech) goes out first.
    pub(crate) async fn open(
        host: &Arc<H>,
        settings: &Arc<Settings>,
        key: &str,
        greeting: Option<String>,
        lead_in: &[u8],
        replies: Vec<Reply>,
        tools_tx: mpsc::Sender<Done>,
    ) -> Result<Self, String> {
        let endpoint = Endpoint::parse(&settings.api_base)?;
        let now = Instant::now();
        // GPT-Live takes the greeting in its configuration; Gemini gets it once set up.
        let gemini = matches!(settings.provider, Provider::Gemini { .. });
        let (inline, greeting) = if gemini {
            (None, greeting)
        } else {
            (greeting, None)
        };
        let link = link::open(
            &settings.provider,
            settings.transport,
            host,
            &endpoint,
            key,
            config(settings, inline.as_deref()),
        )
        .await?;
        let mut pacer = Pacer::new(now);
        let _ = pacer.push(lead_in);
        Ok(Self {
            host: Arc::clone(host),
            settings: Arc::clone(settings),
            link,
            state: State::Starting,
            opened: now,
            closing_since: None,
            wind_since: None,
            pacer,
            provider_seconds: 0.0,
            recorded_seconds: 0.0,
            last_record: now,
            unrecorded_spend: 0.0,
            counted: HashSet::new(),
            delegations: Vec::new(),
            queue: VecDeque::new(),
            tool_running: false,
            tools_tx,
            key: key.to_string(),
            said: Vec::new(),
            owner_said: String::new(),
            model_said: String::new(),
            outcomes: Vec::new(),
            replies: replies.into(),
            offer: None,
            partial: None,
            last_owner_speech: now,
            last_output: now,
            next_id: 0,
            effects: Vec::new(),
            ended: false,
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            greeting,
            cancelled: HashSet::new(),
            searched: HashSet::new(),
            model_busy_since: None,
        })
    }

    pub(crate) fn state(&self) -> State {
        self.state
    }

    /// Whether anything was said or done (the summary rule of VOICE req. 84).
    pub(crate) fn eventful(&self) -> bool {
        !self.owner_said.is_empty() || !self.model_said.is_empty() || !self.outcomes.is_empty()
    }

    /// Effects produced since the last call.
    pub(crate) fn effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// The next provider event.
    pub(crate) async fn recv(&mut self) -> LinkEvent {
        self.link.recv().await
    }

    /// The reply queue changed (a new lead reply arrived).
    pub(crate) fn set_replies(&mut self, replies: Vec<Reply>) {
        let offered = self.offer.as_ref().map(|o| o.reply);
        self.replies = replies.into();
        if let Some(id) = offered
            && !self.replies.iter().any(|r| r.id == id)
        {
            self.offer = None;
        }
    }

    fn id(&mut self, kind: &str) -> String {
        self.next_id += 1;
        format!("cataly_{kind}_{}", self.next_id)
    }

    fn send(&mut self, event: Value) {
        if !self.link.send(event) {
            self.fail("the realtime link is stuck or gone".into());
        }
    }

    fn gemini(&self) -> bool {
        matches!(self.settings.provider, Provider::Gemini { .. })
    }

    /// GPT-Live with client delegation: voice runs the backend model itself.
    fn client(&self) -> bool {
        matches!(
            self.settings.provider,
            Provider::OpenAi {
                delegation: DelegationMode::Client,
                ..
            }
        )
    }

    /// Keeps the transcript in turns for client delegation, its newest part only.
    fn heard(&mut self, owner: bool, delta: &str) {
        match self.said.last_mut() {
            Some((who, text)) if *who == owner => text.push_str(delta),
            _ => self.said.push((owner, delta.to_string())),
        }
        let mut total: usize = self.said.iter().map(|(_, t)| t.len()).sum();
        while total > SAID_KEPT && self.said.len() > 1 {
            total -= self.said.remove(0).1.len();
        }
    }

    /// Asks the speech model to say something now (a reply piece, a partial status): GPT-Live's
    /// commentary, or a Gemini user turn. Returns the event ID GPT-Live acknowledges.
    fn commentary(&mut self, kind: &str, content: &str) -> String {
        let id = self.id(kind);
        let event = if self.gemini() {
            self.model_busy_since = Some(Instant::now());
            gemini_turn(content)
        } else {
            json!({"type": "session.commentary.append", "event_id": id,
                "delegation_id": null, "content": content})
        };
        self.send(event);
        id
    }

    /// Gemini: whether no model turn is pending (or the pending one is overdue).
    fn model_idle(&self, now: Instant) -> bool {
        self.model_busy_since
            .is_none_or(|t| now.saturating_duration_since(t) >= MODEL_WAIT)
    }

    /// A failure: close at once, hold voice.
    pub(crate) fn fail(&mut self, reason: String) {
        if self.ended {
            return;
        }
        self.effects.push(Effect::Fail(reason));
        self.finish();
    }

    fn finish(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.state = State::Closed;
        self.link.terminate();
        self.record(Instant::now(), true);
        self.effects.push(Effect::Ended);
    }

    /// Asks the provider to close; the transport ends at `session.closed` or after 15 s. Gemini has
    /// no close message: its connection ends once the events it already received are in, so the
    /// last usage report and transcript still count.
    pub(crate) fn close(&mut self, why: &str) {
        match self.state {
            State::Closing | State::Closed => {}
            State::Starting => self.finish(),
            State::Live | State::WindingDown => {
                self.state = State::Closing;
                self.closing_since = Some(Instant::now());
                let _ = why;
                if self.gemini() {
                    if !self.link.end() {
                        self.finish();
                    }
                } else {
                    let id = self.id("close");
                    self.send(json!({"type": "session.close", "event_id": id}));
                }
            }
        }
    }

    /// A cap was reached: announce it and close 8 s later; only audio goes out meanwhile.
    pub(crate) fn wind_down(&mut self) {
        if self.state != State::Live {
            if self.state == State::Starting {
                self.finish();
            }
            return;
        }
        self.state = State::WindingDown;
        self.wind_since = Some(Instant::now());
        self.offer = None;
        self.partial = None;
        let id = self.id("limit");
        let event = if self.gemini() {
            gemini_turn(text::LIMIT)
        } else {
            json!({"type": "session.instructions.append", "event_id": id,
                "delegation_id": null, "content": text::LIMIT})
        };
        self.send(event);
    }

    /// Owner audio for the provider (24 kHz mono PCM bytes). `loud` is whether it was above the wake
    /// level.
    pub(crate) fn input(&mut self, pcm: &[u8], loud: bool, now: Instant) {
        if loud {
            self.last_owner_speech = now;
            // Gemini: the owner is heard here before any transcript says so, and a model turn
            // follows; until it ends, nothing said can be told apart from an offered piece.
            if self.gemini() {
                self.model_busy_since = Some(now);
            }
        }
        match self.state {
            State::Closing | State::Closed => {}
            // Nothing drains input before the provider starts the session, which takes seconds over
            // WebRTC (session initialization, then ICE, DTLS and SCTP): keep the newest 3 s.
            State::Starting => self.pacer.keep_newest(pcm),
            State::Live | State::WindingDown => {
                if self.pacer.push(pcm).is_err() {
                    self.fail("over 3 s of input audio pending (buffer overflow)".into());
                }
            }
        }
    }

    /// Sends the input the pacer lets out now; false after a failure.
    fn send_input(&mut self, now: Instant) -> bool {
        let out = self.pacer.pull(now);
        if !out.is_empty() && !self.link.audio(out) {
            self.fail("the realtime link is stuck or gone".into());
            return false;
        }
        true
    }

    /// Whether anything blocks idle close (VOICE req. 67).
    pub(crate) fn busy(&self, now: Instant) -> bool {
        self.tool_running
            || !self.queue.is_empty()
            || self.delegations.iter().any(|d| {
                d.running()
                    || d.finished
                        .is_some_and(|f| now.saturating_duration_since(f) < AFTER_WORK)
            })
    }

    fn backend_blocking(&self) -> bool {
        self.tool_running
            || !self.queue.is_empty()
            || self.delegations.iter().any(Delegation::running)
    }

    /// Owner and output both quiet, under 100 ms of audible output queued (VOICE req. 76, 78).
    fn pause(&self, playback: &Playback, now: Instant) -> bool {
        now.saturating_duration_since(self.last_owner_speech) >= OWNER_QUIET
            && now.saturating_duration_since(self.last_output) >= OUTPUT_QUIET
            && playback
                .last_played()
                .is_none_or(|t| now.saturating_duration_since(t) >= OUTPUT_QUIET)
            && playback.audible_queued() < QUEUED_MAX
    }

    /// Records usage when a second passed or at close (VOICE req. 81).
    fn record(&mut self, now: Instant, force: bool) {
        if !force && now.saturating_duration_since(self.last_record) < RECORD {
            return;
        }
        self.last_record = now;
        let wall = now.saturating_duration_since(self.opened).as_secs_f64();
        let total = wall.max(self.provider_seconds);
        let seconds = (total - self.recorded_seconds).max(0.0);
        self.recorded_seconds = total.max(self.recorded_seconds);
        let spend = std::mem::take(&mut self.unrecorded_spend);
        if seconds > 0.0 || spend > 0.0 {
            self.effects.push(Effect::Record { seconds, spend });
        }
    }

    /// The 20 ms tick: input pacing, deadlines, offers and usage.
    pub(crate) fn tick(&mut self, playback: &Playback, now: Instant) {
        if self.ended {
            return;
        }
        if matches!(self.state, State::Live | State::WindingDown) && !self.send_input(now) {
            return;
        }
        match self.state {
            State::Starting if now.saturating_duration_since(self.opened) > START => {
                self.fail("the session did not start within 30 s (start timeout)".into());
                return;
            }
            State::Closing
                if self
                    .closing_since
                    .is_some_and(|t| now.saturating_duration_since(t) > CLOSE) =>
            {
                // Force-terminated: final usage stays the latest observed (VOICE req. 64).
                self.finish();
                return;
            }
            State::WindingDown
                if self
                    .wind_since
                    .is_some_and(|t| now.saturating_duration_since(t) >= WIND) =>
            {
                self.close("limit reached");
            }
            _ => {}
        }
        if let Some(d) = self
            .delegations
            .iter()
            .find(|d| d.running() && now.saturating_duration_since(d.last_event) > STALL)
        {
            let id = d.id.clone();
            self.fail(format!("delegation {id} silent for 120 s (stall)"));
            return;
        }
        if self.state == State::Live {
            let idle = self.settings.idle_close;
            if !self.busy(now)
                && self.offer.is_none()
                && now.saturating_duration_since(self.last_owner_speech) >= idle
                && now.saturating_duration_since(self.last_output) >= idle
            {
                self.close("idle");
            }
            self.check_offer(playback, now);
            if self.state == State::Live && self.pause(playback, now) && self.model_idle(now) {
                self.offer_partial();
                if !self.backend_blocking() && self.offer.is_none() {
                    self.offer_reply(playback, now);
                }
            }
        }
        self.record(now, false);
    }

    fn offer_partial(&mut self) {
        let Some((delegation, _, text)) = self.partial.take() else {
            return;
        };
        let pending = self
            .delegations
            .iter()
            .any(|d| d.id == delegation && d.open_calls.iter().any(|c| !c.status))
            || self.queue.iter().any(|(d, _, _)| *d == delegation);
        if !pending {
            return;
        }
        self.commentary("partial", &text::partial_status(&text));
    }

    fn offer_reply(&mut self, playback: &Playback, now: Instant) {
        let Some(reply) = self.replies.front() else {
            return;
        };
        let Some((piece, upto)) = text::piece(&reply.text, reply.spoken, text::PIECE_MAX) else {
            return;
        };
        let last = upto >= reply.text.len();
        let content = text::reply_piece(&reply.subject, &piece, last);
        let reply_id = reply.id;
        let id = self.commentary("reply", &content);
        // Gemini acknowledges nothing: a sent piece counts as taken, and the transcript and
        // playback below prove it was spoken.
        let acked = self.gemini();
        self.offer = Some(Offer {
            event_id: id,
            reply: reply_id,
            upto,
            needed: text::coverage_needed(&piece),
            sent: now,
            acked,
            generation: playback.generation(),
            played_at_ack: if acked { playback.played() } else { 0 },
            covered: 0,
            drained_since: None,
        });
    }

    /// The playback proof of VOICE req. 78-79.
    fn check_offer(&mut self, playback: &Playback, now: Instant) {
        let Some(offer) = self.offer.as_mut() else {
            return;
        };
        if playback.generation() != offer.generation {
            // A clear (barge-in) puts the piece back for a later pause.
            self.offer = None;
            return;
        }
        if !offer.acked {
            if now.saturating_duration_since(offer.sent) > ACK {
                self.offer = None;
            }
            return;
        }
        // Drained: nothing queued and no output for the output-quiet time, so a pause between
        // chunks of a reply that is still arriving does not count.
        let quiet = now.saturating_duration_since(self.last_output) >= OUTPUT_QUIET;
        if playback.drained() && quiet {
            let since = *offer.drained_since.get_or_insert(now);
            let played = playback.played() > offer.played_at_ack;
            if played && offer.covered >= offer.needed {
                let (reply, upto) = (offer.reply, offer.upto);
                self.offer = None;
                if let Some(front) = self.replies.front_mut()
                    && front.id == reply
                {
                    front.spoken = upto;
                    if upto >= front.text.len() {
                        self.replies.pop_front();
                    }
                }
                self.effects.push(Effect::Spoken { reply, upto });
            } else if now.saturating_duration_since(since) > FINISH {
                self.offer = None;
            }
        } else {
            offer.drained_since = None;
        }
    }

    /// One provider event.
    pub(crate) fn on_link(&mut self, event: LinkEvent, playback: &mut Playback, now: Instant) {
        if self.ended {
            return;
        }
        match event {
            LinkEvent::Closed(why) => {
                if self.state == State::Closing {
                    self.finish();
                } else {
                    self.fail(format!("the realtime link ended: {why}"));
                }
            }
            LinkEvent::Malformed => self.fail("malformed provider event".into()),
            LinkEvent::Audio(mono) => {
                // The provider streams silence between replies; only audible audio is output.
                if crate::playback::audible(&mono) {
                    self.last_output = now;
                }
                if playback.push(&mono, now).is_err() {
                    self.fail("playback buffer overflow (over 5 s queued)".into());
                }
            }
            LinkEvent::Event(v) if self.gemini() => self.on_gemini(&v, playback, now),
            LinkEvent::Event(v) => self.on_event(&v, playback, now),
        }
    }

    fn on_event(&mut self, v: &Value, playback: &Playback, now: Instant) {
        let kind = v["type"].as_str().unwrap_or("");
        match kind {
            "session.started" => {
                if self.state == State::Starting {
                    self.state = State::Live;
                    // What waited for the start goes out at once, before more input arrives.
                    self.send_input(now);
                }
            }
            "session.closed" => {
                if let Some(s) = v.pointer("/usage/seconds").and_then(Value::as_f64) {
                    self.provider_seconds = self.provider_seconds.max(s);
                }
                self.finish();
            }
            "session.usage.updated" => {
                if let Some(s) = v.pointer("/usage/seconds").and_then(Value::as_f64) {
                    self.provider_seconds = self.provider_seconds.max(s);
                }
            }
            "session.input_transcript.delta" => {
                let delta = v["delta"].as_str().unwrap_or("");
                self.owner_said.push_str(delta);
                self.heard(true, delta);
            }
            "session.output_transcript.delta" => {
                self.output_said(v["delta"].as_str().unwrap_or(""), now);
            }
            "session.commentary.appended" | "session.instructions.appended" => {
                let client = v["client_event_id"].as_str().unwrap_or("");
                if let Some(o) = self.offer.as_mut()
                    && o.event_id == client
                {
                    o.acked = true;
                    o.played_at_ack = playback.played();
                }
            }
            "session.delegation.created" => {
                // The documented shape: `delegation: {id, target, type, response_id}`.
                let delegation = &v["delegation"];
                let id = delegation["id"].as_str().unwrap_or("").to_string();
                if !id.is_empty() && !self.delegations.iter().any(|d| d.id == id) {
                    self.delegations.push(Delegation::new(
                        id.clone(),
                        delegation["response_id"].as_str().map(str::to_string),
                        true,
                        now,
                    ));
                    // Client delegation: the backend runs here, from the transcript so far.
                    if self.client() {
                        let input = backend::first_input(&self.said);
                        self.step(&id, Some(input));
                    }
                }
            }
            "response.event" => self.on_backend(v, now),
            "error" => self.on_error(v),
            _ => {}
        }
    }

    /// What the speech model said, by transcript: it counts as output and towards an offered
    /// piece's coverage.
    fn output_said(&mut self, delta: &str, now: Instant) {
        self.model_said.push_str(delta);
        self.heard(false, delta);
        self.last_output = now;
        if let Some(o) = self.offer.as_mut()
            && o.acked
        {
            o.covered += text::visible(delta);
        }
    }

    /// One Gemini server message (its output audio already taken out by the link). Gemini reports
    /// failures by closing the connection, which the link turns into `Closed`.
    fn on_gemini(&mut self, v: &Value, playback: &mut Playback, now: Instant) {
        if let (Some(usage), Provider::Gemini { live_prices }) =
            (v.get("usageMetadata"), &self.settings.provider)
        {
            self.unrecorded_spend += ledger::live_cost(usage, live_prices);
        }
        if v.get("setupComplete").is_some() {
            if self.state == State::Starting {
                self.state = State::Live;
                if let Some(g) = self.greeting.take() {
                    self.model_busy_since = Some(now);
                    self.send(gemini_turn(&g));
                }
                // What waited for the start goes out at once, before more input arrives.
                self.send_input(now);
            }
            return;
        }
        if let Some(content) = v.get("serverContent") {
            if let Some(t) = content
                .pointer("/inputTranscription/text")
                .and_then(Value::as_str)
            {
                self.owner_said.push_str(t);
                // The owner spoke: a model turn follows, and what is said next cannot be told
                // apart from a piece offered meanwhile, so that piece goes back for later.
                self.model_busy_since = Some(now);
                self.offer = None;
            }
            if let Some(t) = content
                .pointer("/outputTranscription/text")
                .and_then(Value::as_str)
            {
                self.output_said(t, now);
            }
            if content["interrupted"] == true {
                // The owner spoke over the model: what it had queued is not to be played.
                playback.clear();
            }
            // Each Google Search query is billed; a turn may repeat its grounding.
            let queries = content
                .pointer("/groundingMetadata/webSearchQueries")
                .and_then(Value::as_array);
            for q in queries.into_iter().flatten().filter_map(Value::as_str) {
                if self.searched.insert(q.to_string()) {
                    self.unrecorded_spend += self.settings.search_price;
                    self.outcomes.push("web search: completed".into());
                }
            }
            if content["turnComplete"] == true {
                self.searched.clear();
                self.model_busy_since = None;
            }
        }
        if let Some(calls) = v
            .pointer("/toolCall/functionCalls")
            .and_then(Value::as_array)
        {
            if !self.delegations.iter().any(|d| d.id == GEMINI_CALLS) {
                self.delegations
                    .push(Delegation::new(GEMINI_CALLS.into(), None, false, now));
            }
            for call in calls {
                if let Some(d) = self.delegations.iter_mut().find(|d| d.id == GEMINI_CALLS) {
                    d.last_event = now;
                }
                let id = call["id"].as_str().unwrap_or("").to_string();
                let name = call["name"].as_str().unwrap_or("");
                let args = call
                    .get("args")
                    .map_or_else(|| "{}".into(), Value::to_string);
                self.on_call(GEMINI_CALLS, id, name, &args);
            }
        }
        if let Some(ids) = v
            .pointer("/toolCallCancellation/ids")
            .and_then(Value::as_array)
        {
            for id in ids.iter().filter_map(Value::as_str) {
                self.cancel(id, now);
            }
        }
    }

    /// Gemini cancelled a call (the owner spoke over it): a queued one never runs; a running one
    /// finishes, but its result is not sent.
    fn cancel(&mut self, call_id: &str, now: Instant) {
        // A status read that already finished may have left a partial status: it is not spoken.
        if self
            .partial
            .as_ref()
            .is_some_and(|(_, call, _)| call == call_id)
        {
            self.partial = None;
        }
        let open = self
            .delegations
            .iter()
            .any(|d| d.open_calls.iter().any(|c| c.id == call_id));
        if !open {
            return;
        }
        if let Some(i) = self.queue.iter().position(|(_, c, _)| c == call_id) {
            if let Some((_, _, call)) = self.queue.remove(i) {
                self.outcomes.push(format!(
                    "{}: cancelled by the provider, not run",
                    call.kind()
                ));
            }
            for d in &mut self.delegations {
                d.open_calls.retain(|c| c.id != call_id);
                if d.id == GEMINI_CALLS && d.open_calls.is_empty() {
                    d.finished = Some(now);
                }
            }
        } else {
            self.cancelled.insert(call_id.to_string());
        }
    }

    /// Matches a backend event to a delegation: by ID, then response ID, then the single running
    /// candidate (VOICE req. 65).
    fn delegation_for(&self, v: &Value) -> Option<usize> {
        let event = &v["event"];
        if let Some(id) = v["delegation_id"].as_str()
            && let Some(i) = self.delegations.iter().position(|d| d.id == id)
        {
            return Some(i);
        }
        let response = event
            .pointer("/response/id")
            .and_then(Value::as_str)
            .or_else(|| event["response_id"].as_str());
        if let Some(r) = response
            && let Some(i) = self
                .delegations
                .iter()
                .position(|d| d.response.as_deref() == Some(r))
        {
            return Some(i);
        }
        let mut running = self
            .delegations
            .iter()
            .enumerate()
            .filter(|(_, d)| d.running());
        match (running.next(), running.next()) {
            (Some((i, _)), None) => Some(i),
            _ => None,
        }
    }

    fn on_backend(&mut self, v: &Value, now: Instant) {
        let event = &v["event"];
        let kind = event["type"].as_str().unwrap_or("");
        // Usage counts once per response, even when no delegation matches (VOICE req. 65).
        if matches!(
            kind,
            "response.completed" | "response.done" | "response.failed" | "response.incomplete"
        ) && let Some(id) = event.pointer("/response/id").and_then(Value::as_str)
            && let Some(usage) = event.pointer("/response/usage").filter(|u| !u.is_null())
            && self.counted.insert(id.to_string())
            && let Provider::OpenAi { backend_prices, .. } = &self.settings.provider
        {
            let Ok(c) = Spend::from_usage(usage).cost(backend_prices) else {
                self.fail("usage report with cached and written tokens above input".into());
                return;
            };
            self.unrecorded_spend += c;
        }
        let Some(i) = self.delegation_for(v) else {
            return;
        };
        let Some(d) = self.delegations.get_mut(i) else {
            return;
        };
        d.last_event = now;
        let delegation = d.id.clone();
        match kind {
            "response.created" => {
                d.response = event
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                d.responding = true;
                d.failed = false;
            }
            "response.completed" | "response.done" => {
                d.responding = false;
                if d.open_calls.is_empty() {
                    if d.answered > 0 {
                        // Every call of this response was answered while it still ran.
                        self.resume(&delegation);
                    } else {
                        d.finished = Some(now);
                    }
                }
            }
            "response.failed" | "response.incomplete" | "response.cancelled" => {
                d.responding = false;
                d.failed = true;
                d.finished = Some(now);
            }
            "response.output_item.done" => {
                let item = &event["item"];
                match item["type"].as_str() {
                    Some("function_call") => {
                        let call_id = item["call_id"].as_str().unwrap_or("").to_string();
                        let name = item["name"].as_str().unwrap_or("");
                        let args = item["arguments"].as_str().unwrap_or("");
                        self.on_call(&delegation, call_id, name, args);
                    }
                    Some("web_search_call") if item["status"] == "completed" => {
                        self.unrecorded_spend += self.settings.search_price;
                        self.outcomes.push("web search: completed".into());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_call(&mut self, delegation: &str, call_id: String, name: &str, args: &str) {
        if call_id.is_empty() {
            return;
        }
        let failed = self
            .delegations
            .iter()
            .any(|d| d.id == delegation && d.failed);
        let parsed = if failed {
            Err("the backend response failed; nothing was run".to_string())
        } else if matches!(
            self.state,
            State::Closing | State::Closed | State::WindingDown
        ) {
            Err("the session is ending; nothing was run".to_string())
        } else {
            tools::parse(name, args)
        };
        let status = matches!(parsed, Ok(Call::Status { .. }));
        if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
            d.open_calls.push(OpenCall {
                id: call_id.clone(),
                name: name.to_string(),
                status,
            });
            d.finished = None;
        }
        match parsed {
            Err(why) => {
                self.outcomes.push(format!("{name}: refused ({why})"));
                self.answer(
                    delegation,
                    &call_id,
                    &json!({"ok": false, "error": why}).to_string(),
                );
            }
            Ok(call) if call.is_status() => self.spawn(delegation.to_string(), call_id, call),
            Ok(call) => {
                self.queue
                    .push_back((delegation.to_string(), call_id, call));
                self.run_next();
            }
        }
    }

    /// Runs the next queued non-status tool, one at a time in arrival order (VOICE req. 66). Once
    /// the session is closing, queued tools no longer start.
    fn run_next(&mut self) {
        if matches!(self.state, State::Closing | State::Closed) {
            while let Some((_, _, call)) = self.queue.pop_front() {
                self.outcomes
                    .push(format!("{}: not run, the session ended", call.kind()));
            }
            return;
        }
        if self.tool_running {
            return;
        }
        if let Some((d, c, call)) = self.queue.pop_front() {
            self.tool_running = true;
            self.spawn(d, c, call);
        }
    }

    fn spawn(&self, delegation: String, call_id: String, call: Call) {
        let (host, settings, tx, session) = (
            Arc::clone(&self.host),
            Arc::clone(&self.settings),
            self.tools_tx.clone(),
            self.serial,
        );
        tokio::spawn(async move {
            let done = execute(&host, &settings, session, delegation, call_id, call).await;
            let _ = tx.send(Done::Tool(done)).await;
        });
    }

    /// Something finished outside the session.
    pub(crate) fn on_done(&mut self, done: Done, now: Instant) {
        match done {
            Done::Tool(t) => self.on_tool(t, now),
            Done::Step(s) => self.on_step(s, now),
        }
    }

    /// Client delegation: sends the delegation's next backend request (`input` replaces the
    /// first one's input); outside `Live` no new request goes out (its answer could not be said,
    /// and a cap may be why the session is ending), and past the step limit the delegation ends
    /// with a spoken failure.
    fn step(&mut self, delegation: &str, input: Option<Vec<Value>>) {
        let live = self.state == State::Live;
        let Provider::OpenAi {
            backend_model,
            reasoning_effort,
            ..
        } = &self.settings.provider
        else {
            return;
        };
        let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) else {
            return;
        };
        if let Some(input) = input {
            d.input = input;
        }
        d.steps += 1;
        if !live || d.steps > MAX_STEPS {
            d.responding = false;
            d.failed = true;
            d.finished = Some(Instant::now());
            if live {
                self.outcomes
                    .push("backend: stopped after too many tool rounds".into());
                self.client_result(
                    delegation,
                    &text::backend_failed("it took too many tool rounds"),
                );
            } else {
                self.outcomes
                    .push("backend: not run, the session is ending".into());
            }
            return;
        }
        d.responding = true;
        let body = backend::request(backend_model, reasoning_effort, &d.input);
        let (host, settings, tx, key, session, delegation) = (
            Arc::clone(&self.host),
            Arc::clone(&self.settings),
            self.tools_tx.clone(),
            self.key.clone(),
            self.serial,
            delegation.to_string(),
        );
        tokio::spawn(async move {
            let done = backend::step(&host, &settings, &key, session, delegation, body).await;
            let _ = tx.send(Done::Step(done)).await;
        });
    }

    /// Client delegation: a backend request finished (its spending is already recorded, or voice
    /// held for an unpriced usage report). Its calls run under the session's tool rules; an answer
    /// without calls goes back to GPT-Live for that delegation.
    fn on_step(&mut self, done: StepDone, now: Instant) {
        if done.session != self.serial || self.ended {
            return;
        }
        let delegation = done.delegation;
        let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) else {
            return;
        };
        d.last_event = now;
        d.responding = false;
        let answer = match done.result {
            Ok(answer) => answer,
            Err(why) => {
                d.failed = true;
                d.finished = Some(now);
                self.outcomes.push(format!("backend: {why}"));
                self.client_result(&delegation, &text::backend_failed(&why));
                return;
            }
        };
        for _ in 0..backend::searches(&answer) {
            self.outcomes.push("web search: completed".into());
        }
        let (calls, items) = backend::calls(&answer);
        if calls.is_empty() {
            let text = backend::answer_text(&answer);
            if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
                d.finished = Some(now);
            }
            if text.trim().is_empty() {
                self.client_result(&delegation, &text::backend_failed("it gave no answer"));
            } else {
                self.client_result(&delegation, &text);
            }
            return;
        }
        // The calls are dispatched as a running response's would be: it continues once all are
        // answered, after the last one is in.
        if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
            d.input.extend(items);
            d.responding = true;
        }
        for (call_id, name, args) in calls {
            self.on_call(&delegation, call_id, &name, &args);
        }
        let mut resume = false;
        if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
            d.responding = false;
            if d.open_calls.is_empty() {
                if d.answered > 0 {
                    resume = true;
                } else {
                    d.finished = Some(now);
                }
            }
        }
        if resume {
            self.resume(&delegation);
        }
    }

    /// Client delegation: returns a result for GPT-Live to say, for its delegation.
    fn client_result(&mut self, delegation: &str, content: &str) {
        if self.state != State::Live {
            return;
        }
        let id = self.id("result");
        let content = tools::cut(content.trim(), RESULT_MAX);
        self.send(json!({"type": "session.commentary.append", "event_id": id,
            "delegation_id": delegation, "content": content}));
    }

    /// A tool finished: its output goes back, and when nothing is left the backend continues.
    fn on_tool(&mut self, done: ToolDone, now: Instant) {
        if done.session != self.serial {
            return;
        }
        if !done.status {
            self.tool_running = false;
        }
        self.outcomes.push(done.outcome);
        // A partial status of a call Gemini cancelled is not spoken either.
        if let Some(p) = done.partial
            && !self.cancelled.contains(&done.call_id)
        {
            self.partial = Some((done.delegation.clone(), done.call_id.clone(), p));
        }
        if self.ended {
            return;
        }
        if let Some(d) = self
            .delegations
            .iter_mut()
            .find(|d| d.id == done.delegation)
        {
            d.last_event = now;
        }
        self.answer(&done.delegation, &done.call_id, &done.output);
        self.run_next();
    }

    fn answer(&mut self, delegation: &str, call_id: &str, output: &str) {
        if matches!(self.state, State::Closing | State::Closed) {
            return;
        }
        let name = self
            .delegations
            .iter()
            .flat_map(|d| &d.open_calls)
            .find(|c| c.id == call_id)
            .map_or_else(String::new, |c| c.name.clone());
        if self.client() {
            // The result goes into the delegation's next backend request.
            if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
                d.input.push(backend::call_output(call_id, output));
            }
        } else if !self.gemini() {
            let id = self.id("result");
            self.send(json!({"type": "response.item.create", "event_id": id,
                "item": {"type": "function_call_output", "call_id": call_id, "output": output}}));
        } else if !self.cancelled.remove(call_id) {
            // Gemini takes the result as an object; every tool output is one.
            let response = serde_json::from_str::<Value>(output)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"output": output}));
            self.model_busy_since = Some(Instant::now());
            self.send(json!({"toolResponse": {"functionResponses": [
                {"id": call_id, "name": name, "response": response}]}}));
        }
        let gemini = self.gemini();
        let mut resume = false;
        if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
            d.open_calls.retain(|c| c.id != call_id);
            d.answered += 1;
            if gemini {
                // Gemini continues by itself; finished work still holds idle close a moment.
                if d.open_calls.is_empty() {
                    d.finished = Some(Instant::now());
                }
            } else {
                // A response still running may name more calls; it continues once, after its end.
                resume = d.open_calls.is_empty() && !d.responding;
            }
        }
        if resume {
            self.resume(delegation);
        }
    }

    /// Asks the backend to continue a delegation whose calls are all answered. `response.create`
    /// takes only `type` and `event_id`: it continues the delegated response waiting for tool
    /// results, and the provider rejects any other field as an unknown parameter. With client
    /// delegation the next backend request goes out instead.
    fn resume(&mut self, delegation: &str) {
        if let Some(d) = self.delegations.iter_mut().find(|d| d.id == delegation) {
            d.answered = 0;
            d.responding = true;
        }
        if self.state == State::Live {
            if self.client() {
                self.step(delegation, None);
            } else {
                let id = self.id("continue");
                self.send(json!({"type": "response.create", "event_id": id}));
            }
        }
    }

    fn on_error(&mut self, v: &Value) {
        let err = &v["error"];
        let code = err["code"].as_str().unwrap_or("");
        let client = err["client_event_id"].as_str();
        let tolerated = matches!(
            code,
            "context_injection_incomplete" | "context_length_exceeded"
        ) && client.is_some();
        if tolerated {
            if let Some(o) = &self.offer
                && Some(o.event_id.as_str()) == client
            {
                self.offer = None;
            }
            return;
        }
        let message: String = err["message"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        self.fail(format!("provider error {code}: {message}"));
    }
}

/// Runs one tool against the host.
async fn execute<H: VoiceHost>(
    host: &Arc<H>,
    settings: &Settings,
    session: u64,
    delegation: String,
    call_id: String,
    call: Call,
) -> ToolDone {
    let kind = call.kind();
    match call {
        Call::Status { parts, early } => {
            let mut reads: Vec<StatusRead> = Vec::new();
            for part in parts {
                reads.push(host.status(part).await);
            }
            let mut out = Vec::new();
            let mut partial = String::new();
            for r in &reads {
                let (name, max) = match r.part {
                    StatusPart::Lanes => ("work", tools::LANES_MAX),
                    StatusPart::Reports => ("reports", tools::LANES_MAX),
                };
                let value = match &r.text {
                    Ok(t) => {
                        json!({"part": name, "read_ms": r.read_ms, "text": tools::cut(t, max)})
                    }
                    Err(e) => json!({"part": name, "read_ms": r.read_ms, "error": e}),
                };
                if let Ok(t) = &r.text
                    && early
                {
                    partial.push_str(t);
                    partial.push(' ');
                }
                out.push(value);
            }
            let partial = early.then(|| {
                let mut p = partial.trim().to_string();
                let mut cut = p.len().min(text::PIECE_MAX);
                while !p.is_char_boundary(cut) {
                    cut -= 1;
                }
                p.truncate(cut);
                p
            });
            ToolDone {
                session,
                delegation,
                call_id,
                output: json!({"ok": true, "status": out, "data_only": true}).to_string(),
                outcome: format!("{kind}: read"),
                partial: partial.filter(|p| !p.is_empty()),
                status: true,
            }
        }
        Call::Note(note) => {
            let posted = host
                .post(settings.text_channel, &format!("[from voice] {note}"))
                .await;
            let (output, outcome) = match posted {
                Ok(()) => (json!({"ok": true}), format!("{kind}: posted")),
                Err(e) => (
                    json!({"ok": false, "error": e}),
                    format!("{kind}: not posted ({e})"),
                ),
            };
            ToolDone {
                session,
                delegation,
                call_id,
                output: output.to_string(),
                outcome,
                partial: None,
                status: false,
            }
        }
        Call::Pass { request, high_risk } => {
            let request_id = format!("v{}", random_id());
            let passed = host
                .pass_to_lead(
                    &request_id,
                    &text::lead_request(&request_id, &request, high_risk),
                )
                .await;
            let ok = passed == Passed::Received;
            ToolDone {
                session,
                delegation,
                call_id,
                output: json!({"delivered": ok, "result": passed.describe()}).to_string(),
                outcome: format!("{kind} {request_id}: {}", passed.describe()),
                partial: None,
                status: false,
            }
        }
    }
}

/// A fresh 12-hex-digit request ID from the system generator.
pub(crate) fn random_id() -> String {
    use ring::rand::SecureRandom as _;
    let mut b = [0u8; 6];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    b.iter().fold(String::new(), |mut s, x| {
        use std::fmt::Write as _;
        let _ = write!(s, "{x:02x}");
        s
    })
}
