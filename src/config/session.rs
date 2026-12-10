//! `[sessions]`, `[cataly]` and `[fallback]` (HOST req. 17-18, 21, 89; DESIGN 4.2, 9.2): the
//! session cap, the provider credentials and extra flags OMP children get, the owner's spend-offer
//! phrases, the standing chat session, and the 0.2.10 model fallback carried to OMP for one more
//! version.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{CATALY_SECTION, ConfigError, Section, WORK_THREADS};
use crate::omp::tools::Eval;
use crate::omp::transcript::model_selector;

pub(crate) mod profile_migration;

/// Live OMP children allowed by default (HOST req. 89).
const DEFAULT_CAP: u32 = 8;
/// `[cataly] idle_sleep`: the default, and the range of a sleep that is on (`0s` turns it off).
const IDLE_SLEEP: Duration = Duration::from_hours(2);
const IDLE_SLEEP_MIN: Duration = Duration::from_mins(5);
const IDLE_SLEEP_MAX: Duration = Duration::from_hours(720);
/// Thinking levels OMP accepts on its command line.
pub(crate) const THINKING: [&str; 8] = [
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
];
/// `retry.fallbackOn` values.
const FALLBACK_ON: [&str; 3] = ["any", "usage-limit", "except-usage-limit"];
/// Flags the hub sets itself or that would change what the hub controls (HOST req. 18-19).
const RESERVED_FLAGS: [&str; 23] = [
    "mode",
    "session-dir",
    "resume",
    "r",
    "continue",
    "c",
    "restore",
    "fork",
    "print",
    "p",
    "goal",
    "plan",
    "approval-mode",
    "auto-approve",
    "yolo",
    "cwd",
    "config",
    "model",
    "thinking",
    "append-system-prompt",
    "system-prompt",
    "tools",
    "no-session",
];

/// `[sessions]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSettings {
    /// Live OMP children at most, roles included (1-32).
    pub(crate) cap: u32,
    /// Whether the gateway may fetch and install a managed Superkit release.
    pub(crate) superkit_auto_update: bool,
    /// Environment variable names passed from the hub to OMP children (provider credentials).
    pub(crate) credentials: Vec<String>,
    /// Owner-approved extra flags, each `--name` or `--name=value`.
    pub(crate) extra_flags: Vec<String>,
    /// Owner phrases that mark a dialog as a spend offer, besides the built-in ones.
    pub(crate) spend_phrases: Vec<String>,
    /// The runtime of new sessions (HOST-30): `headless` (default) or `tern`.
    pub(crate) runtime: RuntimeKind,
    /// The Tern executable: an absolute path or a name on `PATH` (HOST req. 92).
    pub(crate) tern: String,
    /// The Tern session new blocks open in; absent: the session shown (HOST req. 93).
    pub(crate) tern_session: Option<String>,
}

/// Which runtime starts a session (DESIGN 4.1). New sessions take the config's; a stored session
/// keeps the one it was started with (HOST req. 91).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RuntimeKind {
    #[default]
    Headless,
    Tern,
}

impl RuntimeKind {
    /// The name stored with each session (`headless`, `tern`).
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Tern => "tern",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "headless" => Some(Self::Headless),
            "tern" => Some(Self::Tern),
            _ => None,
        }
    }
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            cap: DEFAULT_CAP,
            superkit_auto_update: true,
            credentials: Vec::new(),
            extra_flags: Vec::new(),
            spend_phrases: Vec::new(),
            runtime: RuntimeKind::Headless,
            tern: "tern".into(),
            tern_session: None,
        }
    }
}

/// The folder, in the home folder, a new chat session works in when `[cataly] cwd` is unset.
pub(crate) const LEAD_FOLDER: &str = "cataly-lead";

/// Where a new chat session works when `[cataly] cwd` is unset: Cataly's own folder, so its files
/// and the memory OMP keeps by folder never mix with the home folder's. `None` without `HOME`.
pub(crate) fn default_lead_cwd() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(LEAD_FOLDER))
}

/// OMP's spending and time limits: as extra flags they reach every hosted session, the chat too.
const LIMIT_FLAGS: [&str; 3] = ["--max-cost", "--warn-cost", "--max-time"];

