//! `[phone]`: Cataly calls the owner's phone through Twilio and talks over GPT-Live
//! (`docs/phone.md`).
//!
//! Phone is off unless `enabled = true`. A wrong phone setting refuses phone alone and names the
//! field; the rest of the configuration still applies. Unknown keys fail the whole load, as in
//! every section.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{ConfigError, Section};
use crate::relay::http::Base;

/// Defaults, in one place for the parser, the docs test and `phone.setup`.
pub(crate) mod defaults {
    use std::time::Duration;

    pub(crate) const SPEECH_MODEL: &str = "gpt-live-1.1";
    pub(crate) const VOICE: &str = "marin";
    pub(crate) const ANSWER_MODEL: &str = "gpt-6-luna";
    pub(crate) const API_BASE: &str = "https://api.openai.com";
    pub(crate) const TWILIO_BASE: &str = "https://api.twilio.com";
    pub(crate) const KOREAAITEL_BASE: &str = "https://api.koreaaitel.com";
    pub(crate) const MAX_CALL: Duration = Duration::from_mins(30);
    pub(crate) const RING: Duration = Duration::from_secs(30);
    pub(crate) const IDLE_ASK: Duration = Duration::from_mins(2);
    pub(crate) const IDLE_END: Duration = Duration::from_mins(1);
    pub(crate) const DAILY_CALLS: u32 = 6;
    pub(crate) const ESCALATE_AFTER: Duration = Duration::from_mins(30);
    pub(crate) const KEEP_DAYS: u32 = 30;
    pub(crate) const CLOUDFLARED: &str = "cloudflared";
    /// The secret files, next to the config file under `secrets/`.
    pub(crate) const TWILIO_FILE: &str = "twilio";
    pub(crate) const KOREAAITEL_FILE: &str = "koreaaitel";
    pub(crate) const KEY_FILE: &str = "phone-key";
    /// Calls to other people: the time limit, the daily cap and their quiet hours.
    pub(crate) const OTHERS_MAX_CALL: Duration = Duration::from_mins(3);
    pub(crate) const OTHERS_DAILY_CALLS: u32 = 5;
    pub(crate) const OTHERS_QUIET_HOURS: &str = "daily 21:00-09:00";
}

/// Every `[phone]` key.
const KEYS: [&str; 34] = [
    "enabled",
    "provider",
    "inbound",
    "koreaaitel_file",
    "koreaaitel_api_base",
    "to",
    "from",
    "twilio_file",
    "key_file",
    "speech_model",
    "voice",
    "answer_model",
    "call_hours",
    "avoid_hours",
    "never_hours",
    "zone",
    "max_call",
    "escalate_after",
    "ring",
    "idle_ask",
    "idle_end",
    "daily_calls",
    "keep_days",
    "cloudflared",
    "api_base",
    "twilio_api_base",
    "tunnel",
    "language",
    "name",
    "call_for",
    "skip_for",
    "others_max_call",
    "others_daily_calls",
    "others_quiet_hours",
];

/// The phone carrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Carrier {
    /// Twilio: numbers in many countries; a Korean phone is an international call.
    Twilio,
    /// 한국AI통신 (koreaaitel.com): Korean 070 numbers at domestic rates.
    KoreaAiTel,
}

impl Carrier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Twilio => "twilio",
            Self::KoreaAiTel => "koreaaitel",
        }
    }
}

/// How the carrier reaches the call's local media-stream listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TunnelKind {
    /// A `cloudflared` quick tunnel, started for each call and stopped after it.
    Cloudflared,
    /// The listener's own loopback address: only for a loopback `twilio_api_base` (tests).
    Loopback,
}

pub(crate) use crate::phone::hours::{Hours, Tier, Window};

