//! The live conversation: Twilio's media stream on one side, a GPT-Live session on the other, the
//! phone's G.711 μ-law passed through unchanged both ways (`audio/pcmu` at 8 kHz).
//!
//! Cataly never ends the call itself. It ends when the owner says so ("끊어", "hang up"; Cataly
//! says one short goodbye, and the call ends once it has played), when he hangs up, or by the
//! idle rule: after `idle_ask` of silence on both sides Cataly asks once whether to hang up, and
//! only after `idle_end` more silence does it end the call. Twilio's `TimeLimit` caps the call.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, interval, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::listen::Stream;
use super::record::{Record, Who};
use super::ulaw;
use crate::config::Language;
use crate::relay::http::{self, Base};

const WRITE: Duration = Duration::from_secs(5);
const HANDSHAKE: Duration = Duration::from_secs(10);
const FRAME_MAX: usize = 4 * 1024 * 1024;
/// After the owner asks to end: both sides quiet this long after Cataly's goodbye.
const BYE_QUIET: Duration = Duration::from_millis(1200);
/// No goodbye heard by then: end once both sides are quiet.
const BYE_LATE: Duration = Duration::from_secs(5);
/// End by then whatever is said.
const BYE_MAX: Duration = Duration::from_secs(10);
/// The goodbye mark not played back by then: end anyway.
const MARK_WAIT: Duration = Duration::from_secs(8);
/// A gap in Cataly's audio this long ends its turn (for reply latency).
const TURN_GAP: Duration = Duration::from_millis(600);
/// Below this, Cataly spoke over the owner: not a reply latency.
const OVERLAP: Duration = Duration::from_millis(250);
/// When Cataly has not spoken this long after the session started, the opening is asked for
/// again: the model may wait for the other side to speak first, and a callee who answers in
/// silence would otherwise hear nothing until the idle question.
const OPENING_WAIT: Duration = Duration::from_secs(3);

/// How the conversation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndedBy {
    /// The owner said to end it, and the goodbye played.
    Owner,
    /// On a call to someone else: they said goodbye, and Cataly's goodbye played.
    Callee,
    /// On a call to someone else: Cataly finished (purpose done, or the person was upset) and
    /// said goodbye.
    Finished,
    /// Nobody spoke after the "shall I hang up?" question.
    Idle,
    /// The media stream stopped: the owner hung up, or Twilio ended the call.
    StreamStop,
    /// The GPT-Live session ended first.
    ModelClosed,
    /// The hub stopped or the call was ended from outside.
    Cancelled,
}

