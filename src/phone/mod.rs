//! Phone calls (`docs/phone.md`, DESIGN 5.3): when an answer blocks work and the owner has not
//! answered in the channel, Cataly calls his phone through the carrier (Twilio or 한국AI통신) and
//! talks with him over GPT-Live, then hands his answer back to itself as a `phone.ended` event.
//! On the owner's own request it also calls someone else, under the safety rules of
//! `hub::phone` and `bridge`.
//!
//! Nothing runs between calls. A Twilio call starts a local listener and a quick tunnel, a
//! 한국AI통신 call the number's control connection; all stop when it ends. The hub's `phone.*` ops
//! (`hub::phone`) decide whether a call may be placed.

mod answer;
mod bridge;
pub(crate) mod call;
pub(crate) mod hours;
pub(crate) mod koreaaitel;
mod listen;
pub(crate) mod record;
mod tunnel;
pub(crate) mod twilio;
mod ulaw;

#[cfg(test)]
mod live;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use crate::config::Language;
use crate::config::phone::{Carrier, PhoneSettings};

pub(crate) use bridge::{Lead, LeadAsk};

/// Escalations waiting for their time, kept across hub restarts.
pub(crate) const PENDING_FILE: &str = "pending.json";

/// The folder of call records and pending escalations.
pub(crate) fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("phone")
}

/// What one call is about.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Ask {
    pub(crate) question: String,
    #[serde(default)]
    pub(crate) options: Vec<String>,
    /// A call to someone other than the owner; then `question` is the owner's instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) callee: Option<String>,
    /// An incoming call from the owner the hub accepted; never saved.
    #[serde(skip)]
    pub(crate) incoming: Option<call::Incoming>,
}

/// A number for records and replies: its last four digits only.
pub(crate) fn mask(number: &str) -> String {
    let digits: Vec<char> = number.chars().filter(char::is_ascii_digit).collect();
    let tail: String = digits.iter().skip(digits.len().saturating_sub(4)).collect();
    format!("…{tail}")
}

/// A carrier's API, as one call uses it.
#[derive(Debug, Clone)]
pub(crate) enum Line {
    Twilio(twilio::Twilio),
    KoreaAiTel(koreaaitel::KoreaAiTel),
}

impl Line {
    /// The configured carrier with its key from its owner-only file.
    pub(crate) fn read(settings: &PhoneSettings, config_file: &Path) -> Result<Self, String> {
        let path = settings.carrier_path(config_file);
        Ok(match settings.carrier {
            Carrier::Twilio => Self::Twilio(twilio::Twilio::new(
                settings.twilio_base.clone(),
                twilio::Credentials::read(&path)?,
            )),
            Carrier::KoreaAiTel => Self::KoreaAiTel(koreaaitel::KoreaAiTel::new(
                settings.koreaaitel_base.clone(),
                koreaaitel::Credentials::read(&path)?,
            )),
        })
    }

    pub(crate) async fn state(&self, call: &str) -> Result<twilio::CallState, String> {
        match self {
            Self::Twilio(t) => t.state(call).await,
            Self::KoreaAiTel(k) => k.state(call).await,
        }
    }

    pub(crate) async fn hang_up(&self, call: &str) -> Result<(), String> {
        match self {
            Self::Twilio(t) => t.hang_up(call).await,
            Self::KoreaAiTel(k) => k.hang_up(call).await,
        }
    }
}

/// The keys a call needs, read from their owner-only files.
#[derive(Debug, Clone)]
pub(crate) struct Keys {
    pub(crate) line: Line,
    pub(crate) openai: String,
}

impl Keys {
    pub(crate) fn read(settings: &PhoneSettings, config_file: &Path) -> Result<Self, String> {
        let line = Line::read(settings, config_file)?;
        let openai = crate::relay::intake::read_secret(&settings.key_path(config_file))?;
        Ok(Self { line, openai })
    }
}