/// What `[phone]` says, enabled or not: `phone.status` and `phone.setup` read what is set so far.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PhoneSettings {
    pub(crate) enabled: bool,
    pub(crate) carrier: Carrier,
    /// 한국AI통신: the hub keeps the number's agent connection and answers the owner's calls.
    pub(crate) inbound: bool,
    /// The owner's phone (E.164).
    pub(crate) to: Option<String>,
    /// The Twilio number Cataly calls from (E.164).
    pub(crate) from: Option<String>,
    pub(crate) twilio_file: Option<PathBuf>,
    pub(crate) koreaaitel_file: Option<PathBuf>,
    pub(crate) key_file: Option<PathBuf>,
    pub(crate) speech_model: String,
    pub(crate) voice: String,
    pub(crate) answer_model: String,
    /// When Cataly may call, should avoid calling, and must never call.
    pub(crate) hours: Hours,
    /// IANA zone of the hours; `None`: the system's.
    pub(crate) zone: Option<String>,
    pub(crate) max_call: Duration,
    /// How long a blocking question waits in the channel before Cataly calls; zero calls at once.
    pub(crate) escalate_after: Duration,
    pub(crate) ring: Duration,
    pub(crate) idle_ask: Duration,
    pub(crate) idle_end: Duration,
    /// Calls a day at most; 0 means no cap.
    pub(crate) daily_calls: u32,
    /// Call records older than this many days are removed; 0 keeps none after Cataly read it.
    pub(crate) keep_days: u32,
    pub(crate) cloudflared: String,
    pub(crate) api_base: Base,
    pub(crate) twilio_base: Base,
    pub(crate) koreaaitel_base: Base,
    pub(crate) tunnel: TunnelKind,
    /// How Cataly addresses the owner on the phone; `None`: by the hub language's default.
    pub(crate) name: Option<String>,
    /// The call's language when it differs from `[hub] language`: `ko` or `en`.
    pub(crate) language: Option<super::Language>,
    /// The owner's own words for when Cataly calls, agreed at setup.
    pub(crate) call_for: Vec<String>,
    /// The owner's own words for what never makes a call.
    pub(crate) skip_for: Vec<String>,
    /// Calls to other people, on the owner's request: their time limit, daily cap, and the
    /// hours (in the callee's zone) Cataly never calls them.
    pub(crate) others_max_call: Duration,
    pub(crate) others_daily_calls: u32,
    pub(crate) others_quiet: Vec<Window>,
}

impl Default for PhoneSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            carrier: Carrier::Twilio,
            inbound: false,
            to: None,
            from: None,
            twilio_file: None,
            koreaaitel_file: None,
            key_file: None,
            speech_model: defaults::SPEECH_MODEL.into(),
            voice: defaults::VOICE.into(),
            answer_model: defaults::ANSWER_MODEL.into(),
            hours: Hours::default(),
            zone: None,
            max_call: defaults::MAX_CALL,
            escalate_after: defaults::ESCALATE_AFTER,
            ring: defaults::RING,
            idle_ask: defaults::IDLE_ASK,
            idle_end: defaults::IDLE_END,
            daily_calls: defaults::DAILY_CALLS,
            keep_days: defaults::KEEP_DAYS,
            cloudflared: defaults::CLOUDFLARED.into(),
            api_base: Base::parse(defaults::API_BASE).unwrap_or_else(|_| fallback_base()),
            twilio_base: Base::parse(defaults::TWILIO_BASE).unwrap_or_else(|_| fallback_base()),
            koreaaitel_base: Base::parse(defaults::KOREAAITEL_BASE)
                .unwrap_or_else(|_| fallback_base()),
            tunnel: TunnelKind::Cloudflared,
            name: None,
            language: None,
            call_for: Vec::new(),
            others_max_call: defaults::OTHERS_MAX_CALL,
            others_daily_calls: defaults::OTHERS_DAILY_CALLS,
            others_quiet: Window::parse(defaults::OTHERS_QUIET_HOURS)
                .into_iter()
                .collect(),
            skip_for: Vec::new(),
        }
    }
}

/// Never used: the default URLs above parse. Keeps the default free of a panic path.
fn fallback_base() -> Base {
    Base::parse("http://127.0.0.1").unwrap_or_else(|_| fallback_base())
}

impl PhoneSettings {
    /// The Twilio credentials file.
    pub(crate) fn twilio_path(&self, config_file: &Path) -> PathBuf {
        crate::relay::intake::secret_path(
            self.twilio_file.as_ref(),
            config_file,
            defaults::TWILIO_FILE,
        )
    }