impl EndedBy {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner-ended",
            Self::Callee => "callee-ended",
            Self::Finished => "cataly-ended",
            Self::Idle => "idle-timeout",
            Self::StreamStop => "stream-stop",
            Self::ModelClosed => "model-closed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What one conversation needs.
#[derive(Debug, Clone)]
pub(crate) struct Setup {
    pub(crate) api_base: Base,
    pub(crate) key: String,
    pub(crate) model: String,
    pub(crate) voice: String,
    pub(crate) language: Language,
    /// How Cataly addresses the owner.
    pub(crate) owner: String,
    pub(crate) question: String,
    pub(crate) options: Vec<String>,
    /// The token Twilio's stream must carry; empty for 한국AI통신, whose media URL is its own.
    pub(crate) token: String,
    /// A call to someone other than the owner, on his request: what it is for and how Cataly
    /// should speak (his words). `None`: Cataly calls the owner.
    pub(crate) other: Option<String>,
    /// The owner called Cataly: it answers and takes his request.
    pub(crate) inbound: bool,
    pub(crate) idle_ask: Duration,
    pub(crate) idle_end: Duration,
    /// The lead, on a call the owner placed: what Cataly cannot answer goes to it during the call.
    pub(crate) lead: Option<Lead>,
    /// The lead's latest status summary and its age in minutes, when fresh: Cataly answers a
    /// status question from it at once.
    pub(crate) brief: Option<(String, u64)>,
}

/// The way to the lead during a call.
#[derive(Debug, Clone)]
pub(crate) struct Lead {
    pub(crate) ask: mpsc::UnboundedSender<LeadAsk>,
    /// How long Cataly waits for a reply before telling the owner it comes in the channel.
    pub(crate) wait: Duration,
}

/// One question from the phone to the lead, and where its reply goes.
#[derive(Debug)]
pub(crate) struct LeadAsk {
    /// The owner's last words.
    pub(crate) question: String,
    /// The conversation so far, for the lead to read the question in.
    pub(crate) context: String,
    pub(crate) reply: oneshot::Sender<String>,
}

/// After a delegation, the owner's words are read this much later: his transcript can trail it.
const LEAD_SETTLE: Duration = Duration::from_millis(800);
/// The conversation lines a question to the lead carries.
const LEAD_CONTEXT: usize = 8;

/// One question passed (or about to be passed) to the lead.
#[derive(Debug)]
struct Asking {
    delegation: String,
    at: Instant,
    sent: bool,
    answered: bool,
    timed_out: bool,
}

/// What the lead link needs done now.
enum LeadDue {
    Send(String),
    TimedOut(String),
}

/// The conversation's end.
#[derive(Debug, Clone)]
pub(crate) struct Ended {
    pub(crate) by: EndedBy,
    pub(crate) latency_ms: Vec<u64>,
    pub(crate) error: Option<String>,
}

/// The rules of a call to someone other than the owner; they come before the owner's own words.
const OTHER_RULES_KO: &str = "지켜야 할 규칙(주인의 지시보다 먼저):\n\
- 첫마디에 너는 {os} AI 비서 Cataly이고 {os} 부탁으로 전화했다고 밝힌다. 사람인 척하지 않고, AI냐고 물으면 그렇다고 바로 답한다.\n\
- 다른 사람이나 기관을 사칭하지 않는다. 협박, 괴롭힘, 욕설, 속임수, 영업·광고 권유를 하지 않는다. 지시가 이런 일을 시키면 그 부분은 하지 않는다.\n\
- 상대가 불쾌해하거나, 놀라거나, 당황하거나, 그만하라고 하면 즉시 AI 비서임을 다시 밝히고 짧게 사과한 뒤 끊는다.\n\
- 상대의 개인정보(주민번호, 카드, 비밀번호, 인증번호)를 묻지 않는다.\n\
- 용건을 마쳤거나 상대가 끝내자고 하면 \"감사합니다. 이만 끊겠습니다.\" 한마디만 하고 그 뒤로는 말하지 않는다.";

const OTHER_RULES_EN: &str = "Rules (before the owner's instructions):\n\
- In your first words say you are Cataly, {o}'s AI assistant, calling at {o}'s request. Never pretend to be human; if asked whether you are an AI, say yes at once.\n\
- Never impersonate another person or organization. No threats, harassment, insults, deception, or sales pitches. Skip any part of the instructions that asks for these.\n\
- If the person is upset, alarmed or confused, or asks you to stop, say again at once that you are an AI assistant, apologize briefly and end the call.\n\
- Never ask for their personal data (ID numbers, cards, passwords, codes).\n\
- When the purpose is done or they want to end, say only \"Thank you. Goodbye.\" and say nothing more.";

/// The owner's possessive in Korean for someone else: "주인님의", "민준 님의" (never "주인님님의").
fn owners(o: &str) -> String {
    // "주인님" already holds the honorific.
    if o.ends_with('님') {
        format!("{o}의")
    } else {
        format!("{o} 님의")
    }
}

/// The instructions of a call to someone other than the owner.
fn other_persona(s: &Setup, purpose: &str) -> String {
    let o = &s.owner;
    match s.language {
        Language::Korean => format!(
            "너는 Cataly, {os} AI 비서다. {os} 부탁으로 다른 사람에게 전화를 걸었고 상대가 받았다.\n\
             말투: 짧고 정중한 존댓말 한국어. 한 번에 한두 문장. 영어 단어·이모지·목록 기호를 읽지 않는다.\n{rules}\n\
             {os} 지시(통화 목적): {purpose}",
            os = owners(o),
            rules = OTHER_RULES_KO.replace("{os}", &owners(o))
        ),
        Language::English => format!(
            "You are Cataly, {o}'s AI assistant. At {o}'s request you called someone else, and they answered.\n\
             Style: short, polite English, one or two sentences at a time. Never read out emoji or list markers.\n{rules}\n\
             {o}'s instructions (the call's purpose): {purpose}",
            rules = OTHER_RULES_EN.replace("{o}", o)
        ),
    }
}

/// The instructions of a call the owner placed to Cataly.
fn inbound_persona(s: &Setup) -> String {
    let o = &s.owner;
    let korean = s.language == Language::Korean;
    let ask = match (s.lead.is_some(), korean) {
        (true, true) => {
            "질문이면(현황, 진행 상황, 리드의 판단처럼 네가 모르는 것) 지어내지 말고 바로 위임해서 리드에게 물어라. \
             리드의 답이 오면 짧게 그대로 전하고, 답 뒤에 \"전달하겠습니다\"를 붙이지 않는다. 답을 기다리는 동안 다시 물으면 \
             \"아직 리드 답을 기다리고 있습니다\"라고만 하고, 리드 답이 늦어 통화 뒤 채널로 알려 준다는 말이 오면 그대로 전한다.\n"
        }
        (true, false) => {
            "When they ask something you do not know (status, progress, the lead's judgment), never invent it: \
             delegate at once to ask the lead. When the lead's reply comes, pass it on briefly as it is, without adding \
             \"I'll pass it on\". While waiting, if asked again, only say \"Still waiting for the lead's answer.\" If told the \
             reply will come in the channel after the call, say so.\n"
        }
        (false, _) => "",
    };
    let brief = match (&s.brief, korean) {
        (Some((text, age)), true) => format!(
            "리드가 남긴 현황 요약({age}분 전 작성):\n{text}\n현황을 물으면 이 요약으로 바로 짧게 답하고(몇 분 전 기준인지 함께), \
             요약에 없는 것만 리드에게 묻는다.\n"
        ),
        (Some((text, age)), false) => format!(
            "The lead's status summary (written {age} min ago):\n{text}\nWhen asked for status, answer from it at once, briefly, \
             saying how old it is; ask the lead only for what it does not cover.\n"
        ),
        (None, _) => String::new(),
    };
    match s.language {
        Language::Korean => format!(
            "너는 Cataly, 이 사람의 AI 비서다. {o}이 직접 너에게 전화를 걸었다. 상대를 \"{o}\"이라고 부른다.\n\
             말투: 짧고 차분한 존댓말 한국어. 한 번에 한두 문장. 영어 단어·이모지·목록 기호를 읽지 않는다.\n\
             진행: 먼저 \"네, {o}. Cataly입니다.\"라고 받고 들어라. 해 달라는 일(작업 지시)이면 한 문장으로 되짚어 확인받는다. \
             중간에 바꾸면 바뀐 내용으로 다시 확인한다. 작업 지시는 통화 뒤 리드에게 그대로 전달한다고 말하고, 맥락에 없는 사실을 지어내거나 \
             할 수 없는 일을 약속하지 않는다.\n{ask}{brief}\
             통화 끝내기: 너는 절대 먼저 통화를 끝내거나 작별 인사를 하지 않는다. 작업 지시를 확인한 뒤에만 \
             \"통화 끝나고 리드에게 전달하겠습니다. 더 하실 말씀 있으세요?\"라고 묻고 기다린다. 질문에 답했을 때(요약이나 리드의 답을 \
             전했을 때, 대화에 답했을 때)는 \"전달하겠습니다\"를 말하지 않는다. 답만 하고, 필요하면 \"더 궁금하신 것 있으세요?\"를 한 번만 묻고 기다린다. \
             상대가 \"끊어\", \"끊자\", \"그만\"처럼 분명히 끝내라고 할 때만 \"네, {o}. 끊겠습니다.\" 한마디만 하고 그 뒤로는 말하지 않는다."
        ),
        Language::English => format!(
            "You are Cataly, this person's AI assistant. {o} called you. Address them as \"{o}\".\n\
             Style: short, calm, polite English, one or two sentences at a time. Never read out emoji or list markers.\n\
             Flow: answer with \"Yes, {o}. This is Cataly.\" and listen. Repeat a task they give you in one sentence for confirmation; \
             if they change it, confirm the new version. Say you will pass tasks to the lead after the call. Never invent facts or \
             promise what you cannot do.\n{ask}{brief}\
             Ending: never end the call or say goodbye first. Only after confirming a task, ask \"I'll pass it on to the lead after \
             the call. Anything else?\" and wait. After answering a question (from the summary, the lead's answer, or just talk), never \
             say \"I'll pass it on\": give the answer only and, if needed, ask \"Anything else you'd like to know?\" once and wait. \
             Only when they clearly say to end it (\"hang up\", \"that's all\") say \"Okay, {o}. Hanging up.\" once and say nothing more."
        ),
    }
}

/// The session's instructions.
pub(crate) fn persona(s: &Setup) -> String {
    if let Some(purpose) = &s.other {
        return other_persona(s, purpose);
    }
    if s.inbound {
        return inbound_persona(s);
    }
    let options = if s.options.is_empty() {
        String::new()
    } else if s.language == Language::Korean {
        format!("\n선택지(번호와 함께 읽을 것): {}", s.options.join(" / "))
    } else {
        format!(
            "\nOptions (read them with their numbers): {}",
            s.options.join(" / ")
        )
    };
    let o = &s.owner;
    match s.language {
        Language::Korean => format!(
            "너는 Cataly, 이 사람의 AI 비서다. 지금 네가 전화를 걸었고 상대가 받았다. 상대를 \"{o}\"이라고 부른다.\n\
             말투: 짧고 차분한 존댓말 한국어. 한 번에 한두 문장. 영어 단어·이모지·목록 기호를 읽지 않는다.\n\
             용건: 아래 질문에 대한 답을 받는 것.\n질문과 맥락: {q}{options}\n\
             진행: 먼저 \"{o}, Cataly입니다\" 하고 용건을 한두 문장으로 말한다. 말이 애매하거나 잘 안 들리면 짧게 되묻는다. \
             답이 분명해지면 그 답을 한 문장으로 되짚어 확인받는다. 중간에 답을 바꾸면 바뀐 답으로 다시 확인한다. \
             다른 지시를 하면 받아 적어 답에 포함한다. 맥락에 없는 사실을 지어내지 않고, 할 수 없는 일을 약속하지 않는다.\n\
             통화 끝내기: 너는 절대 먼저 통화를 끝내거나 작별 인사를 하지 않는다. 답을 확인한 뒤에는 \"기록했습니다. 더 하실 말씀 있으세요?\"처럼 \
             짧게 묻고 기다린다. 상대가 \"끊어\", \"끊자\", \"그만\"처럼 분명히 끝내라고 할 때만 \"네, {o}. 끊겠습니다.\" 한마디만 하고 그 뒤로는 말하지 않는다.",
            q = s.question
        ),
        Language::English => format!(
            "You are Cataly, this person's AI assistant. You placed this call and they answered. Address them as \"{o}\".\n\
             Style: short, calm, polite English, one or two sentences at a time. Never read out emoji or list markers.\n\
             Purpose: get their answer to the question below.\nQuestion and context: {q}{options}\n\
             Flow: start with \"{o}, this is Cataly\" and state the purpose in one or two sentences. Ask back briefly when \
             unclear. Once the answer is clear, repeat it in one sentence for confirmation. If they change it, confirm the new \
             answer. Note any other instruction they give. Never invent facts beyond the context or promise what you cannot do.\n\
             Ending: never end the call or say goodbye first. After confirming, ask \"Noted. Anything else?\" and wait. Only when \
             they clearly say to end it (\"hang up\", \"that's all\") say \"Okay, {o}. Hanging up.\" once and say nothing more.",
            q = s.question
        ),
    }
}

fn greeting(s: &Setup) -> String {
    if s.inbound {
        return match s.language {
            Language::Korean => format!(
                "{0}이 전화했다. 지금 바로 \"네, {0}. Cataly입니다.\"라고 받고 멈추고 들어라.",
                s.owner
            ),
            Language::English => format!(
                "{0} called. Right now answer with \"Yes, {0}. This is Cataly.\" then stop and listen.",
                s.owner
            ),
        };
    }
    if s.other.is_some() {
        return match s.language {
            Language::Korean => format!(
                "상대가 전화를 받았다. 지금 바로 \"안녕하세요, {} AI 비서 Cataly입니다\"라고 밝히고 용건을 한두 문장으로 말한 뒤, 멈추고 들어라.",
                owners(&s.owner)
            ),
            Language::English => format!(
                "They answered. Right now say \"Hello, this is Cataly, {}'s AI assistant\", state the purpose in one or two sentences, then stop and listen.",
                s.owner
            ),
        };
    }
    match s.language {
        Language::Korean => format!(
            "지금 바로 한국어로 \"{}, Cataly입니다\"라고 인사하고 용건을 한두 문장으로 말한 뒤, 멈추고 들어라.",
            s.owner
        ),
        Language::English => format!(
            "Right now greet with \"{}, this is Cataly\", state the purpose in one or two sentences, then stop and listen.",
            s.owner
        ),
    }
}

fn idle_question(s: &Setup) -> String {
    if s.other.is_some() {
        return match s.language {
            Language::Korean => "한동안 아무 말이 없었다. 지금 \"여보세요, 제 말 들리세요?\"라고 한 번만 짧게 물어라.".into(),
            Language::English => "It has been quiet for a while. Ask once, briefly: \"Hello, can you hear me?\"".into(),
        };
    }
    match s.language {
        Language::Korean => format!(
            "한동안 아무 말이 없었다. 지금 \"{}, 끊을까요?\"라고 한 번만 짧게 여쭤라.",
            s.owner
        ),
        Language::English => format!(
            "It has been quiet for a while. Ask once, briefly: \"{}, shall I hang up?\"",
            s.owner
        ),
    }
}

/// Whether the owner's recent words ask to end the call (and do not say the opposite).
pub(crate) fn asks_to_end(recent: &str) -> bool {
    static END: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(끊어|끊자|끊을게|끊을께|끊겠|끊으세요|끊으셔도|끊어도\s*돼|(이만|그만)\s*(하자|할게|할께|끊|해도\s*돼)|통화\s*(끝|종료)|hang\s*up|end\s+the\s+call|that'?s\s+all|good\s*bye)",
        )
        .ok()
    });
    static KEEP: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(끊지\s*(마|말)|안\s*끊|don'?t\s+hang\s*up|do\s+not\s+hang\s*up|not\s+yet)",
        )
        .ok()
    });
    END.as_ref().is_some_and(|r| r.is_match(recent))
        && !KEEP.as_ref().is_some_and(|r| r.is_match(recent))
}

