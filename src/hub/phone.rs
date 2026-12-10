//! The `phone.*` ops of Cataly's tool (`docs/phone.md`): setup on the owner's word, status, calls
//! and escalations, and the rules every call passes in code: the owner's three tiers of hours,
//! the daily cap and one call at a time. A call's end reaches Cataly as `phone.ended`.
//!
//! An escalation is a blocking question already asked in a room: the call waits
//! `escalate_after`, and any owner message in that room meanwhile drops it. Escalations are kept
//! in `<state>/phone/pending.json`, so a hub restart keeps them.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use super::Hub;
use crate::config::Config;
use crate::config::phone::Carrier;
use crate::config::phone::{PhoneSettings, Tier, Window, e164};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::params as p;
use crate::phone::{self, Ask, Keys, koreaaitel, twilio};
use crate::sys::now_ms;

/// How often pending escalations are looked at.
const TICK: Duration = Duration::from_secs(15);
/// Escalations kept at most.
const PENDING_MAX: usize = 20;
/// How long Cataly keeps the owner waiting on the phone for the lead's reply.
const LEAD_WAIT: Duration = Duration::from_secs(60);
/// The lead's status summary for calls (`phone.brief`), in the phone folder.
const BRIEF_FILE: &str = "brief.md";
/// An older summary is not read to him.
const BRIEF_FRESH: Duration = Duration::from_hours(3);
/// The summary's longest text, in characters.
const BRIEF_MAX: usize = 2000;

/// One escalation waiting for its time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub(crate) id: String,
    pub(crate) ask: Ask,
    /// `<relay>:<room>` where the question was asked.
    pub(crate) room: String,
    pub(crate) asked_ms: i64,
    pub(crate) due_ms: i64,
    /// The reason that lets it call in avoid hours.
    #[serde(default)]
    pub(crate) urgent: Option<String>,
}

/// The call running now.
#[derive(Debug, Clone)]
struct Running {
    id: String,
    question: String,
    live: PathBuf,
}

/// A question from the phone waiting for the lead's `phone.reply`.
#[derive(Debug)]
struct Asked {
    id: String,
    call: String,
    reply: oneshot::Sender<String>,
}

#[derive(Debug, Default)]
struct State {
    running: Option<Running>,
    pending: Vec<Pending>,
    /// The local day and the calls placed on it: to the owner, and to other people.
    today: Option<(jiff::civil::Date, u32)>,
    today_others: Option<(jiff::civil::Date, u32)>,
    last: Option<String>,
    /// Questions from a running call, waiting for the lead.
    asks: Vec<Asked>,
    /// 한국AI통신: the number's resident agent connection, when incoming calls are on.
    agent: Option<koreaaitel::Agent>,
    /// The resident connection's last problem, for `phone.status`.
    line_error: Option<String>,
}

/// The hub's phone state.
pub(crate) struct Phone {
    dir: PathBuf,
    state: Mutex<State>,
}

/// What the hours allow now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Call,
    /// Refused now; the next call time when there is one.
    Wait(String, Option<jiff::Zoned>),
}

fn zone(settings: &PhoneSettings) -> jiff::tz::TimeZone {
    settings
        .zone
        .as_deref()
        .and_then(|z| jiff::tz::TimeZone::get(z).ok())
        .unwrap_or_else(jiff::tz::TimeZone::system)
}

/// The hours rule for a call Cataly places: never refuses, avoid needs a reason.
pub(crate) fn decide(settings: &PhoneSettings, at: &jiff::Zoned, urgent: Option<&str>) -> Decision {
    let next = || settings.hours.next_call(at);
    match settings.hours.tier_at(at) {
        Tier::Call => Decision::Call,
        Tier::Avoid if urgent.is_some_and(|r| r.trim().chars().count() >= 10) => Decision::Call,
        Tier::Avoid => Decision::Wait(
            "this is an avoid hour: only a truly urgent call, with urgent: true and a reason \
             (what is lost by waiting)"
                .into(),
            next(),
        ),
        Tier::Never => Decision::Wait("the owner never wants calls at this hour".into(), next()),
    }
}

/// How long the resident connection waits after a failure, at most; after another program took
/// the number, it waits this long before trying again.
const LINE_BACKOFF_MAX: Duration = Duration::from_mins(5);

/// What to do with a call coming in to the number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The owner, and no call is running: Cataly answers.
    Take,
    /// Someone else, or a call is running: refused as busy.
    Refuse,
}

/// The rule for an incoming call: only the owner's own phone, one call at a time.
pub(crate) fn answer_for(settings: &PhoneSettings, from: &str, busy: bool) -> Answer {
    let digits = |n: &str| -> String {
        koreaaitel::domestic(n)
            .chars()
            .filter(char::is_ascii_digit)
            .collect()
    };
    let from = digits(from);
    let owner = settings.to.as_deref().map(digits);
    if !busy && !from.is_empty() && owner.as_deref() == Some(from.as_str()) {
        Answer::Take
    } else {
        Answer::Refuse
    }
}

/// The settings that want the resident connection: 한국AI통신 with incoming calls on.
fn wants_line(hub: &Hub) -> Option<PhoneSettings> {
    hub.config()
        .phone
        .on()
        .filter(|s| s.carrier == Carrier::KoreaAiTel && s.inbound)
        .cloned()
}

/// What the line depends on: a change to any of these takes a new connection.
fn line_key(
    s: &PhoneSettings,
) -> (
    Option<&str>,
    Option<&std::path::Path>,
    &crate::relay::http::Base,
) {
    (
        s.from.as_deref(),
        s.koreaaitel_file.as_deref(),
        &s.koreaaitel_base,
    )
}