    /// The 한국AI통신 credentials file.
    pub(crate) fn koreaaitel_path(&self, config_file: &Path) -> PathBuf {
        crate::relay::intake::secret_path(
            self.koreaaitel_file.as_ref(),
            config_file,
            defaults::KOREAAITEL_FILE,
        )
    }

    /// The carrier's credentials file.
    pub(crate) fn carrier_path(&self, config_file: &Path) -> PathBuf {
        match self.carrier {
            Carrier::Twilio => self.twilio_path(config_file),
            Carrier::KoreaAiTel => self.koreaaitel_path(config_file),
        }
    }

    /// The `OpenAI` key file.
    pub(crate) fn key_path(&self, config_file: &Path) -> PathBuf {
        crate::relay::intake::secret_path(self.key_file.as_ref(), config_file, defaults::KEY_FILE)
    }
}

/// `[phone]` as read: the settings, and why phone is refused although enabled.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PhoneConfig {
    pub(crate) settings: PhoneSettings,
    /// Non-empty: phone stays off and these name the fields.
    pub(crate) refused: Vec<ConfigError>,
}

impl PhoneConfig {
    /// The settings when phone is on and valid.
    pub(crate) fn on(&self) -> Option<&PhoneSettings> {
        (self.settings.enabled && self.refused.is_empty()).then_some(&self.settings)
    }
}

/// An E.164 number: `+`, then 8 to 15 digits, the first not 0.
pub(crate) fn e164(text: &str) -> bool {
    let Some(digits) = text.strip_prefix('+') else {
        return false;
    };
    (8..=15).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0')
}

/// A model or voice name: 1 to 100 letters, digits, `.`, `-`, `_` or `/`.
fn valid_name(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/'))
}

pub(super) fn parse(load: &mut Vec<ConfigError>, root: &mut Section<'_>) -> PhoneConfig {
    let mut refused = Vec::new();
    let Some(mut s) = root.table(&mut refused, "phone") else {
        return PhoneConfig {
            settings: PhoneSettings::default(),
            refused,
        };
    };
    for key in s.table.keys() {
        if !KEYS.contains(&key.as_str()) {
            load.push(s.error(key, "unknown setting"));
        }
    }
    let mut out = PhoneSettings::default();
    read(&mut refused, &mut s, &mut out);
    s.used.extend(s.table.keys().map(String::as_str));
    if out.enabled {
        for (key, value) in [("to", &out.to), ("from", &out.from)] {
            if value.is_none() {
                refused.push(s.error(key, "required when phone is enabled"));
            }
        }
        if out.hours.call.is_none() {
            refused.push(s.error(
                "call_hours",
                "required when phone is enabled: ask the owner when Cataly may call",
            ));
        }
    }
    PhoneConfig {
        settings: out,
        refused,
    }
}