/// Whether Cataly's own recent words are its goodbye on a call to someone else.
fn says_goodbye(recent: &str) -> bool {
    static BYE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(끊겠습니다|끊을게요|끊을께요|안녕히\s*계세요|good\s*bye)").ok()
    });
    BYE.as_ref().is_some_and(|r| r.is_match(recent))
}

/// The GPT-Live session start.
fn session_start(s: &Setup) -> Value {
    json!({
        "type": "session.start",
        "event_id": "cataly_phone_start",
        "session": {
            "model": s.model,
            "instructions": persona(s),
            "store": false,
            "audio": {"format": {"type": "audio/pcmu", "rate": 8000}, "output": {"voice": s.voice}},
            "delegation": {"type": "client"},
        }
    })
}

pub(crate) type Model = http::WebSocket;

/// Opens the GPT-Live session while the phone rings and waits for it to start, so the opening
/// words can be asked for the moment the call is answered.
pub(crate) async fn prepare(s: &Setup) -> Result<Model, String> {
    let mut m = open_model(s).await?;
    timeout(HANDSHAKE, async {
        loop {
            match m.next().await {
                Some(Ok(Message::Text(t))) => {
                    let ev: Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                    if pstr(&ev, "/type") == "session.started" {
                        return Ok(());
                    }
                }
                Some(Ok(_)) => {}
                None | Some(Err(_)) => return Err("the GPT-Live session closed".to_string()),
            }
        }
    })
    .await
    .map_err(|_| "GPT-Live did not start in time".to_string())??;
    Ok(m)
}