impl SessionSettings {
    /// The entries of `extra_flags` naming one of OMP's spending or time limits, by flag name
    /// alone: OMP itself refuses an invalid value at start, so Cataly does not judge values.
    fn limit_flags(&self) -> Vec<&str> {
        self.extra_flags
            .iter()
            .map(String::as_str)
            .filter(|flag| {
                let name = flag.split_once('=').map_or(*flag, |(name, _)| name);
                LIMIT_FLAGS.contains(&name)
            })
            .collect()
    }

    /// The one `cataly config check` warning for OMP's spending and time limits in `extra_flags`.
    /// A warning, not a refusal.
    pub(crate) fn limit_warning(&self) -> Option<String> {
        let found = self.limit_flags();
        (!found.is_empty()).then(|| {
            format!(
                "sessions.extra_flags holds {}: extra flags reach every session Cataly hosts, \
                 Cataly's own chat included; only --max-cost stops model requests (--warn-cost \
                 only warns, --max-time ends model turns after that time)",
                found.join(", ")
            )
        })
    }
}

/// `[cataly]`: present means the hub keeps a standing chat session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeadSettings {
    /// `provider/id`.
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    /// Working directory of a new session; default [`default_lead_cwd`].
    pub(crate) cwd: Option<PathBuf>,
    /// The lead must resume exactly this OMP session (HOST req. 82).
    pub(crate) session_id: Option<String>,
    /// Owner-only file with the role instructions (`--append-system-prompt`).
    pub(crate) instructions: Option<PathBuf>,
    /// Start the lead when the hub starts (default true).
    pub(crate) autostart: bool,
    /// How long the lead must be fully idle before the hub stops its OMP and keeps its session;
    /// `None` (`0s`) never.
    pub(crate) idle_sleep: Option<Duration>,
    /// How the lead answers owner messages (DISC-OUT req. 21).
    pub(crate) answers: Answers,
    /// Who takes the owner's messages in a lane's thread.
    pub(crate) lane_threads: LaneThreads,
    /// The lead's eval setting: `on` (default) offers it under the owner's OMP approvals, `ask`
    /// holds every cell for the owner, `deny` hides eval.
    pub(crate) eval: Eval,
    /// Owner messages that stop the current turn of the room's session instead of reaching it,
    /// lowercased; empty (the default) turns the stop off.
    pub(crate) stop_words: Vec<String>,
}

/// `[cataly] stop_words`: at most this many, each at most this many characters.
const STOP_WORDS_MAX: usize = 16;
const STOP_WORD_CHARS: usize = 32;

/// `[cataly] stop_words`: one-line words or short phrases, kept lowercased and trimmed.
fn stop_words(errors: &mut Vec<ConfigError>, l: &mut Section<'_>) -> Vec<String> {
    let words = l.strings(errors, "stop_words").unwrap_or_default();
    if words.len() > STOP_WORDS_MAX {
        errors.push(l.error(
            "stop_words",
            &format!("at most {STOP_WORDS_MAX} stop words"),
        ));
        return Vec::new();
    }
    let mut kept = Vec::new();
    for word in words {
        let word = word.trim().to_lowercase();
        if word.is_empty()
            || word.chars().count() > STOP_WORD_CHARS
            || word.chars().any(char::is_control)
        {
            errors.push(l.error(
                "stop_words",
                &format!("each stop word is 1 to {STOP_WORD_CHARS} characters on one line"),
            ));
            return Vec::new();
        }
        if !kept.contains(&word) {
            kept.push(word);
        }
    }
    kept
}

impl LeadSettings {
    /// Whether the owner's `text` is exactly one of the stop words, case and surrounding blanks
    /// aside. Nothing else is stripped: `/stop@some_bot` is addressed to a bot, maybe another.
    pub(crate) fn is_stop_word(&self, text: &str) -> bool {
        if self.stop_words.is_empty() {
            return false;
        }
        let text = text.trim().to_lowercase();
        self.stop_words.contains(&text)
    }
}

/// `[cataly] answers`: who posts Cataly's answer to an owner message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Answers {
    /// The hub posts the final message of the turn the request started.
    #[default]
    Final,
    /// Only what the lead posts with its tool's `answer` operation; final messages are not posted.
    Tool,
}