#[allow(clippy::too_many_lines)]
fn read(errors: &mut Vec<ConfigError>, s: &mut Section<'_>, out: &mut PhoneSettings) {
    out.enabled = s.bool(errors, "enabled").unwrap_or(false);
    out.inbound = s.bool(errors, "inbound").unwrap_or(false);
    match s.string(errors, "provider") {
        None | Some("twilio") => {}
        Some("koreaaitel") => out.carrier = Carrier::KoreaAiTel,
        Some(_) => errors.push(s.error("provider", "expected \"twilio\" or \"koreaaitel\"")),
    }
    for key in ["to", "from"] {
        if let Some(number) = s.string(errors, key) {
            if e164(number) {
                let slot = if key == "to" {
                    &mut out.to
                } else {
                    &mut out.from
                };
                *slot = Some(number.to_string());
            } else {
                errors.push(s.error(key, "expected an E.164 number such as \"+15551234567\""));
            }
        }
    }
    if out.inbound && out.carrier != Carrier::KoreaAiTel {
        errors.push(s.error("inbound", "incoming calls need provider = \"koreaaitel\""));
    }
    for key in ["twilio_file", "koreaaitel_file", "key_file"] {
        if let Some(file) = s.string(errors, key) {
            if Path::new(file).is_absolute() {
                let slot = match key {
                    "twilio_file" => &mut out.twilio_file,
                    "koreaaitel_file" => &mut out.koreaaitel_file,
                    _ => &mut out.key_file,
                };
                *slot = Some(PathBuf::from(file));
            } else {
                errors.push(s.error(key, "must be an absolute path"));
            }
        }
    }
    for key in ["speech_model", "voice", "answer_model"] {
        if let Some(name) = s.string(errors, key) {
            if valid_name(name) {
                let slot = match key {
                    "speech_model" => &mut out.speech_model,
                    "voice" => &mut out.voice,
                    _ => &mut out.answer_model,
                };
                *slot = name.to_string();
            } else {
                errors.push(s.error(key, "expected a model or voice name"));
            }
        }
    }
    for key in [
        "call_hours",
        "avoid_hours",
        "never_hours",
        "others_quiet_hours",
    ] {
        let Some(lines) = s.strings(errors, key) else {
            continue;
        };
        let mut windows = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            match Window::parse(line) {
                Ok(w) => windows.push(w),
                Err(e) => errors.push(ConfigError {
                    path: format!("{}[{i}]", s.child(key)),
                    message: e,
                }),
            }
        }
        match key {
            "call_hours" => out.hours.call = Some(windows),
            "avoid_hours" => out.hours.avoid = windows,
            "never_hours" => out.hours.never = windows,
            _ => out.others_quiet = windows,
        }
    }
    if let Some(zone) = s.string(errors, "zone") {
        if jiff::tz::TimeZone::get(zone).is_ok() {
            out.zone = Some(zone.to_string());
        } else {
            errors.push(s.error("zone", "expected an IANA time zone such as \"Asia/Seoul\""));
        }
    }
    let minute = Duration::from_mins(1);
    for (key, min, max) in [
        ("max_call", minute, Duration::from_hours(4)),
        ("escalate_after", Duration::ZERO, Duration::from_hours(24)),
        ("ring", Duration::from_secs(10), Duration::from_mins(2)),
        ("idle_ask", Duration::from_secs(10), Duration::from_mins(30)),
        ("idle_end", Duration::from_secs(10), Duration::from_mins(30)),
        ("others_max_call", minute, Duration::from_mins(10)),
    ] {
        if let Some(d) = s.duration(errors, key, min, max) {
            *match key {
                "max_call" => &mut out.max_call,
                "escalate_after" => &mut out.escalate_after,
                "ring" => &mut out.ring,
                "idle_ask" => &mut out.idle_ask,
                "idle_end" => &mut out.idle_end,
                _ => &mut out.others_max_call,
            } = d;
        }
    }
    if let Some(n) = s.integer(errors, "daily_calls", 0, 100) {
        out.daily_calls = u32::try_from(n).unwrap_or(defaults::DAILY_CALLS);
    }
    if let Some(n) = s.integer(errors, "others_daily_calls", 0, 20) {
        out.others_daily_calls = u32::try_from(n).unwrap_or(defaults::OTHERS_DAILY_CALLS);
    }
    if let Some(n) = s.integer(errors, "keep_days", 0, 3650) {
        out.keep_days = u32::try_from(n).unwrap_or(defaults::KEEP_DAYS);
    }
    if let Some(program) = s.string(errors, "cloudflared") {
        if program.is_empty() {
            errors.push(s.error("cloudflared", "expected the program's name or path"));
        } else {
            out.cloudflared = program.to_string();
        }
    }
    if let Some(url) = s.string(errors, "api_base") {
        match Base::parse(url) {
            Ok(b) => out.api_base = b,
            Err(e) => errors.push(s.error("api_base", &e)),
        }
    }
    for key in ["twilio_api_base", "koreaaitel_api_base"] {
        if let Some(url) = s.string(errors, key) {
            match Base::parse(url) {
                Ok(b) if b.is_loopback() => {
                    if key == "twilio_api_base" {
                        out.twilio_base = b;
                    } else {
                        out.koreaaitel_base = b;
                    }
                }
                Ok(_) => errors.push(s.error(key, "the test override must point at localhost")),
                Err(e) => errors.push(s.error(key, &e)),
            }
        }
    }
    match s.string(errors, "tunnel") {
        None | Some("cloudflared") => {}
        Some("loopback") if out.twilio_base.is_loopback() || out.koreaaitel_base.is_loopback() => {
            out.tunnel = TunnelKind::Loopback;
        }
        Some("loopback") => errors.push(s.error(
            "tunnel",
            "\"loopback\" is only for tests, with a loopback carrier API base",
        )),
        Some(_) => errors.push(s.error("tunnel", "expected \"cloudflared\"")),
    }
    match s.string(errors, "language") {
        None => {}
        Some("ko") => out.language = Some(super::Language::Korean),
        Some("en") => out.language = Some(super::Language::English),
        Some(_) => errors.push(s.error("language", "expected \"ko\" or \"en\"")),
    }
    for key in ["call_for", "skip_for"] {
        if let Some(list) = s.strings(errors, key) {
            if list.len() > 20
                || list
                    .iter()
                    .any(|l| l.trim().is_empty() || l.chars().count() > 300)
            {
                errors.push(s.error(key, "expected at most 20 lines of 1 to 300 characters"));
            } else if key == "call_for" {
                out.call_for = list;
            } else {
                out.skip_for = list;
            }
        }
    }
    if let Some(name) = s.string(errors, "name") {
        let name = name.trim();
        if (1..=40).contains(&name.chars().count()) && !name.contains(['\n', '"']) {
            out.name = Some(name.to_string());
        } else {
            errors.push(s.error("name", "expected 1 to 40 characters on one line"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone(text: &str) -> PhoneConfig {
        crate::config::parse(text).unwrap().phone
    }

    const ON: &str = "[phone]\nenabled = true\nto = \"+15555550100\"\nfrom = \"+15555550111\"\n";

    #[test]
    fn off_by_default_with_the_documented_defaults() {
        let p = phone("");
        assert!(p.on().is_none());
        assert_eq!(p.settings.speech_model, "gpt-live-1.1");
        assert!(p.settings.hours.call.is_none());
        assert_eq!(p.settings.max_call, Duration::from_mins(30));
        assert_eq!(p.settings.escalate_after, Duration::from_mins(30));
        assert_eq!(
            phone("[phone]\nescalate_after = \"0s\"\n")
                .settings
                .escalate_after,
            Duration::ZERO
        );
        assert_eq!(p.settings.idle_ask, Duration::from_mins(2));
        assert_eq!(p.settings.idle_end, Duration::from_mins(1));
    }

    #[test]
    fn enabled_needs_the_carrier_number_and_the_owners_hours() {
        let p = phone("[phone]\nenabled = true\nto = \"+15550100\"\n");
        assert!(p.on().is_none());
        let paths: Vec<&str> = p.refused.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["phone.from", "phone.call_hours"]);
        let asked = phone(&format!("{ON}call_hours = [\"mon-fri 09:00-21:00\"]\n"));
        assert!(asked.on().is_some(), "{:?}", asked.refused);
    }

    #[test]
    fn unknown_keys_fail_the_load_and_bad_values_name_their_field() {
        assert!(crate::config::parse("[phone]\nring_for = \"5s\"\n").is_err());
        let p = phone(
            "[phone]\nnever_hours = [\"daily 00:00-07:00\", \"someday 25:00-08:00\"]\n\
             tunnel = \"loopback\"\nmax_call = \"5h\"\n",
        );
        let paths: Vec<&str> = p.refused.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            ["phone.never_hours[1]", "phone.max_call", "phone.tunnel"]
        );
    }

    #[test]
    fn incoming_calls_need_koreaaitel() {
        let twilio = phone("[phone]\ninbound = true\n");
        let paths: Vec<&str> = twilio.refused.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["phone.inbound"]);
        let kat = phone("[phone]\nprovider = \"koreaaitel\"\ninbound = true\n");
        assert!(kat.refused.is_empty(), "{:?}", kat.refused);
        assert!(kat.settings.inbound);
    }
}