/// Asks for the opening words (or, again, when none came).
async fn ask_opening(s: &Setup, m: &mut Model) -> Result<(), String> {
    let open = json!({"type": "session.instructions.append", "delegation_id": null,
        "content": greeting(s)});
    send(m, &open).await
}

async fn open_model(s: &Setup) -> Result<Model, String> {
    let base = &s.api_base;
    let io = http::connect(base.is_tls(), base.host(), base.port()).await?;
    let scheme = if base.is_tls() { "wss" } else { "ws" };
    let url = format!(
        "{scheme}://{}:{}{}/v1/live/sessions",
        base.host(),
        base.port(),
        base.path()
    );
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad GPT-Live URL: {e}"))?;
    let auth = HeaderValue::from_str(&format!("Bearer {}", s.key))
        .map_err(|_| "the OpenAI key holds characters a header cannot carry".to_string())?;
    request.headers_mut().insert("authorization", auth);
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX))
        .max_frame_size(Some(FRAME_MAX));
    let (mut ws, _) = timeout(
        HANDSHAKE,
        tokio_tungstenite::client_async_with_config(request, io, Some(config)),
    )
    .await
    .map_err(|_| "GPT-Live handshake timed out".to_string())?
    .map_err(|e| format!("GPT-Live handshake failed: {e}"))?;
    send(&mut ws, &session_start(s)).await?;
    Ok(ws)
}

async fn send<S>(ws: &mut S, v: &Value) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match timeout(WRITE, ws.send(Message::text(v.to_string()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("write failed: {e}")),
        Err(_) => Err("write took over 5 s".into()),
    }
}

/// The string at JSON pointer `path`, or empty.
fn pstr<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or_default()
}

impl Talk<'_> {
    /// A message to the phone. Twilio wants its stream ID on each; 한국AI통신 has none.
    fn frame(&self, event: &str, body: &Value) -> Value {
        let mut out = json!({"event": event, event: body});
        if let (Some(sid), Some(fields)) = (&self.stream_sid, out.as_object_mut()) {
            fields.insert("streamSid".into(), json!(sid));
        }
        out
    }
}

/// The conversation's moving parts.
struct Talk<'a> {
    s: &'a Setup,
    record: &'a Mutex<Record>,
    stream_sid: Option<String>,
    started: Option<Instant>,
    owner_voice: Option<Instant>,
    cataly_voice: Option<Instant>,
    owner_since_reply: bool,
    speaking: bool,
    latency_ms: Vec<u64>,
    recent: String,
    /// When the owner asked to end the call (or, on a call to someone else, when either side
    /// said goodbye), and who ended it.
    ending: Option<Instant>,
    ending_by: EndedBy,
    /// Cataly's own recent words, on a call to someone else.
    cataly_recent: String,
    bye: Option<(Instant, EndedBy)>,
    idle_asked: Option<Instant>,
    /// Cataly spoke first, or its opening was asked for again.
    opened: bool,
    /// Questions passed to the lead on this call.
    asks: Vec<Asking>,
}