/// How Cataly addresses the owner on the phone.
pub(crate) fn owner_name(settings: &PhoneSettings, language: Language) -> String {
    settings.name.clone().unwrap_or_else(|| {
        match language {
            Language::Korean => "주인님",
            Language::English => "Master",
        }
        .to_string()
    })
}

/// Silence on a call to someone else before Cataly asks "hello?", and again before it ends.
const OTHER_IDLE: std::time::Duration = std::time::Duration::from_secs(15);

/// The plan of one call from the settings, the keys and what to ask.
pub(crate) fn plan(
    settings: &PhoneSettings,
    keys: Keys,
    hub_language: Language,
    dir: &Path,
    id: &str,
    ask: &Ask,
    why: &str,
) -> Result<call::Plan, String> {
    let (Some(owner_phone), Some(from)) = (settings.to.clone(), settings.from.clone()) else {
        return Err("the phone numbers are not set".into());
    };
    let to = ask.callee.clone().unwrap_or(owner_phone);
    let other = ask.callee.is_some().then(|| ask.question.clone());
    let inbound = ask.incoming.is_some();
    let language = settings.language.unwrap_or(hub_language);
    let owner = owner_name(settings, language);
    Ok(call::Plan {
        id: id.to_string(),
        dir: dir.to_path_buf(),
        line: keys.line,
        to,
        from,
        tunnel: settings.tunnel,
        cloudflared: settings.cloudflared.clone(),
        max_call: if other.is_some() {
            settings.others_max_call
        } else {
            settings.max_call
        },
        ring: settings.ring,
        talk: bridge::Setup {
            api_base: settings.api_base.clone(),
            key: keys.openai.clone(),
            model: settings.speech_model.clone(),
            voice: settings.voice.clone(),
            language,
            owner: owner.clone(),
            question: ask.question.clone(),
            options: ask.options.clone(),
            token: String::new(),
            // Someone else who stays silent hears one "hello?" soon and the call ends soon after.
            idle_ask: if other.is_some() {
                settings.idle_ask.min(OTHER_IDLE)
            } else {
                settings.idle_ask
            },
            idle_end: if other.is_some() {
                settings.idle_end.min(OTHER_IDLE)
            } else {
                settings.idle_end
            },
            other: other.clone(),
            inbound,
            lead: None,
            brief: None,
        },
        reader: answer::Reader {
            base: settings.api_base.clone(),
            key: keys.openai,
            model: settings.answer_model.clone(),
            owner,
            other: other.is_some(),
            inbound,
        },
        why: why.to_string(),
        agent: None,
        incoming: ask.incoming.clone(),
    })
}

/// Checks an `OpenAI` key and that it reaches the speech model, without starting a session.
pub(crate) async fn check_openai(settings: &PhoneSettings, key: &str) -> Result<(), String> {
    use hyper::header::{AUTHORIZATION, HeaderValue};

    use crate::relay::http::{self, Kind, Outcome, Policy, Request};
    let auth = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "the OpenAI key holds characters a header cannot carry".to_string())?;
    let path = format!("/v1/models/{}", settings.speech_model);
    let req = Request {
        method: hyper::Method::GET,
        path: &path,
        headers: vec![(AUTHORIZATION, auth)],
        json: None,
        kind: Kind::Read,
    };
    match http::call(&settings.api_base, &req, Policy::CHAT, |_| {}).await {
        Outcome::Done(_) => Ok(()),
        Outcome::Rejected(r) if r.status == 401 => Err("OpenAI refused the key (401)".into()),
        Outcome::Rejected(r) if r.status == 404 => Err(format!(
            "this OpenAI project cannot use {} (404)",
            settings.speech_model
        )),
        Outcome::Rejected(r) => Err(format!("OpenAI refused the check (HTTP {})", r.status)),
        Outcome::RateLimited(_) => Err("OpenAI is rate limiting".into()),
        Outcome::Uncertain(e) | Outcome::Failed(e) => {
            Err(format!("OpenAI could not be reached: {e}"))
        }
    }
}