/// `[cataly] answers`: `final` (the default) or `tool`.
fn answers(errors: &mut Vec<ConfigError>, l: &mut Section<'_>) -> Answers {
    match l.string(errors, "answers") {
        None | Some("final") => Answers::Final,
        Some("tool") => Answers::Tool,
        Some(_) => {
            errors.push(l.error("answers", "expected final or tool"));
            Answers::Final
        }
    }
}

/// `[cataly] work_threads`: who takes the owner's messages in a work thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LaneThreads {
    /// The lane that names the thread (DISC-IN req. 41-42).
    #[default]
    Lane,
    /// The lead, told whose thread it is; it passes the lane its part with `lane.send`.
    Lead,
}

/// `[cataly] work_threads`: `work` (the default) or `cataly`.
fn lane_threads(
    errors: &mut Vec<ConfigError>,
    l: &mut Section<'_>,
    warnings: &mut Vec<String>,
) -> LaneThreads {
    let Some(key) = l.aliased_key(errors, warnings, WORK_THREADS) else {
        return LaneThreads::default();
    };
    match l.string(errors, key) {
        None | Some("work") => LaneThreads::Lane,
        Some("cataly") => LaneThreads::Lead,
        Some(legacy @ ("lane" | "lead")) => {
            let (canonical, routing) = if legacy == "lane" {
                ("work", LaneThreads::Lane)
            } else {
                ("cataly", LaneThreads::Lead)
            };
            warnings.push(format!(
                "{} value {legacy:?} is deprecated; use {canonical:?}",
                l.child(key),
            ));
            routing
        }
        Some(_) => {
            errors.push(l.error(key, "expected work or cataly"));
            LaneThreads::default()
        }
    }
}

/// `[cataly] eval` and `[work] eval`: `on` (the default), `ask` or `deny`. An invalid value refuses
/// the whole file, so none is ever guessed.
pub(super) fn eval(errors: &mut Vec<ConfigError>, s: &mut Section<'_>) -> Eval {
    match s.string(errors, "eval") {
        None | Some("on") => Eval::On,
        Some("ask") => Eval::Ask,
        Some("deny") => Eval::Deny,
        Some(_) => {
            errors.push(s.error("eval", "expected on, ask or deny"));
            Eval::Deny
        }
    }
}

/// `[fallback]` of a 0.2.10 file (DESIGN 9.2). This version still writes it into the overlay as
/// OMP's `retry.*` settings, and `config check` asks to move it there; the next drops it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FallbackSettings {
    /// `retry.fallbackOn`.
    pub(crate) on: Option<String>,
    /// `retry.fallbackChains`: role -> ordered `provider/id` list.
    pub(crate) chains: BTreeMap<String, Vec<String>>,
}

/// `[fallback]`, read as 0.2.10 read it: `None` when the file has no such section.
pub(super) fn fallback(
    errors: &mut Vec<ConfigError>,
    root: &mut Section<'_>,
) -> Option<FallbackSettings> {
    let mut f = root.table(errors, "fallback")?;
    let mut fallback = FallbackSettings::default();
    if let Some(on) = f.string(errors, "on") {
        if FALLBACK_ON.contains(&on) {
            fallback.on = Some(on.to_string());
        } else {
            errors.push(f.error("on", &format!("expected one of {}", FALLBACK_ON.join(", "))));
        }
    }
    if let Some(mut chains) = f.table(errors, "chains") {
        for (role, value) in chains.entries() {
            let path = chains.child(role);
            let list: Option<Vec<String>> = value
                .as_array()
                .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect());
            match list {
                Some(list) if list.iter().all(|m| model_selector(m)) => {
                    fallback.chains.insert(role.clone(), list);
                }
                _ => errors.push(ConfigError {
                    path,
                    message: "expected a list of provider/id models".into(),
                }),
            }
        }
    }
    f.finish(errors);
    Some(fallback)
}

fn absolute(
    errors: &mut Vec<ConfigError>,
    s: &Section<'_>,
    key: &str,
    value: &str,
) -> Option<PathBuf> {
    if Path::new(value).is_absolute() {
        Some(PathBuf::from(value))
    } else {
        errors.push(s.error(key, "must be an absolute path"));
        None
    }
}

fn env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with("CATALY_")
}