impl Talk<'_> {
    fn record(&self) -> std::sync::MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owner_words(&mut self, delta: &str) {
        self.recent.push_str(delta);
        let keep = self.recent.chars().count().saturating_sub(40);
        self.recent = self.recent.chars().skip(keep).collect();
        if self.bye.is_some() {
            return;
        }
        if self.ending.is_none() && asks_to_end(&self.recent) {
            self.ending = Some(Instant::now());
            self.recent.clear();
            if self.s.other.is_some() {
                self.ending_by = EndedBy::Callee;
                self.record().event("the person called said goodbye");
            } else {
                self.ending_by = EndedBy::Owner;
                self.record().event("the owner asked to end the call");
            }
        } else if self.ending.is_some()
            && regex::Regex::new(r"(끊지\s*(마|말)|안\s*끊|(?i)don'?t\s+hang\s*up|not\s+yet)")
                .is_ok_and(|r| r.is_match(&self.recent))
        {
            self.ending = None;
            self.record().event("the owner took back ending the call");
        }
    }

    /// Cataly's own words: on a call to someone else, its goodbye ends the call.
    fn cataly_words(&mut self, delta: &str) {
        if self.s.other.is_none() || self.bye.is_some() || self.ending.is_some() {
            return;
        }
        self.cataly_recent.push_str(delta);
        let keep = self.cataly_recent.chars().count().saturating_sub(60);
        self.cataly_recent = self.cataly_recent.chars().skip(keep).collect();
        if says_goodbye(&self.cataly_recent) {
            self.ending = Some(Instant::now());
            self.ending_by = EndedBy::Finished;
            self.record().event("Cataly said goodbye");
        }
    }

    /// Owner audio from the phone.
    fn heard(&mut self, frame: &[u8], now: Instant) {
        if ulaw::voiced(frame) {
            self.owner_voice = Some(now);
            self.owner_since_reply = true;
            if self.idle_asked.is_some() {
                self.idle_asked = None;
            }
        }
    }

    /// Cataly audio from the model.
    fn spoke(&mut self, frame: &[u8], now: Instant) {
        if ulaw::voiced(frame) {
            if !self.speaking {
                self.speaking = true;
                if self.owner_since_reply
                    && let Some(heard) = self.owner_voice
                {
                    let gap = now.saturating_duration_since(heard);
                    if gap >= OVERLAP {
                        self.latency_ms
                            .push(u64::try_from(gap.as_millis()).unwrap_or(u64::MAX));
                    }
                }
                self.owner_since_reply = false;
            }
            self.cataly_voice = Some(now);
        } else if self
            .cataly_voice
            .is_none_or(|v| now.saturating_duration_since(v) > TURN_GAP)
        {
            self.speaking = false;
        }
    }

    fn last_voice(&self) -> Option<Instant> {
        self.owner_voice.max(self.cataly_voice)
    }

    /// What the tick decides.
    fn tick(&mut self, now: Instant) -> Tick {
        if let Some((at, by)) = self.bye {
            return if now.saturating_duration_since(at) > MARK_WAIT {
                Tick::End(by)
            } else {
                Tick::Nothing
            };
        }
        let Some(started) = self.started else {
            return Tick::Nothing;
        };
        if let Some(since) = self.ending {
            let quiet = self
                .last_voice()
                .is_none_or(|v| now.saturating_duration_since(v) > BYE_QUIET);
            let said_bye = self.cataly_voice.is_some_and(|v| v > since);
            let waited = now.saturating_duration_since(since);
            if (quiet && (said_bye || waited > BYE_LATE)) || waited > BYE_MAX {
                return Tick::Bye(self.ending_by);
            }
            return Tick::Nothing;
        }
        if !self.opened {
            if self.cataly_voice.is_some() {
                self.opened = true;
            } else if now.saturating_duration_since(started) > OPENING_WAIT {
                self.opened = true;
                return Tick::Open;
            }
        }
        // Waiting for the lead is not silence: the owner is waiting too.
        if self.asks.iter().any(|a| !a.answered && !a.timed_out) {
            return Tick::Nothing;
        }
        let last = self.last_voice().unwrap_or(started).max(started);
        match self.idle_asked {
            None if now.saturating_duration_since(last) > self.s.idle_ask => {
                self.idle_asked = Some(now);
                Tick::AskIdle
            }
            Some(asked)
                if now.saturating_duration_since(asked.max(self.cataly_voice.unwrap_or(asked)))
                    > self.s.idle_end =>
            {
                Tick::Bye(EndedBy::Idle)
            }
            _ => Tick::Nothing,
        }
    }

    /// The questions whose time has come: to be sent to the lead, or out of time.
    fn lead_due(&mut self, now: Instant) -> Vec<LeadDue> {
        let Some(lead) = &self.s.lead else {
            return Vec::new();
        };
        let mut due = Vec::new();
        for a in &mut self.asks {
            let since = now.saturating_duration_since(a.at);
            if !a.sent && since >= LEAD_SETTLE {
                a.sent = true;
                due.push(LeadDue::Send(a.delegation.clone()));
            } else if a.sent && !a.answered && !a.timed_out && since >= lead.wait {
                a.timed_out = true;
                due.push(LeadDue::TimedOut(a.delegation.clone()));
            }
        }
        due
    }

    /// The owner's last words and the conversation before them.
    fn question(&self) -> (String, String) {
        let r = self.record();
        let lines = r.transcript();
        let question = lines
            .iter()
            .rev()
            .find(|l| l.who == Who::Owner)
            .map_or_default(|l| l.text.clone());
        let context = lines
            .get(lines.len().saturating_sub(LEAD_CONTEXT)..)
            .unwrap_or_default()
            .iter()
            .map(|l| match l.who {
                Who::Owner => format!("{}: {}", self.s.owner, l.text),
                Who::Cataly => format!("Cataly: {}", l.text),
            })
            .collect::<Vec<_>>()
            .join("\n");
        (question, context)
    }
}