/// Keeps the number's agent connection while incoming calls are on: answers the owner's calls,
/// refuses the rest, and lends the connection to Cataly's own calls (so no other connection is
/// needed). Reconnects with backoff; lets go when the setting turns off.
async fn line(hub: Arc<Hub>, mut stop: watch::Receiver<bool>) {
    let mut backoff = Duration::from_secs(5);
    loop {
        let wait = match wants_line(&hub) {
            None => {
                let mut s = hub.phone.state();
                s.agent = None;
                s.line_error = None;
                Duration::from_secs(30)
            }
            Some(settings) => match hold(&hub, &settings, &mut stop).await {
                Ok(()) => return,
                Err(why) => {
                    crate::log::warn("phone line closed", &[("why", &why)]);
                    let taken = why.contains("another program");
                    {
                        let mut s = hub.phone.state();
                        s.agent = None;
                        s.line_error = Some(why);
                    }
                    let wait = if taken { LINE_BACKOFF_MAX } else { backoff };
                    backoff = (backoff * 2).min(LINE_BACKOFF_MAX);
                    wait
                }
            },
        };
        tokio::select! {
            _ = stop.changed() => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Holds one agent connection until it closes (`Err` with why), the setting changes (`Err`), or
/// the hub stops (`Ok`).
async fn hold(
    hub: &Arc<Hub>,
    settings: &PhoneSettings,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let phone::Line::KoreaAiTel(kat) = phone::Line::read(settings, &hub.paths.config_file)? else {
        return Err("incoming calls need provider = \"koreaaitel\"".into());
    };
    let from = settings
        .from
        .clone()
        .ok_or("the 070 number (from) is not set")?;
    let agent = kat.agent(&from).await?;
    let mut events = agent.subscribe();
    {
        let mut s = hub.phone.state();
        s.agent = Some(agent.clone());
        s.line_error = None;
    }
    crate::log::info("phone line open", &[("number", &phone::mask(&from))]);
    loop {
        tokio::select! {
            _ = stop.changed() => return Ok(()),
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                // Only a change to the line itself reconnects, and never under a running call.
                let changed = wants_line(hub).is_none_or(|now| line_key(&now) != line_key(settings));
                if changed && hub.phone.state().running.is_none() {
                    return Err("the phone line settings changed".into());
                }
            }
            event = events.recv() => {
                let v = match event {
                    Ok(v) => v,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err("the agent connection closed".into());
                    }
                };
                let field = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                match field("event").as_str() {
                    "call.incoming" => incoming(hub, &agent, &field("callId"), &field("from"), &field("mediaUrl")),
                    "agent.closed" => return Err(field("reason")),
                    _ => {}
                }
            }
        }
    }
}

/// One incoming call: the owner's is answered and runs as a call; any other is refused.
fn incoming(hub: &Arc<Hub>, agent: &koreaaitel::Agent, call: &str, from: &str, media_url: &str) {
    let busy = hub.phone.state().running.is_some();
    // The settings of now, not those the line opened with.
    let settings = wants_line(hub);
    let take = settings
        .as_ref()
        .is_some_and(|s| answer_for(s, from, busy) == Answer::Take);
    let Some(settings) = settings.filter(|_| take && !call.is_empty() && !media_url.is_empty())
    else {
        agent.send(serde_json::json!({"event": "call.reject", "callId": call, "reason": "busy"}));
        crate::log::info(
            "phone call refused",
            &[
                ("from", &phone::mask(from)),
                ("why", &if busy { "busy" } else { "not the owner" }),
            ],
        );
        return;
    };
    agent.send(serde_json::json!({"event": "call.accept", "callId": call}));
    let config = hub.config();
    let ask = Ask {
        question: "The owner called Cataly: take his request.".into(),
        options: Vec::new(),
        callee: None,
        incoming: Some(phone::call::Incoming {
            call: call.to_string(),
            media_url: media_url.to_string(),
        }),
    };
    let today = jiff::Zoned::now().with_time_zone(zone(&settings)).date();
    if let Err(e) = start(
        hub,
        &config,
        &settings,
        &new_id(),
        &ask,
        "incoming call from the owner",
        today,
    ) {
        crate::log::warn("phone incoming call failed", &[("error", &e)]);
    }
}

/// The country calling code of an E.164 number (ITU-T E.164 assignment: 1 and 7 are one digit,
/// the two-digit codes are listed, the rest take three).
fn calling_code(number: &str) -> &str {
    const TWO: [&str; 44] = [
        "20", "27", "30", "31", "32", "33", "34", "36", "39", "40", "41", "43", "44", "45", "46",
        "47", "48", "49", "51", "52", "53", "54", "55", "56", "57", "58", "60", "61", "62", "63",
        "64", "65", "66", "81", "82", "84", "86", "90", "91", "92", "93", "94", "95", "98",
    ];
    let digits = number.strip_prefix('+').unwrap_or(number);
    let len = if digits.starts_with('1') || digits.starts_with('7') {
        1
    } else if TWO.iter().any(|c| digits.starts_with(c)) {
        2
    } else {
        3
    };
    digits.get(..len).unwrap_or(digits)
}

/// The time zone of the person called: the one given, or the owner's when the number is in the
/// owner's country.
pub(crate) fn callee_zone(
    settings: &PhoneSettings,
    number: &str,
    given: Option<&str>,
) -> Result<jiff::tz::TimeZone, String> {
    if let Some(z) = given {
        return jiff::tz::TimeZone::get(z)
            .map_err(|_| format!("zone: {z} is not an IANA time zone"));
    }
    let country = |n: &str| calling_code(n).to_string();
    match &settings.to {
        Some(owner) if country(owner) == country(number) => Ok(zone(settings)),
        _ => Err(
            "zone: the person is in another country than the owner; give their IANA zone \
                  (such as Europe/London) so their quiet hours are kept"
                .into(),
        ),
    }
}

/// The quiet-hours rule for a call to someone else, at `at` in their zone: refused with the next
/// allowed time (if any in eight days) when Cataly must not call them now.
pub(crate) fn quiet_for_callee(
    settings: &PhoneSettings,
    at: &jiff::Zoned,
) -> Result<(), Option<jiff::Zoned>> {
    let hours = crate::config::phone::Hours {
        call: Some(Window::parse("daily 00:00-24:00").into_iter().collect()),
        avoid: Vec::new(),
        never: settings.others_quiet.clone(),
    };
    if hours.tier_at(at) == Tier::Never {
        Err(hours.next_call(at))
    } else {
        Ok(())
    }
}

/// The checks of a call to someone else that need no clock: a real number that is not the
/// owner's or Cataly's own, instructions long enough to say what the call is for, calls to
/// others not turned off.
pub(crate) fn check_callee(
    settings: &PhoneSettings,
    number: &str,
    purpose: &str,
) -> Result<(), String> {
    if settings.others_daily_calls == 0 {
        return Err("calls to other people are off (others_daily_calls = 0)".into());
    }
    if !e164(number) {
        return Err(
            "number: expected an E.164 number such as +15555550100 (country code first)".into(),
        );
    }
    if settings.to.as_deref() == Some(number) {
        return Err("number: that is the owner's own phone; call him without number".into());
    }
    if settings.from.as_deref() == Some(number) {
        return Err("number: that is Cataly's own carrier number".into());
    }
    if purpose.trim().chars().count() < 10 {
        return Err(
            "question: the owner's instructions for the call: who it is for, what to say or ask, \
                    at least 10 characters"
                .into(),
        );
    }
    Ok(())
}

/// `phone.call` with `number`: a call to someone else, only on the owner's own request.
async fn call_other(
    hub: &Arc<Hub>,
    config: &Config,
    settings: &PhoneSettings,
    input: &Value,
    number: &str,
) -> Result<String, String> {
    if p::MESSAGE.text(input).is_none() {
        return Err(
            "a call to someone else needs the owner's own request: confirm the number and \
                    the purpose with him first, then pass his message (message) that asked for it"
                .into(),
        );
    }
    let word = super::owner::word(&hub.store, input).await?;
    let number: String = number
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '(' | ')'))
        .collect();
    let purpose = p::QUESTION.need(input, 2000, false)?;
    check_callee(settings, &number, purpose)?;
    let tz = callee_zone(settings, &number, p::ZONE.text(input))?;
    let at = jiff::Zoned::now().with_time_zone(tz);
    if let Err(next) = quiet_for_callee(settings, &at) {
        return Err(format!(
            "no call: it is {} where they are, inside their quiet hours ({}). Next allowed time: {}",
            at.strftime("%H:%M"),
            settings
                .others_quiet
                .iter()
                .map(|w| w.text())
                .collect::<Vec<_>>()
                .join("; "),
            when(next.as_ref())
        ));
    }
    let ask = Ask {
        question: purpose.to_string(),
        options: Vec::new(),
        callee: Some(number.clone()),
        incoming: None,
    };
    let today = jiff::Zoned::now().with_time_zone(zone(settings)).date();
    start(
        hub,
        config,
        settings,
        &new_id(),
        &ask,
        &format!("requested by {} for {}", word.tag(), phone::mask(&number)),
        today,
    )
}