/// Why an extra flag is refused, if it is.
pub(crate) fn extra_flag_error(flag: &str) -> Option<String> {
    let Some(body) = flag.strip_prefix("--") else {
        return Some(format!(
            "'{flag}': only --name or --name=value flags are accepted (no positional text or short flags)"
        ));
    };
    let name = body.split_once('=').map_or(body, |(n, _)| n);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Some(format!("'{flag}' is not a flag"));
    }
    if RESERVED_FLAGS.contains(&name) {
        return Some(format!(
            "'--{name}' is set by the hub and may not be overridden"
        ));
    }
    if name == "extension" || name.starts_with("approval") || name.contains("approve") {
        return Some(format!("'--{name}' is not allowed for hosted sessions"));
    }
    None
}

/// `runtime`, `tern` and `tern_session` of `[sessions]` (HOST-30, HOST req. 92-93).
fn runtime(errors: &mut Vec<ConfigError>, s: &mut Section<'_>, sessions: &mut SessionSettings) {
    match s.string(errors, "runtime").map(RuntimeKind::from_name) {
        None => {}
        Some(Some(kind)) => sessions.runtime = kind,
        Some(None) => errors.push(s.error("runtime", "expected headless or tern")),
    }
    if let Some(tern) = s.string(errors, "tern") {
        if tern.trim().is_empty() {
            errors.push(s.error("tern", "must name the Tern executable"));
        } else {
            sessions.tern = tern.to_string();
        }
    }
    sessions.tern_session = s
        .string(errors, "tern_session")
        .filter(|n| !n.trim().is_empty())
        .map(str::to_string);
}

/// `[cataly] idle_sleep`: default 2 h, `0s` off, else 5 m to 720 h.
fn idle_sleep(errors: &mut Vec<ConfigError>, l: &mut Section<'_>) -> Option<Duration> {
    match l.duration(errors, "idle_sleep", Duration::ZERO, IDLE_SLEEP_MAX) {
        None => Some(IDLE_SLEEP),
        Some(Duration::ZERO) => None,
        Some(d) if d < IDLE_SLEEP_MIN => {
            errors.push(l.error("idle_sleep", "must be 0s (off) or between 5m and 720h"));
            None
        }
        Some(d) => Some(d),
    }
}

/// `[cataly]`: `None` without a valid model.
fn lead_section(
    errors: &mut Vec<ConfigError>,
    mut l: Section<'_>,
    warnings: &mut Vec<String>,
) -> Option<LeadSettings> {
    let model = l.required_string(errors, "model").map(str::to_string);
    if let Some(m) = &model
        && !model_selector(m)
    {
        errors.push(l.error("model", "expected provider/id"));
    }
    let thinking = l.string(errors, "thinking").map(str::to_string);
    if let Some(t) = &thinking
        && !THINKING.contains(&t.as_str())
    {
        errors.push(l.error(
            "thinking",
            &format!("expected one of {}", THINKING.join(", ")),
        ));
    }
    let cwd = l
        .string(errors, "cwd")
        .and_then(|v| absolute(errors, &l, "cwd", v));
    let instructions = l
        .string(errors, "instructions")
        .and_then(|v| absolute(errors, &l, "instructions", v));
    let session_id = l
        .string(errors, "session_id")
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string);
    let autostart = l.bool(errors, "autostart").unwrap_or(true);
    let idle_sleep = idle_sleep(errors, &mut l);
    let answers = answers(errors, &mut l);
    let lane_threads = lane_threads(errors, &mut l, warnings);
    let eval = eval(errors, &mut l);
    let stop_words = stop_words(errors, &mut l);
    l.finish(errors);
    let model = model.filter(|m| model_selector(m))?;
    Some(LeadSettings {
        model,
        thinking,
        cwd,
        session_id,
        instructions,
        autostart,
        idle_sleep,
        answers,
        lane_threads,
        eval,
        stop_words,
    })
}