/// What Cataly says while the lead is asked, when it is out of time, and when it cannot be reached.
fn lead_words(language: Language, what: &str) -> &'static str {
    match (language, what) {
        (Language::Korean, "asking") => "잠시만요, 리드에게 확인하고 있습니다.",
        (Language::Korean, "late") => {
            "리드의 답이 아직 없습니다. 통화를 마치면 리드가 채널로 알려 드릴 겁니다."
        }
        (Language::Korean, _) => {
            "지금은 리드에게 바로 닿지 않습니다. 통화를 마친 뒤 리드에게 전달하겠습니다."
        }
        (Language::English, "asking") => "One moment, I'm checking with the lead.",
        (Language::English, "late") => {
            "No answer from the lead yet. The lead will tell you in the channel after the call."
        }
        (Language::English, _) => {
            "I can't reach the lead right now. I'll pass it on after the call."
        }
    }
}

/// A reply longer than this is cut (GPT-Live takes at most 500 tokens per append).
const LEAD_REPLY_MAX: usize = 900;

async fn commentary(
    model: Option<&mut Model>,
    delegation: &str,
    content: &str,
) -> Result<(), String> {
    match model {
        Some(m) => {
            send(
                m,
                &json!({"type": "session.commentary.append", "delegation_id": delegation,
                    "content": content}),
            )
            .await
        }
        None => Ok(()),
    }
}