fn when(z: Option<&jiff::Zoned>) -> String {
    z.map_or_else(
        || "no call time in the next 8 days".into(),
        |z| z.strftime("%Y-%m-%d %H:%M %Z (%a)").to_string(),
    )
}

impl Phone {
    pub(crate) fn new(state_dir: &std::path::Path) -> Arc<Self> {
        let dir = phone::dir(state_dir);
        let pending = std::fs::read(dir.join(phone::PENDING_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            dir,
            state: Mutex::new(State {
                pending,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lead's status summary and its age in minutes, when it is fresh enough to read out.
    fn brief(&self) -> Option<(String, u64)> {
        let file = self.dir.join(BRIEF_FILE);
        let age = std::fs::metadata(&file)
            .ok()?
            .modified()
            .ok()?
            .elapsed()
            .ok()?;
        if age > BRIEF_FRESH {
            return None;
        }
        let text = std::fs::read_to_string(&file).ok()?;
        let text: String = text.trim().chars().take(BRIEF_MAX).collect();
        (!text.is_empty()).then_some((text, age.as_secs() / 60))
    }

    fn save(&self, pending: &[Pending]) {
        let file = self.dir.join(phone::PENDING_FILE);
        let written = crate::sys::fs::ensure_private_dir(&self.dir)
            .map_err(|e| e.to_string())
            .and_then(|()| serde_json::to_vec(pending).map_err(|e| e.to_string()))
            .and_then(|bytes| {
                if file.exists() {
                    crate::sys::fs::write_atomic(&file, &bytes)
                } else {
                    crate::sys::fs::create_atomic(&file, &bytes)
                }
                .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            crate::log::warn("phone escalations not saved", &[("error", &e)]);
        }
    }

    /// Counts a call against today's cap (the owner's, or the one for other people); false when
    /// the cap is reached.
    fn count(&self, settings: &PhoneSettings, today: jiff::civil::Date, other: bool) -> bool {
        let mut s = self.state();
        let (slot, cap) = if other {
            (&mut s.today_others, settings.others_daily_calls)
        } else {
            (&mut s.today, settings.daily_calls)
        };
        let n = match *slot {
            Some((day, n)) if day == today => n,
            _ => 0,
        };
        if cap > 0 && n >= cap {
            return false;
        }
        *slot = Some((today, n + 1));
        true
    }

    /// The escalation loop: due ones are dropped, moved or called.
    pub(crate) async fn run(hub: Arc<Hub>, mut stop: watch::Receiver<bool>) -> Result<(), String> {
        tokio::spawn(line(Arc::clone(&hub), stop.clone()));
        loop {
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                () = tokio::time::sleep(TICK) => {}
            }
            Self::tick(&hub).await;
        }
    }

    async fn tick(hub: &Arc<Hub>) {
        let now = now_ms();
        let due: Vec<Pending> = hub
            .phone
            .state()
            .pending
            .iter()
            .filter(|p| p.due_ms <= now)
            .cloned()
            .collect();
        for pending in due {
            let outcome = Self::escalate(hub, &pending).await;
            let mut s = hub.phone.state();
            match outcome {
                Escalated::Move(due_ms) => {
                    if let Some(p) = s.pending.iter_mut().find(|p| p.id == pending.id) {
                        p.due_ms = due_ms;
                    }
                }
                Escalated::Drop(why) => {
                    s.pending.retain(|p| p.id != pending.id);
                    crate::log::info(
                        "phone escalation dropped",
                        &[("id", &pending.id), ("why", &why)],
                    );
                }
            }
            let list = s.pending.clone();
            drop(s);
            hub.phone.save(&list);
        }
    }

    async fn escalate(hub: &Arc<Hub>, pending: &Pending) -> Escalated {
        let config = hub.config();
        let Some(settings) = config.phone.on() else {
            return Escalated::Drop("phone is off".into());
        };
        if let Some((relay, room)) = pending.room.split_once(':') {
            let (relay, room, since) = (relay.to_string(), room.to_string(), pending.asked_ms);
            let answered = hub
                .store
                .read(move |r| r.owner_spoke_since(&relay, &room, since))
                .await
                .unwrap_or(false);
            if answered {
                return Escalated::Drop("the owner answered in the room".into());
            }
        }
        if hub.phone.state().running.is_some() {
            return Escalated::Move(now_ms() + 60_000);
        }
        let at = jiff::Zoned::now().with_time_zone(zone(settings));
        if let Decision::Wait(_, next) = decide(settings, &at, pending.urgent.as_deref()) {
            return match next {
                Some(n) => Escalated::Move(n.timestamp().as_millisecond()),
                None => Escalated::Drop("no call time in the next 8 days".into()),
            };
        }
        let why = pending.urgent.as_ref().map_or_else(
            || "escalated".to_string(),
            |r| format!("escalated, urgent: {r}"),
        );
        match start(
            hub,
            &config,
            settings,
            &pending.id,
            &pending.ask,
            &why,
            at.date(),
        ) {
            Ok(_) => Escalated::Drop("called".into()),
            Err(e) => {
                ended_event(hub, &pending.id, "not-started", "", &e, None).await;
                Escalated::Drop(e)
            }
        }
    }
}

enum Escalated {
    Move(i64),
    Drop(String),
}

/// A duration as the config writes it: `30m`, `1h`, `0s`.
fn span(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0 => "0s (at once)".into(),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Whether `program` is a file, or a name found on `PATH`.
fn which(program: &str) -> bool {
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

/// A new call or escalation ID: the local time and a short random part.
fn new_id() -> String {
    let stamp = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
    let mut b = [0u8; 2];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    format!("{stamp}-{}", crate::sys::hex(&b))
}

async fn ended_event(
    hub: &Hub,
    id: &str,
    status: &str,
    ended_by: &str,
    answer: &str,
    body: Option<String>,
) {
    let ended_by = if ended_by.is_empty() {
        String::new()
    } else {
        format!(", {ended_by}")
    };
    let mut emit = Emit::new(EventKind::PhoneEnded, Severity::Info, true, id)
        .with("id", id)
        .with("status", status)
        .with("ended_by", ended_by)
        .with(
            "answer",
            if answer.is_empty() {
                "no answer"
            } else {
                answer
            },
        );
    emit.body = body;
    if let Err(e) = hub.jobs.hub_event(emit).await {
        crate::log::warn("phone event not recorded", &[("call", &id), ("error", &e)]);
    }
}

/// Starts a call in the background; its end becomes a `phone.ended` event.
fn start(
    hub: &Arc<Hub>,
    config: &Config,
    settings: &PhoneSettings,
    id: &str,
    ask: &Ask,
    why: &str,
    today: jiff::civil::Date,
) -> Result<String, String> {
    let keys = Keys::read(settings, &hub.paths.config_file)?;
    crate::sys::fs::ensure_private_dir(&hub.phone.dir).map_err(|e| e.to_string())?;
    let mut plan = phone::plan(
        settings,
        keys,
        config.hub.language,
        &hub.phone.dir,
        id,
        ask,
        why,
    )?;
    plan.agent.clone_from(&hub.phone.state().agent);
    {
        let mut s = hub.phone.state();
        if let Some(r) = &s.running {
            return Err(format!(
                "call {} is still running; one call at a time",
                r.id
            ));
        }
        s.running = Some(Running {
            id: id.to_string(),
            question: match &ask.callee {
                Some(n) => format!(
                    "a call to {} for the owner: {}",
                    phone::mask(n),
                    ask.question
                ),
                None => ask.question.clone(),
            },
            live: phone::record::Files::new(&hub.phone.dir, id).live,
        });
    }
    let other = ask.callee.is_some();
    if ask.incoming.is_none() && !hub.phone.count(settings, today, other) {
        hub.phone.state().running = None;
        return Err(if other {
            format!(
                "today's {} calls to other people are used up (others_daily_calls)",
                settings.others_daily_calls
            )
        } else {
            format!(
                "today's {} calls are used up (daily_calls)",
                settings.daily_calls
            )
        });
    }
    phone::record::prune(&hub.phone.dir, settings.keep_days.max(1), Some(id));
    if ask.incoming.is_some() {
        link_lead(hub, &mut plan, id);
    }
    let (hub, keep_days) = (Arc::clone(hub), settings.keep_days);
    let stop = hub.shutdown.clone();
    tokio::spawn(async move {
        let outcome = phone::call::run(plan, stop).await;
        let body = serde_json::to_string_pretty(&outcome.value).ok();
        let answer = match (&outcome.answer, &outcome.choice) {
            (Some(a), Some(c)) => format!("{a} (choice {c})"),
            (Some(a), None) => a.clone(),
            _ => String::new(),
        };
        ended_event(
            &hub,
            &outcome.id,
            &outcome.status,
            &outcome.ended_by,
            &answer,
            body,
        )
        .await;
        {
            let mut s = hub.phone.state();
            s.running = None;
            s.asks.retain(|a| a.call != outcome.id);
            s.last = Some(format!(
                "{}: {}{}, {}",
                outcome.id,
                outcome.status,
                if outcome.ended_by.is_empty() {
                    String::new()
                } else {
                    format!(", {}", outcome.ended_by)
                },
                if answer.is_empty() {
                    "no answer".into()
                } else {
                    answer
                }
            ));
        }
        if keep_days == 0 {
            phone::record::prune(&hub.phone.dir, 0, None);
        }
    });
    Ok(format!(
        "calling now (call {id}); the result comes back as [event phone.ended]. While it runs, \
         phone.status shows the conversation so far"
    ))
}

/// `phone.status`.
#[allow(clippy::too_many_lines)]
async fn status(hub: &Hub) -> Result<String, String> {
    let config = hub.config();
    let pc = &config.phone;
    let s = &pc.settings;
    let mut out = String::new();
    let state = match pc.on() {
        Some(_) => "on".to_string(),
        None if s.enabled => format!("refused: {}", crate::config::describe(&pc.refused)),
        None => "off".into(),
    };
    let _ = writeln!(out, "phone: {state}");
    let mask = |n: &Option<String>| {
        n.as_deref().map_or_else(
            || "not set".into(),
            |n| {
                format!(
                    "…{}",
                    n.chars()
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<String>()
                )
            },
        )
    };
    let _ = writeln!(
        out,
        "carrier: {}; owner's phone (to): {}; carrier number (from): {}",
        s.carrier.name(),
        mask(&s.to),
        mask(&s.from)
    );
    if s.carrier == Carrier::KoreaAiTel {
        let line = {
            let st = hub.phone.state();
            match (&st.agent, &st.line_error) {
                (Some(a), _) if a.is_open() => "line held (answers the owner's calls)".to_string(),
                (_, Some(e)) => format!("line not held: {e}"),
                _ => "line not held yet".into(),
            }
        };
        let _ = writeln!(
            out,
            "incoming calls: {}",
            if s.inbound { line } else { "off".into() }
        );
    }
    let _ = writeln!(
        out,
        "hours ({}): {}",
        s.zone.as_deref().unwrap_or("system zone"),
        s.hours.describe()
    );
    let _ = writeln!(
        out,
        "escalate_after: {}; daily_calls: {}; max_call: {} min",
        span(s.escalate_after),
        s.daily_calls,
        s.max_call.as_secs() / 60
    );
    let list = |l: &[String]| {
        if l.is_empty() {
            "not agreed yet".to_string()
        } else {
            l.join(" | ")
        }
    };
    let _ = writeln!(out, "call for: {}", list(&s.call_for));
    let _ = writeln!(out, "never call for: {}", list(&s.skip_for));
    let _ = writeln!(
        out,
        "calls to other people (only on his request): {}; at most {} min; quiet hours their time: {}",
        if s.others_daily_calls == 0 {
            "off".to_string()
        } else {
            format!("{} a day", s.others_daily_calls)
        },
        s.others_max_call.as_secs() / 60,
        s.others_quiet
            .iter()
            .map(|w| w.text())
            .collect::<Vec<_>>()
            .join("; ")
    );
    for line in checks(hub, s).await {
        let _ = writeln!(out, "{line}");
    }
    let st = hub.phone.state();
    if let Some(r) = &st.running {
        let _ = writeln!(
            out,
            "running: call {} about \"{}\"; live record {}",
            r.id,
            r.question,
            r.live.display()
        );
    }
    for p in &st.pending {
        let _ = writeln!(
            out,
            "waiting: {} about \"{}\" (asked in {}), calls at {} unless the owner answers there",
            p.id,
            p.ask.question,
            p.room,
            when(
                jiff::Timestamp::from_millisecond(p.due_ms)
                    .ok()
                    .map(|t| t.to_zoned(zone(s)))
                    .as_ref()
            )
        );
    }
    if let Some(last) = &st.last {
        let _ = writeln!(out, "last call: {last}");
    }
    Ok(out.trim_end().to_string())
}

/// The live checks: secrets, keys against the providers, the carrier number, cloudflared.
async fn checks(hub: &Hub, s: &PhoneSettings) -> Vec<String> {
    let file = &hub.paths.config_file;
    let mut out = match s.carrier {
        Carrier::Twilio => twilio_checks(s, file).await,
        Carrier::KoreaAiTel => koreaaitel_checks(s, file).await,
    };
    match crate::relay::intake::read_secret(&s.key_path(file)) {
        Err(e) => out.push(format!("OpenAI key: missing ({e})")),
        Ok(key) => match phone::check_openai(s, &key).await {
            Ok(()) => out.push(format!("OpenAI key: ok ({} reachable)", s.speech_model)),
            Err(e) => out.push(format!("OpenAI key: {e}")),
        },
    }
    if s.carrier == Carrier::Twilio && s.tunnel == crate::config::phone::TunnelKind::Cloudflared {
        let found = which(&s.cloudflared);
        out.push(if found {
            "cloudflared: found".into()
        } else {
            format!(
                "cloudflared: not found ({}); install it (macOS: brew install cloudflared)",
                s.cloudflared
            )
        });
    }
    out
}

async fn koreaaitel_checks(s: &PhoneSettings, file: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    match koreaaitel::Credentials::read(&s.koreaaitel_path(file)) {
        Err(e) => out.push(format!("한국AI통신 key: missing ({e})")),
        Ok(creds) => {
            let kat = koreaaitel::KoreaAiTel::new(s.koreaaitel_base.clone(), creds);
            match &s.from {
                None => {
                    out.push("한국AI통신 key: saved; the 070 number (from) is not set yet".into());
                }
                Some(from) => match kat.owns(from).await {
                    Ok(true) => out.push("한국AI통신 key: ok; 070 number: in this account".into()),
                    Ok(false) => {
                        out.push("한국AI통신 key: ok; 070 number: not in this account".into());
                    }
                    Err(e) => out.push(format!("한국AI통신: {e}")),
                },
            }
        }
    }
    out
}

async fn twilio_checks(s: &PhoneSettings, file: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    match twilio::Credentials::read(&s.twilio_path(file)) {
        Err(e) => out.push(format!("Twilio key: missing ({e})")),
        Ok(creds) => {
            let tw = twilio::Twilio::new(s.twilio_base.clone(), creds);
            match tw.account().await {
                Ok(a) if a.kind == "Trial" => out.push(
                    "Twilio account: TRIAL — trial accounts block media streams, so live calls fail; \
                     upgrade the account (a minimum top-up applies)"
                        .into(),
                ),
                Ok(a) if a.status != "active" => out.push(format!("Twilio account: {}", a.status)),
                Ok(a) => out.push(format!("Twilio account: ok ({})", a.kind)),
                Err(e) => out.push(format!("Twilio account: {e}")),
            }
            if let Some(from) = &s.from {
                match tw.owns(from).await {
                    Ok(Some(true)) => out.push("Twilio number: owned, voice capable".into()),
                    Ok(Some(false)) => {
                        out.push("Twilio number: owned but not voice capable".into());
                    }
                    Ok(None) => out.push("Twilio number: not in this account".into()),
                    Err(e) => out.push(format!("Twilio number: {e}")),
                }
            }
        }
    }
    out
}

/// Writes one owner-only secret file.
fn write_secret(path: &std::path::Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        crate::sys::fs::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    }
    let written = if path.exists() {
        crate::sys::fs::write_atomic(path, text.as_bytes())
    } else {
        crate::sys::fs::create_atomic(path, text.as_bytes())
    };
    written.map_err(|e| format!("{}: {e}", path.display()))
}

/// The windows of one hours list, checked.
fn windows(name: &str, lines: &[String]) -> Result<String, String> {
    for line in lines {
        Window::parse(line).map_err(|e| format!("{name}: {line}: {e}"))?;
    }
    Ok(crate::config::file::string_list(lines))
}

/// `phone.setup`: on the owner's word, saves what he gave and reports what is still missing.
#[allow(clippy::too_many_lines)]
async fn setup(hub: &Hub, input: &Value) -> Result<String, String> {
    let word = super::owner::word(&hub.store, input).await?;
    let config = hub.config();
    let s = &config.phone.settings;
    let file = hub.paths.config_file.clone();
    let mut saved = Vec::new();
    // Keys first, into their owner-only files; their values never reach the config or a reply.
    let sid = p::ACCOUNT_SID.text(input);
    let token = p::AUTH_TOKEN.text(input);
    if sid.is_some() || token.is_some() {
        let old = twilio::Credentials::read(&s.twilio_path(&file)).ok();
        let sid = sid
            .or(old.as_ref().map(|c| c.account_sid.as_str()))
            .ok_or("account_sid is needed with auth_token (Twilio console, Account Info)")?;
        let creds = twilio::Credentials::new(sid, token, None).map_err(|e| {
            if token.is_none() {
                "auth_token is needed with account_sid (Twilio console, Account Info)".into()
            } else {
                e
            }
        })?;
        write_secret(&s.twilio_path(&file), &creds.file_text())?;
        saved.push("Twilio key");
    }
    let kat_id = p::ACCOUNT_ID.text(input);
    let kat_key = p::API_KEY.text(input);
    if kat_id.is_some() || kat_key.is_some() {
        let old = koreaaitel::Credentials::read(&s.koreaaitel_path(&file)).ok();
        let id = kat_id
            .or(old.as_ref().map(|c| c.account_id.as_str()))
            .ok_or("account_id is needed with api_key (한국AI통신 console, Developer, API keys)")?;
        let key = kat_key
            .ok_or("api_key is needed with account_id (한국AI통신 console, Developer, API keys)")?;
        let creds = koreaaitel::Credentials::new(id, key)?;
        write_secret(&s.koreaaitel_path(&file), &creds.file_text())?;
        saved.push("한국AI통신 key");
    }
    if let Some(key) = p::OPENAI_KEY.text(input) {
        if !key.starts_with("sk-") || key.contains(char::is_whitespace) {
            return Err("openai_key: expected an OpenAI API key (sk-…)".into());
        }
        write_secret(&s.key_path(&file), &format!("{key}\n"))?;
        saved.push("OpenAI key");
    }
    let mut keys: Vec<(&str, String)> = Vec::new();
    if let Some(provider) = p::PROVIDER.text(input) {
        if !matches!(provider, "twilio" | "koreaaitel") {
            return Err("provider: twilio or koreaaitel".into());
        }
        keys.push(("provider", crate::config::file::toml_string(provider)));
    }
    for (param, key) in [(&p::TO, "to"), (&p::FROM, "from")] {
        if let Some(n) = param.text(input) {
            let n: String = n
                .chars()
                .filter(|c| !matches!(c, ' ' | '-' | '(' | ')'))
                .collect();
            if !e164(&n) {
                return Err(format!(
                    "{key}: expected an E.164 number such as +15555550100 (country code first)"
                ));
            }
            keys.push((key, crate::config::file::toml_string(&n)));
        }
    }
    for (param, key) in [
        (&p::CALL_HOURS, "call_hours"),
        (&p::AVOID_HOURS, "avoid_hours"),
        (&p::NEVER_HOURS, "never_hours"),
    ] {
        if param.raw(input).is_some() {
            keys.push((key, windows(key, &param.list(input))?));
        }
    }
    for (param, key) in [(&p::CALL_FOR, "call_for"), (&p::SKIP_FOR, "skip_for")] {
        if param.raw(input).is_some() {
            keys.push((key, crate::config::file::string_list(&param.list(input))));
        }
    }
    if let Some(z) = p::ZONE.text(input) {
        jiff::tz::TimeZone::get(z).map_err(|_| format!("zone: {z} is not an IANA time zone"))?;
        keys.push(("zone", crate::config::file::toml_string(z)));
    }
    if let Some(d) = p::ESCALATE_AFTER.text(input) {
        crate::config::parse_duration(d)
            .filter(|d| *d <= Duration::from_hours(24))
            .ok_or("escalate_after: a duration such as 30m, 1h or 0s (at once), at most 24h")?;
        keys.push(("escalate_after", crate::config::file::toml_string(d)));
    }
    if p::INBOUND.raw(input).is_some() {
        let on = if p::INBOUND.flag(input) {
            "true"
        } else {
            "false"
        };
        keys.push(("inbound", on.to_string()));
    }
    let explicit = p::ENABLED.raw(input).map(|_| p::ENABLED.flag(input));
    let edited = crate::config::file::edit(&file, "", |text| {
        let mut text = text.to_string();
        for (key, rendered) in &keys {
            text = crate::config::file::set_rendered(&text, "phone", key, rendered);
        }
        // Phone turns on once it can work: numbers, hours and both keys (unless he said off).
        let probe = crate::config::parse(&text).map_err(|e| crate::config::describe(&e))?;
        let ps = &probe.phone.settings;
        let ready = ps.to.is_some()
            && ps.from.is_some()
            && ps.hours.call.is_some()
            && ps.carrier_path(&file).exists()
            && ps.key_path(&file).exists();
        let on = explicit.unwrap_or(ready || ps.enabled);
        if on != ps.enabled || explicit.is_some() {
            text = crate::config::file::set_rendered(
                &text,
                "phone",
                "enabled",
                if on { "true" } else { "false" },
            );
        }
        Ok(text)
    })?;
    let _ = edited;
    hub.jobs.reload().await?;
    let mut out = format!(
        "saved on {}: {}{}",
        word.tag(),
        if saved.is_empty() {
            String::new()
        } else {
            format!("{} (owner-only files); ", saved.join(", "))
        },
        if keys.is_empty() {
            "no settings".to_string()
        } else {
            keys.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
        }
    );
    if !saved.is_empty() {
        out.push_str(
            "\nKeys were in a chat message: ask the owner to delete that message now (replies are \
             masked, but his message stays in the channel).",
        );
    }
    out.push('\n');
    out.push_str(&status(hub).await?);
    Ok(out)
}

/// The owner's room as `<relay>:<room>`, from `discord:<room>` or a message reference.
fn room_of(text: &str) -> Option<String> {
    if let Some((relay, room, _)) = super::owner::cited(text) {
        return Some(format!("{relay}:{room}"));
    }
    let (relay, room) = text.trim().split_once(':')?;
    (matches!(relay, "discord" | "telegram" | "slack")
        && !room.is_empty()
        && !room.contains(|c: char| c.is_whitespace() || c == '/'))
    .then(|| format!("{relay}:{room}"))
}

/// `phone.call`.
async fn call(hub: &Arc<Hub>, input: &Value) -> Result<String, String> {
    let config = hub.config();
    let settings = config.phone.on().ok_or_else(|| {
        "phone is not set up: run the setup with the owner (phone.status shows what is missing)"
            .to_string()
    })?;
    if let Some(number) = p::NUMBER.text(input) {
        return call_other(hub, &config, settings, input, number).await;
    }
    let ask = Ask {
        question: p::QUESTION.need(input, 2000, false)?.to_string(),
        options: p::OPTIONS.list(input),
        callee: None,
        incoming: None,
    };
    if ask.options.len() > 9 {
        return Err("options: at most 9".into());
    }
    let urgent = p::URGENT
        .flag(input)
        .then(|| p::REASON.text(input).unwrap_or_default().to_string());
    if urgent
        .as_deref()
        .is_some_and(|r| r.trim().chars().count() < 10)
    {
        return Err(
            "urgent: give the reason (what is lost by waiting), at least 10 characters".into(),
        );
    }
    let at = jiff::Zoned::now().with_time_zone(zone(settings));
    let id = new_id();
    // The owner's own request for a call now (a test call, "call me") passes the hours.
    if p::MESSAGE.text(input).is_some() {
        let word = super::owner::word(&hub.store, input).await?;
        return start(
            hub,
            &config,
            settings,
            &id,
            &ask,
            &format!("requested by {}", word.tag()),
            at.date(),
        );
    }
    if settings.escalate_after.is_zero() {
        return match decide(settings, &at, urgent.as_deref()) {
            Decision::Call => {
                let why =
                    urgent.map_or_else(|| "blocking question".into(), |r| format!("urgent: {r}"));
                start(hub, &config, settings, &id, &ask, &why, at.date())
            }
            Decision::Wait(why, next) => Err(format!(
                "no call: {why}. Next call time: {}. Ask in the channel and set a timer for then",
                when(next.as_ref())
            )),
        };
    }
    let room = p::ROOM.text(input).and_then(room_of).ok_or(
        "room: the room where you asked the owner this question (discord:<room>); a call follows \
         only after escalate_after without his answer there. Ask in the channel first",
    )?;
    let due = now_ms() + i64::try_from(settings.escalate_after.as_millis()).unwrap_or(i64::MAX / 2);
    let pending = Pending {
        id: id.clone(),
        ask,
        room: room.clone(),
        asked_ms: now_ms(),
        due_ms: due,
        urgent,
    };
    let list = {
        let mut s = hub.phone.state();
        if s.pending.len() >= PENDING_MAX {
            return Err(format!(
                "{PENDING_MAX} escalations are already waiting; cancel some first"
            ));
        }
        s.pending.push(pending);
        s.pending.clone()
    };
    hub.phone.save(&list);
    let due_at = jiff::Timestamp::from_millisecond(due)
        .ok()
        .map(|t| t.to_zoned(zone(settings)));
    Ok(format!(
        "escalation {id} set: if the owner does not answer in {room}, Cataly calls him at {} \
         (escalate_after {}), within his call hours. Any owner message in that room drops it; \
         phone.cancel drops it too",
        when(due_at.as_ref()),
        span(settings.escalate_after)
    ))
}

/// `phone.cancel`.
fn cancel(hub: &Hub, input: &Value) -> Result<String, String> {
    let id = p::ID.text(input);
    let (dropped, list) = {
        let mut s = hub.phone.state();
        let before = s.pending.len();
        s.pending.retain(|p| id.is_some_and(|id| p.id != id));
        (before - s.pending.len(), s.pending.clone())
    };
    hub.phone.save(&list);
    match (dropped, id) {
        (0, Some(id)) => Err(format!("no escalation {id} is waiting")),
        (0, None) => Ok("no escalation was waiting".into()),
        (n, _) => Ok(format!(
            "{n} escalation(s) dropped; a call already running is not ended"
        )),
    }
}

/// Links a call the owner placed to the lead: his questions become `phone.question` events, and
/// the fresh status summary goes into the call's instructions.
fn link_lead(hub: &Arc<Hub>, plan: &mut phone::call::Plan, id: &str) {
    let (tx, rx) = mpsc::unbounded_channel();
    plan.talk.lead = Some(phone::Lead {
        ask: tx,
        wait: LEAD_WAIT,
    });
    plan.talk.brief = hub.phone.brief();
    tokio::spawn(questions(Arc::clone(hub), id.to_string(), rx));
}

/// Passes the questions of one call to the lead as `phone.question` events until the call ends.
async fn questions(hub: Arc<Hub>, call: String, mut asks: mpsc::UnboundedReceiver<phone::LeadAsk>) {
    let mut n = 0u32;
    while let Some(ask) = asks.recv().await {
        n += 1;
        let id = format!("{call}-q{n}");
        let mut emit = Emit::new(EventKind::PhoneQuestion, Severity::Info, true, &id)
            .with("id", &id)
            .with("call", &call)
            .with("question", &ask.question)
            .with("wait", LEAD_WAIT.as_secs());
        emit.body = Some(ask.context);
        hub.phone.state().asks.push(Asked {
            id: id.clone(),
            call: call.clone(),
            reply: ask.reply,
        });
        if let Err(e) = hub.jobs.hub_event(emit).await {
            crate::log::warn(
                "phone question not recorded",
                &[("call", &call), ("error", &e)],
            );
            // Dropping its reply tells the call the lead could not be asked.
            hub.phone.state().asks.retain(|a| a.id != id);
        }
    }
}

/// `phone.reply`: the lead's answer to a question from the phone, read to the owner at once.
fn reply(phone: &Phone, input: &Value) -> Result<String, String> {
    let text = p::TEXT
        .text(input)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("text: the reply Cataly says to him on the phone")?;
    let id = p::ID.text(input);
    let asked = {
        let mut s = phone.state();
        let at = match id {
            Some(id) => s.asks.iter().position(|a| a.id == id),
            None if s.asks.len() == 1 => Some(0),
            None => None,
        };
        at.map(|i| s.asks.remove(i))
    };
    let Some(asked) = asked else {
        return Err(match id {
            Some(id) => format!(
                "no phone question {id} is waiting: its call ended; answer him in the room instead"
            ),
            None => "id: the question ID in [event phone.question] (none or several wait)".into(),
        });
    };
    asked.reply.send(text.to_string()).map_err(|_| {
        format!(
            "call {} ended before the reply reached it; answer him in the room instead",
            asked.call
        )
    })?;
    Ok(format!("Cataly reads it to him now on call {}", asked.call))
}

/// `phone.brief`: the lead's status summary that Cataly reads out when the owner calls and asks
/// for status; empty text removes it.
fn brief(phone: &Phone, input: &Value) -> Result<String, String> {
    let text = p::TEXT.text(input).map_or_default(str::trim);
    let file = phone.dir.join(BRIEF_FILE);
    if text.is_empty() {
        return match std::fs::remove_file(&file) {
            Ok(()) => Ok("status summary removed".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok("no status summary was kept".into())
            }
            Err(e) => Err(format!("{}: {e}", file.display())),
        };
    }
    let count = text.chars().count();
    if count > BRIEF_MAX {
        return Err(format!(
            "text: {count} characters; keep the summary under {BRIEF_MAX}, short enough to say"
        ));
    }
    write_secret(&file, text)?;
    Ok(format!(
        "status summary kept: when the owner calls within {} h and asks for status, Cataly answers from it",
        BRIEF_FRESH.as_secs() / 3600
    ))
}

/// Runs one `phone.*` op.
pub(crate) async fn op(hub: &Arc<Hub>, op: &str, input: &Value) -> Result<String, String> {
    match op {
        "phone.reply" => reply(&hub.phone, input),
        "phone.brief" => brief(&hub.phone, input),
        "phone.status" => status(hub).await,
        "phone.setup" => setup(hub, input).await,
        "phone.call" => call(hub, input).await,
        "phone.cancel" => cancel(hub, input),
        other => Err(format!("unknown op {other}; see the tool description")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(call: &[&str], avoid: &[&str], never: &[&str]) -> PhoneSettings {
        let all = |l: &[&str]| l.iter().map(|w| Window::parse(w).unwrap()).collect();
        let mut s = PhoneSettings::default();
        s.hours.call = Some(all(call));
        s.hours.avoid = all(avoid);
        s.hours.never = all(never);
        s
    }

    fn at(text: &str) -> jiff::Zoned {
        text.parse().unwrap()
    }

    #[test]
    fn only_the_owners_own_phone_is_answered_and_one_call_at_a_time() {
        let mut s = PhoneSettings {
            carrier: Carrier::KoreaAiTel,
            inbound: true,
            to: Some("+821000000100".into()),
            ..PhoneSettings::default()
        };
        assert_eq!(answer_for(&s, "01000000100", false), Answer::Take);
        assert_eq!(answer_for(&s, "+82 10-0000-0100", false), Answer::Take);
        assert_eq!(answer_for(&s, "01000000100", true), Answer::Refuse);
        assert_eq!(answer_for(&s, "01000000199", false), Answer::Refuse);
        assert_eq!(answer_for(&s, "", false), Answer::Refuse);
        s.to = None;
        assert_eq!(answer_for(&s, "01000000100", false), Answer::Refuse);
    }

    #[test]
    fn calls_to_other_people_keep_their_quiet_hours_and_refuse_bad_targets() {
        let mut s = PhoneSettings {
            to: Some("+821000000100".into()),
            from: Some("+827000000111".into()),
            zone: Some("Asia/Seoul".into()),
            ..PhoneSettings::default()
        };
        // Quiet hours, by default 21:00-09:00 where the person is.
        for (time, quiet) in [
            ("22:30", true),
            ("08:59", true),
            ("09:00", false),
            ("20:59", false),
        ] {
            let t = at(&format!("2026-12-10T{time}:00+09:00[Asia/Seoul]"));
            assert_eq!(quiet_for_callee(&s, &t).is_err(), quiet, "{time}");
        }
        let next = quiet_for_callee(&s, &at("2026-12-10T22:30:00+09:00[Asia/Seoul]"))
            .unwrap_err()
            .unwrap();
        assert_eq!(next.strftime("%d %H:%M").to_string(), "11 09:00");
        // Their zone: the owner's in his own country; abroad it must be given.
        assert_eq!(
            callee_zone(&s, "+821000000199", None).unwrap().iana_name(),
            Some("Asia/Seoul")
        );
        assert!(callee_zone(&s, "+442079460199", None).is_err());
        assert_eq!(
            (calling_code("+15555550100"), calling_code("+447700900123")),
            ("1", "44")
        );
        assert_eq!(calling_code("+85255550199"), "852");
        assert!(callee_zone(&s, "+442079460199", Some("Europe/London")).is_ok());
        // Targets and instructions.
        let purpose = "Ask whether the 7 pm table for two is free.";
        assert!(check_callee(&s, "+821000000199", purpose).is_ok());
        assert!(
            check_callee(&s, "+821000000100", purpose).is_err(),
            "the owner's own phone"
        );
        assert!(
            check_callee(&s, "+827000000111", purpose).is_err(),
            "Cataly's own number"
        );
        assert!(
            check_callee(&s, "01000000199", purpose).is_err(),
            "not E.164"
        );
        assert!(
            check_callee(&s, "+821000000199", "hi").is_err(),
            "no real instructions"
        );
        s.others_daily_calls = 0;
        assert!(
            check_callee(&s, "+821000000199", purpose).is_err(),
            "turned off"
        );
    }

    #[test]
    fn calls_to_other_people_have_their_own_daily_cap() {
        let dir = crate::sys::fs::tests::scratch("phone-cap");
        let phone = Phone::new(&dir);
        let s = PhoneSettings {
            daily_calls: 1,
            others_daily_calls: 2,
            ..PhoneSettings::default()
        };
        let day = jiff::civil::date(2026, 12, 10);
        assert!(phone.count(&s, day, false));
        assert!(!phone.count(&s, day, false));
        assert!(phone.count(&s, day, true) && phone.count(&s, day, true));
        assert!(!phone.count(&s, day, true));
        assert!(phone.count(&s, day.tomorrow().unwrap(), true));
    }

    #[test]
    fn never_hours_refuse_and_name_the_next_call_time() {
        let s = settings(
            &["daily 09:00-21:00"],
            &["daily 21:00-23:00"],
            &["daily 23:00-09:00"],
        );
        // Thursday 2026-12-10 02:00 in Seoul.
        let night = at("2026-12-10T02:00:00+09:00[Asia/Seoul]");
        match decide(&s, &night, Some("the release window closes in ten minutes")) {
            Decision::Wait(why, Some(next)) => {
                assert!(why.contains("never"), "{why}");
                assert_eq!(next.to_string(), "2026-12-10T09:00:00+09:00[Asia/Seoul]");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn avoid_hours_need_an_urgent_reason() {
        let s = settings(&["daily 09:00-21:00"], &["daily 21:00-23:00"], &[]);
        let evening = at("2026-12-10T22:00:00+09:00[Asia/Seoul]");
        assert!(matches!(decide(&s, &evening, None), Decision::Wait(..)));
        assert!(
            matches!(decide(&s, &evening, Some("soon")), Decision::Wait(..)),
            "a reason, not a word"
        );
        assert_eq!(
            decide(&s, &evening, Some("the payment link expires at 23:00")),
            Decision::Call
        );
        assert_eq!(
            decide(&s, &at("2026-12-10T10:00:00+09:00[Asia/Seoul]"), None),
            Decision::Call
        );
    }

    #[test]
    fn rooms_are_read_from_a_room_or_a_message_reference() {
        assert_eq!(room_of("discord:123").as_deref(), Some("discord:123"));
        assert_eq!(room_of("discord:123/456").as_deref(), Some("discord:123"));
        assert_eq!(room_of("[discord 123/456]").as_deref(), Some("discord:123"));
        assert_eq!(room_of("irc:1"), None);
        assert_eq!(room_of("discord:"), None);
    }

    #[test]
    fn escalations_survive_a_restart() {
        let dir = crate::sys::fs::tests::scratch("phone-pending");
        let phone = Phone::new(&dir);
        let p = Pending {
            id: "e1".into(),
            ask: Ask {
                question: "Ship it?".into(),
                options: vec!["1 yes".into()],
                callee: None,
                incoming: None,
            },
            room: "discord:1".into(),
            asked_ms: 1,
            due_ms: 2,
            urgent: None,
        };
        phone.save(std::slice::from_ref(&p));
        let again = Phone::new(&dir);
        assert_eq!(again.state().pending, vec![p]);
    }

    /// `phone.reply` reaches the one question it names (or the only one waiting), once; a call
    /// that ended is named so the lead answers in the room instead.
    #[test]
    fn a_reply_reaches_its_question_once_and_an_ended_call_is_named() {
        let dir = crate::sys::fs::tests::scratch("phone-reply");
        let phone = Phone::new(&dir);
        let (a, mut a_rx) = oneshot::channel();
        let (b, b_rx) = oneshot::channel();
        phone.state().asks.extend([
            Asked {
                id: "c1-q1".into(),
                call: "c1".into(),
                reply: a,
            },
            Asked {
                id: "c1-q2".into(),
                call: "c1".into(),
                reply: b,
            },
        ]);
        let without_id = reply(&phone, &serde_json::json!({"text": "빌드 끝"})).unwrap_err();
        assert!(without_id.starts_with("id:"), "{without_id}");
        assert!(reply(&phone, &serde_json::json!({"id": "c1-q1", "text": " "})).is_err());
        reply(
            &phone,
            &serde_json::json!({"id": "c1-q1", "text": "빌드 끝"}),
        )
        .unwrap();
        assert_eq!(a_rx.try_recv().unwrap(), "빌드 끝");
        let again = reply(&phone, &serde_json::json!({"id": "c1-q1", "text": "또"})).unwrap_err();
        assert!(again.contains("answer him in the room"), "{again}");
        drop(b_rx);
        let ended = reply(&phone, &serde_json::json!({"text": "배포 대기"})).unwrap_err();
        assert!(ended.contains("call c1 ended"), "{ended}");
        assert!(phone.state().asks.is_empty());
    }

    /// The summary is read only while fresh, and empty text removes it.
    #[test]
    fn the_status_summary_is_kept_read_while_fresh_and_removed() {
        let dir = crate::sys::fs::tests::scratch("phone-brief");
        let phone = Phone::new(&dir);
        assert_eq!(phone.brief(), None);
        brief(
            &phone,
            &serde_json::json!({"text": " J10 빌드 끝, 배포 승인 대기 "}),
        )
        .unwrap();
        assert_eq!(
            phone.brief(),
            Some(("J10 빌드 끝, 배포 승인 대기".into(), 0))
        );
        let long = "가".repeat(BRIEF_MAX + 1);
        assert!(brief(&phone, &serde_json::json!({"text": long})).is_err());
        let file = std::fs::File::options()
            .append(true)
            .open(phone.dir.join(BRIEF_FILE))
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - BRIEF_FRESH - Duration::from_secs(60))
            .unwrap();
        assert_eq!(phone.brief(), None, "a stale summary is not read out");
        brief(&phone, &serde_json::json!({"text": ""})).unwrap();
        assert!(!phone.dir.join(BRIEF_FILE).exists());
    }
}