pub(super) fn parse(
    errors: &mut Vec<ConfigError>,
    root: &mut Section<'_>,
    sessions: &mut SessionSettings,
    lead: &mut Option<LeadSettings>,
    warnings: &mut Vec<String>,
) {
    if let Some(mut s) = root.table(errors, "sessions") {
        sessions.superkit_auto_update = s.bool(errors, "superkit_auto_update").unwrap_or(true);
        if let Some(cap) = s.integer(errors, "cap", 1, 32) {
            sessions.cap = u32::try_from(cap).unwrap_or(DEFAULT_CAP);
        }
        for name in s.strings(errors, "credentials").unwrap_or_default() {
            if env_name(&name) {
                sessions.credentials.push(name);
            } else {
                errors.push(s.error(
                    "credentials",
                    &format!("'{name}' is not an environment variable name Cataly passes on"),
                ));
            }
        }
        for flag in s.strings(errors, "extra_flags").unwrap_or_default() {
            match extra_flag_error(&flag) {
                None => sessions.extra_flags.push(flag),
                Some(e) => errors.push(s.error("extra_flags", &e)),
            }
        }
        sessions.spend_phrases = s
            .strings(errors, "spend_phrases")
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.to_lowercase())
            .filter(|p| !p.trim().is_empty())
            .collect();
        runtime(errors, &mut s, sessions);
        s.finish(errors);
    }
    if let Some(key) = root.aliased_key(errors, warnings, CATALY_SECTION)
        && let Some(l) = root.table(errors, key)
    {
        *lead = lead_section(errors, l, warnings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_flags_cannot_take_over_the_launch() {
        assert_eq!(extra_flag_error("--no-skills"), None);
        assert_eq!(extra_flag_error("--service-tier=flex"), None);
        for bad in [
            "--mode=rpc",
            "--resume",
            "-r",
            "hello",
            "--session-dir=/x",
            "--approval-mode=yolo",
            "--config=x",
            "--model=a/b",
            "--extension=x.ts",
            "--auto-approve",
            "--",
        ] {
            assert!(extra_flag_error(bad).is_some(), "{bad}");
        }
    }

    /// OMP's spending and time limits in `extra_flags` are found by flag name alone, whatever the
    /// value, and give one warning; other flags give none. The file stays valid.
    #[test]
    fn cost_and_time_limits_in_extra_flags_warn_once() {
        let sessions = |list: &str| {
            crate::config::parse(&format!("[sessions]\nextra_flags = [{list}]\n"))
                .map(|c| c.sessions)
        };
        let s = sessions(
            "\"--max-cost=5\", \"--no-skills\", \"--max-time=8h\", \"--warn-cost=lots\", \
             \"--max-cost\"",
        )
        .unwrap();
        assert_eq!(
            s.limit_flags(),
            [
                "--max-cost=5",
                "--max-time=8h",
                "--warn-cost=lots",
                "--max-cost"
            ]
        );
        let warned = s.limit_warning().expect("limits warn");
        for flag in ["--max-cost=5", "--max-time=8h", "--warn-cost=lots"] {
            assert!(warned.contains(flag), "{flag}: {warned}");
        }
        assert!(!warned.contains("--no-skills"), "{warned}");
        for quiet in [
            "",
            "\"--no-skills\"",
            "\"--max-costs=5\"",
            "\"--service-tier=flex\"",
        ] {
            let s = sessions(quiet).unwrap();
            assert!(s.limit_flags().is_empty(), "{quiet}");
            assert_eq!(s.limit_warning(), None, "{quiet}");
        }
        // A value in its own entry is positional text, refused like any other.
        assert!(sessions("\"--max-cost\", \"5\"").is_err());
    }

    #[test]
    fn sections_parse_and_name_their_errors() {
        let config = crate::config::parse(
            "[sessions]\ncap = 4\ncredentials = [\"ANTHROPIC_API_KEY\"]\nspend_phrases = [\"Top Up\"]\n\
             [lead]\nmodel = \"p/m\"\nthinking = \"low\"\n",
        )
        .unwrap();
        assert_eq!(config.sessions.cap, 4);
        assert_eq!(config.sessions.spend_phrases, ["top up"]);
        assert_eq!(config.lead.as_ref().unwrap().model, "p/m");
        assert_eq!(config.lead.as_ref().unwrap().answers, Answers::Final);
        let tool = crate::config::parse("[lead]\nmodel = \"p/m\"\nanswers = \"tool\"\n").unwrap();
        assert_eq!(tool.lead.unwrap().answers, Answers::Tool);
        assert!(crate::config::parse("[lead]\nmodel = \"p/m\"\nanswers = \"auto\"\n").is_err());
        assert_eq!(
            config.lead.as_ref().unwrap().lane_threads,
            LaneThreads::Lane
        );
        let lead =
            crate::config::parse("[lead]\nmodel = \"p/m\"\nlane_threads = \"lead\"\n").unwrap();
        assert_eq!(lead.lead.unwrap().lane_threads, LaneThreads::Lead);
        assert!(
            crate::config::parse("[lead]\nmodel = \"p/m\"\nlane_threads = \"both\"\n").is_err()
        );
        assert_eq!(config.lead.as_ref().unwrap().eval, Eval::On);
        for (value, eval) in [("on", Eval::On), ("ask", Eval::Ask), ("deny", Eval::Deny)] {
            let set = format!("[lead]\nmodel = \"p/m\"\neval = \"{value}\"\n");
            assert_eq!(crate::config::parse(&set).unwrap().lead.unwrap().eval, eval);
        }
        for bad in ["\"allow\"", "\"yolo\"", "true"] {
            let errors = crate::config::parse(&format!("[lead]\nmodel = \"p/m\"\neval = {bad}\n"))
                .unwrap_err();
            assert!(errors.iter().any(|e| e.path == "lead.eval"), "{bad}");
        }
        let errors = crate::config::parse(
            "[sessions]\ncap = 99\ncredentials = [\"CATALY_X\"]\n[lead]\nmodel = \"bad\"\n",
        )
        .unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|e| e.path.as_str()).collect();
        for p in ["sessions.cap", "sessions.credentials", "lead.model"] {
            assert!(paths.contains(&p), "{p}: {paths:?}");
        }
    }

    #[test]
    fn lead_instructions_still_require_an_absolute_path() {
        let errors = crate::config::parse(
            "[lead]\nmodel = \"p/m\"\ninstructions = \"relative/prompt.md\"\n",
        )
        .unwrap_err();
        assert!(errors.iter().any(|e| e.path == "lead.instructions"));
    }

    #[test]
    fn idle_sleep_is_two_hours_off_at_zero_and_bounded() {
        let lead = |extra: &str| {
            crate::config::parse(&format!("[lead]\nmodel = \"p/m\"\n{extra}"))
                .map(|c| c.lead.unwrap().idle_sleep)
        };
        assert_eq!(lead("").unwrap(), Some(Duration::from_hours(2)));
        assert_eq!(lead("idle_sleep = \"0s\"").unwrap(), None);
        assert_eq!(
            lead("idle_sleep = \"5m\"").unwrap(),
            Some(Duration::from_mins(5))
        );
        assert_eq!(
            lead("idle_sleep = \"720h\"").unwrap(),
            Some(Duration::from_hours(720))
        );
        for bad in ["\"4m59s\"", "\"721h\"", "\"soon\"", "30"] {
            let errors = lead(&format!("idle_sleep = {bad}")).unwrap_err();
            assert!(
                errors.iter().any(|e| e.path == "lead.idle_sleep"),
                "{bad}: {errors:?}"
            );
        }
    }

    #[test]
    fn stop_words_are_off_by_default_and_match_whole_messages() {
        let lead = |extra: &str| {
            crate::config::parse(&format!("[cataly]\nmodel = \"p/m\"\n{extra}"))
                .map(|c| c.lead.unwrap())
        };
        let none = lead("").unwrap();
        assert_eq!(none.stop_words.len(), 0);
        assert!(!none.is_stop_word("/stop"));
        let some = lead("stop_words = [\" /Stop \", \"멈춰\", \"/stop\"]").unwrap();
        assert_eq!(some.stop_words, ["/stop", "멈춰"]);
        for yes in ["/stop", " /STOP\n", "멈춰"] {
            assert!(some.is_stop_word(yes), "{yes:?}");
        }
        for no in [
            "/stop now",
            "please /stop",
            "멈춰 줘",
            "/stop@other_bot",
            "stop",
        ] {
            assert!(!some.is_stop_word(no), "{no:?}");
        }
        let many = format!(
            "stop_words = [{}]",
            (0..17)
                .map(|n| format!("\"w{n}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for bad in [
            "stop_words = [\"\"]",
            "stop_words = [\"a\\nb\"]",
            "stop_words = [\"123456789012345678901234567890123\"]",
            "stop_words = \"/stop\"",
            many.as_str(),
        ] {
            let errors = lead(bad).unwrap_err();
            assert!(
                errors.iter().any(|e| e.path == "cataly.stop_words"),
                "{bad}: {errors:?}"
            );
        }
    }
}