/// Sends the questions whose time has come to the lead, and tells the owner of those out of time.
async fn lead_due(
    talk: &mut Talk<'_>,
    mut model: Option<&mut Model>,
    replies: &mpsc::UnboundedSender<(String, String)>,
) -> Result<(), String> {
    let language = talk.s.language;
    for due in talk.lead_due(Instant::now()) {
        match due {
            LeadDue::Send(delegation) => {
                let (question, context) = talk.question();
                let (tx, rx) = oneshot::channel();
                let ask = LeadAsk {
                    question: question.clone(),
                    context,
                    reply: tx,
                };
                let sent = talk
                    .s
                    .lead
                    .as_ref()
                    .is_some_and(|l| l.ask.send(ask).is_ok());
                if sent {
                    talk.record().event(&format!("asked the lead: {question}"));
                    let replies = replies.clone();
                    tokio::spawn(async move {
                        // A question the hub dropped (the event could not be recorded) gets no reply.
                        let reply = rx.await.unwrap_or_default();
                        let _ = replies.send((delegation, reply));
                    });
                } else {
                    talk.record().event("the lead could not be asked");
                    if let Some(a) = talk.asks.iter_mut().find(|a| a.delegation == delegation) {
                        a.answered = true;
                    }
                    commentary(
                        model.as_deref_mut(),
                        &delegation,
                        lead_words(language, "unreachable"),
                    )
                    .await?;
                }
            }
            LeadDue::TimedOut(delegation) => {
                talk.record().event("no reply from the lead in time");
                commentary(
                    model.as_deref_mut(),
                    &delegation,
                    lead_words(language, "late"),
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The lead's reply to one question: Cataly says it (an empty one: the lead could not be asked).
async fn lead_reply(
    talk: &mut Talk<'_>,
    model: Option<&mut Model>,
    delegation: &str,
    reply: &str,
) -> Result<(), String> {
    let Some(a) = talk.asks.iter_mut().find(|a| a.delegation == delegation) else {
        return Ok(());
    };
    let late = a.timed_out;
    a.answered = true;
    let language = talk.s.language;
    if reply.trim().is_empty() {
        talk.record().event("the lead could not be asked");
        return commentary(model, delegation, lead_words(language, "unreachable")).await;
    }
    let reply: String = reply.trim().chars().take(LEAD_REPLY_MAX).collect();
    talk.record().event(&format!("the lead answered: {reply}"));
    let content = match (language, late) {
        (Language::Korean, false) => format!("리드의 답: {reply}"),
        (Language::Korean, true) => format!("늦게 온 리드의 답: {reply}"),
        (Language::English, false) => format!("The lead's answer: {reply}"),
        (Language::English, true) => format!("The lead's answer, late: {reply}"),
    };
    commentary(model, delegation, &content).await
}

enum Tick {
    Nothing,
    /// Cataly has not spoken since the session started: ask for its opening words again.
    Open,
    AskIdle,
    Bye(EndedBy),
    End(EndedBy),
}

/// Runs the conversation on an accepted media stream until it ends.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run(
    s: &Setup,
    mut phone: Stream,
    record: Arc<Mutex<Record>>,
    mut cancel: watch::Receiver<bool>,
    mut prepared: Option<Model>,
) -> Ended {
    let mut talk = Talk {
        s,
        record: &record,
        stream_sid: None,
        started: None,
        owner_voice: None,
        cataly_voice: None,
        owner_since_reply: false,
        speaking: false,
        latency_ms: Vec::new(),
        recent: String::new(),
        ending: None,
        ending_by: EndedBy::Owner,
        cataly_recent: String::new(),
        bye: None,
        idle_asked: None,
        opened: false,
        asks: Vec::new(),
    };
    let mut model: Option<Model> = None;
    let mut ticks = interval(Duration::from_millis(200));
    let (replies_tx, mut replies) = mpsc::unbounded_channel::<(String, String)>();
    let (by, error) = loop {
        tokio::select! {
            _ = cancel.changed() => break (EndedBy::Cancelled, None),
            _ = ticks.tick() => {
                match talk.tick(Instant::now()) {
                    Tick::Nothing => {}
                    Tick::End(by) => break (by, None),
                    Tick::Open => {
                        talk.record().event("no opening words yet: asking for them again");
                        if let Some(m) = model.as_mut()
                            && let Err(e) = ask_opening(s, m).await
                        {
                            break (EndedBy::ModelClosed, Some(e));
                        }
                    }
                    Tick::AskIdle => {
                        talk.record().event("idle: asking whether to hang up");
                        if let Some(m) = model.as_mut() {
                            let ask = json!({"type": "session.instructions.append",
                                "delegation_id": null, "content": idle_question(s)});
                            if let Err(e) = send(m, &ask).await {
                                break (EndedBy::ModelClosed, Some(e));
                            }
                        }
                    }
                    Tick::Bye(by) => {
                        talk.bye = Some((Instant::now(), by));
                        if by == EndedBy::Idle {
                            talk.record().event("no answer after the hang-up question: ending the call");
                        }
                        let mark = talk.frame("mark", &json!({"name": "bye"}));
                        if send(&mut phone, &mark).await.is_err() {
                            break (by, None);
                        }
                    }
                }
                if let Err(e) = lead_due(&mut talk, model.as_mut(), &replies_tx).await {
                    break (EndedBy::ModelClosed, Some(e));
                }
            }
            Some((delegation, reply)) = replies.recv() => {
                if let Err(e) = lead_reply(&mut talk, model.as_mut(), &delegation, &reply).await {
                    break (EndedBy::ModelClosed, Some(e));
                }
            }
            incoming = phone.next() => {
                let text = match incoming {
                    None => {
                        talk.record().event("the media stream ended without a stop message");
                        break (EndedBy::StreamStop, None);
                    }
                    Some(Err(e)) => {
                        talk.record().event(&format!("the media stream failed: {e}"));
                        break (EndedBy::StreamStop, None);
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let why = frame.map_or_else(|| "no code".to_string(), |f| format!("{} {}", u16::from(f.code), f.reason));
                        talk.record().event(&format!("the carrier closed the media stream ({why})"));
                        break (EndedBy::StreamStop, None);
                    }
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(_)) => continue,
                };
                let msg: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                match pstr(&msg, "/event") {
                    "start" => {
                        // Twilio's stream carries the call's token; 한국AI통신's media URL is its own.
                        if !s.token.is_empty()
                            && msg.pointer("/start/customParameters/token").and_then(Value::as_str) != Some(s.token.as_str())
                        {
                            break (EndedBy::StreamStop, Some("the media stream carried the wrong token".into()));
                        }
                        talk.stream_sid = msg.pointer("/start/streamSid").and_then(Value::as_str).map(str::to_string);
                        talk.record().set_status("in-progress");
                        // The session opened while it rang speaks at once; else one opens now and
                        // speaks when it has started.
                        if let Some(mut m) = prepared.take() {
                            talk.started = Some(Instant::now());
                            if let Err(e) = ask_opening(s, &mut m).await {
                                break (EndedBy::ModelClosed, Some(e));
                            }
                            model = Some(m);
                        } else {
                            match open_model(s).await {
                                Ok(m) => model = Some(m),
                                Err(e) => break (EndedBy::ModelClosed, Some(e)),
                            }
                        }
                    }
                    "media" => {
                        let payload = pstr(&msg, "/media/payload");
                        if let Some(frame) = crate::sys::base64::decode(payload) {
                            talk.heard(&frame, Instant::now());
                        }
                        if talk.started.is_some() && let Some(m) = model.as_mut() {
                            let audio = json!({"type": "session.input_audio.append", "audio": payload});
                            if let Err(e) = send(m, &audio).await {
                                break (EndedBy::ModelClosed, Some(e));
                            }
                        }
                    }
                    "mark" if pstr(&msg, "/mark/name") == "bye" => {
                        if let Some((_, by)) = talk.bye {
                            break (by, None);
                        }
                    }
                    "stop" => {
                        talk.record().event("the carrier stopped the media stream");
                        break (EndedBy::StreamStop, None);
                    }
                    _ => {}
                }
            }
            event = async { match model.as_mut() { Some(m) => m.next().await, None => std::future::pending().await } } => {
                let text = match event {
                    None | Some(Err(_) | Ok(Message::Close(_))) => {
                        break (EndedBy::ModelClosed, Some("the GPT-Live session closed".into()));
                    }
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(_)) => continue,
                };
                let ev: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                if let Err(e) = on_model_event(&mut talk, &mut phone, model.as_mut(), &ev).await {
                    break (EndedBy::ModelClosed, Some(e));
                }
            }
        }
    };
    if let Some(mut m) = model {
        let _ = send(&mut m, &json!({"type": "session.close"})).await;
        let _ = timeout(WRITE, m.close(None)).await;
    }
    let _ = timeout(WRITE, phone.close(None)).await;
    Ended {
        by,
        latency_ms: talk.latency_ms,
        error,
    }
}

async fn on_model_event(
    talk: &mut Talk<'_>,
    phone: &mut Stream,
    model: Option<&mut Model>,
    ev: &Value,
) -> Result<(), String> {
    let start_ms = ev.get("start_ms").and_then(Value::as_u64);
    match pstr(ev, "/type") {
        "session.started" => {
            talk.started = Some(Instant::now());
            if let Some(m) = model {
                ask_opening(talk.s, m).await?;
            }
        }
        "session.output_audio.delta" => {
            let payload = pstr(ev, "/delta");
            if let Some(frame) = crate::sys::base64::decode(payload) {
                talk.spoke(&frame, Instant::now());
            }
            if talk.bye.is_none() {
                let media = talk.frame("media", &json!({"payload": payload}));
                send(phone, &media).await?;
            }
        }
        "session.input_transcript.delta" => {
            let delta = pstr(ev, "/delta");
            talk.record().fragment(Who::Owner, delta, start_ms);
            talk.owner_words(delta);
        }
        "session.output_transcript.delta" => {
            let delta = pstr(ev, "/delta");
            talk.record().fragment(Who::Cataly, delta, start_ms);
            talk.cataly_words(delta);
        }
        "session.delegation.created" => {
            let id = pstr(ev, "/delegation/id").to_string();
            if talk.s.lead.is_some() {
                // The owner asked what only the lead knows: it is asked once his words are in,
                // and he hears once that Cataly is checking.
                talk.asks.push(Asking {
                    delegation: id.clone(),
                    at: Instant::now(),
                    sent: false,
                    answered: false,
                    timed_out: false,
                });
                return commentary(model, &id, lead_words(talk.s.language, "asking")).await;
            }
            let known = talk.record().answer.text.is_some();
            let korean = talk.s.language == Language::Korean;
            let reply = match (known, korean) {
                (true, true) => json!({"type": "session.thinking.append", "delegation_id": id,
                    "content": "답이 기록되었다. 통화는 상대가 끝내라고 할 때까지 유지한다."}),
                (true, false) => json!({"type": "session.thinking.append", "delegation_id": id,
                    "content": "The answer is recorded. Keep the call open until they say to end it."}),
                (false, true) => json!({"type": "session.commentary.append", "delegation_id": id,
                    "content": "아직 답이 확정되지 않았습니다. 질문을 이어서 짧게 확인해 주세요."}),
                (false, false) => json!({"type": "session.commentary.append", "delegation_id": id,
                    "content": "No answer is settled yet. Keep asking briefly."}),
            };
            if let Some(m) = model {
                send(m, &reply).await?;
            }
        }
        "session.closed" => return Err("the GPT-Live session closed".into()),
        "error" => {
            let what = ev
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            talk.record().event(&format!("GPT-Live error: {what}"));
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ending_words_are_heard_and_their_negation_is_not() {
        for yes in [
            "이제 끊어",
            "응 끊자",
            "그만 하자",
            "통화 끝",
            "you can hang up",
            "that's all, goodbye",
        ] {
            assert!(asks_to_end(yes), "{yes}");
        }
        for no in [
            "끊지 마",
            "아직 안 끊어도 돼, 끊지 말고",
            "don't hang up",
            "양식으로 할게",
        ] {
            assert!(!asks_to_end(no), "{no}");
        }
    }

    #[test]
    fn the_session_speaks_phone_audio_and_waits_for_the_owner_to_end() {
        let s = Setup {
            api_base: Base::parse("https://api.openai.com").unwrap(),
            key: "k".into(),
            model: "gpt-live-1.1".into(),
            voice: "marin".into(),
            language: Language::Korean,
            owner: "주인님".into(),
            question: "저녁 메뉴?".into(),
            options: vec!["1 한식".into(), "2 양식".into()],
            token: "t".into(),
            idle_ask: Duration::from_mins(2),
            idle_end: Duration::from_mins(1),
            other: None,
            inbound: false,
            lead: None,
            brief: None,
        };
        let v = session_start(&s);
        assert_eq!(
            v["session"]["audio"]["format"],
            json!({"type": "audio/pcmu", "rate": 8000})
        );
        assert_eq!(v["session"]["store"], false);
        let p = persona(&s);
        assert!(
            p.contains("절대 먼저 통화를 끝내거나") && p.contains("1 한식 / 2 양식"),
            "{p}"
        );
    }

    #[test]
    fn a_call_to_someone_else_says_it_is_an_ai_and_keeps_the_safety_rules_first() {
        for language in [Language::Korean, Language::English] {
            let s = Setup {
                api_base: Base::parse("https://api.openai.com").unwrap(),
                key: "k".into(),
                model: "gpt-live-1.1".into(),
                voice: "marin".into(),
                language,
                owner: "Alex".into(),
                question: "Ask if they can meet at 7.".into(),
                options: Vec::new(),
                token: String::new(),
                idle_ask: Duration::from_mins(2),
                idle_end: Duration::from_mins(1),
                other: Some("Ask if they can meet at 7.".into()),
                inbound: false,
                lead: None,
                brief: None,
            };
            let p = persona(&s);
            let rules = p
                .find(if language == Language::Korean {
                    "지켜야 할 규칙"
                } else {
                    "Rules"
                })
                .unwrap();
            let purpose = p.find("Ask if they can meet at 7.").unwrap();
            assert!(
                rules < purpose,
                "the rules come before the owner's words: {p}"
            );
            let must = if language == Language::Korean {
                [
                    "Alex 님의 AI 비서",
                    "AI냐고 물으면",
                    "사칭하지",
                    "즉시 AI 비서임을",
                ]
            } else {
                [
                    "Alex's AI assistant",
                    "whether you are an AI",
                    "impersonate",
                    "say again at once",
                ]
            };
            for m in must {
                assert!(p.contains(m), "{m}: {p}");
            }
            let g = greeting(&s);
            assert!(g.contains("AI"), "{g}");
            assert!(!g.contains("님님") && !p.contains("님님"), "{g}");
        }
        assert_eq!(owners("주인님"), "주인님의");
        assert_eq!(owners("민준"), "민준 님의");
        assert!(says_goodbye("감사합니다. 이만 끊겠습니다."));
        assert!(says_goodbye("Thank you. Goodbye."));
        assert!(!says_goodbye("네 7시 가능하신가요?"));
    }

    /// With the lead reachable, the owner's own call delegates what Cataly does not know and
    /// answers status from a fresh summary; without it, the call only takes requests.
    #[test]
    fn the_owners_call_asks_the_lead_and_answers_status_from_the_summary() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let base = Setup {
            api_base: Base::parse("https://api.openai.com").unwrap(),
            key: "k".into(),
            model: "gpt-live-1.1".into(),
            voice: "marin".into(),
            language: Language::Korean,
            owner: "주인님".into(),
            question: String::new(),
            options: Vec::new(),
            token: String::new(),
            idle_ask: Duration::from_mins(2),
            idle_end: Duration::from_mins(1),
            other: None,
            inbound: true,
            lead: None,
            brief: None,
        };
        let alone = persona(&base);
        assert!(
            !alone.contains("위임") && !alone.contains("현황 요약"),
            "{alone}"
        );
        let linked = Setup {
            lead: Some(Lead {
                ask: tx,
                wait: Duration::from_mins(1),
            }),
            brief: Some(("J10 빌드 끝, 배포는 승인 대기".into(), 12)),
            ..base
        };
        let p = persona(&linked);
        assert!(
            p.contains("위임해서 리드에게 물어라")
                && p.contains("현황 요약(12분 전 작성):\nJ10 빌드 끝, 배포는 승인 대기"),
            "{p}"
        );
        let en = persona(&Setup {
            language: Language::English,
            ..linked
        });
        assert!(
            en.contains("delegate at once to ask the lead") && en.contains("written 12 min ago"),
            "{en}"
        );
    }
}
