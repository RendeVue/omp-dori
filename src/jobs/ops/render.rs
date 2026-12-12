//! The words and Discord messages of the ops room, in the owner's language: the panel (a
//! Components V2 container) with its buttons, the alerts (embeds) and their resolved form, the
//! usage table, and the short lines of the recent list. Everything here is pure: the facts come
//! in, a message body goes out, within Discord's component and embed limits.

pub(crate) mod models;
pub(crate) mod work;

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::config::Language;
use crate::jobs::event::field;
use crate::jobs::owner::pressure::Low;
use crate::lanes::ThreadStatus;

/// The embedded artwork's attachment names. An image of the owner's keeps the stem and takes its
/// format's extension (`panel-banner.png`).
pub(crate) const BANNER: &str = "panel-banner.jpg";
pub(crate) const THUMB: &str = "panel-thumb.jpg";
pub(crate) const BANNER_STEM: &str = "panel-banner";
pub(crate) const THUMB_STEM: &str = "panel-thumb";

/// Button IDs on the panel.
pub(crate) const REFRESH: &str = "ops:refresh";
pub(crate) const USAGE: &str = "ops:usage";
pub(crate) const MUTE: &str = "ops:mute";
pub(crate) const WATCH: &str = "ops:watch";
/// The channel select the watch button opens.
pub(crate) const WATCHED: &str = "ops:watched";
/// A worker's details button: this prefix, then its name in the config.
pub(crate) const WORKER: &str = "ops:worker:";
/// The details button of the workers the panel only counts, and the select it opens.
pub(crate) const WORKERS: &str = "ops:workers";
pub(crate) const WORKER_PICK: &str = "ops:worker-pick";
/// Discord's most values in one select; the config allows more watched channels.
pub(crate) const PICKER_MAX: usize = 25;

/// Discord's embed limits (characters).
const TITLE_MAX: usize = 256;
const DESCRIPTION_MAX: usize = 4096;
const EMBED_TOTAL_MAX: usize = 6000;
/// The message flag of a Components V2 message: no `content` or `embeds`, only components. Once
/// set on a message it cannot be removed.
pub(crate) const COMPONENTS_V2: u64 = 1 << 15;
const EPHEMERAL: u64 = 1 << 6;
/// Discord's Components V2 limit on the characters of all text displays together.
const TEXT_TOTAL_MAX: usize = 4000;
/// Characters [`stamp`] adds in place of [`UPDATED_AT`] (`<t:1795660240:R>` for its 9).
const STAMP_GROWTH: usize = 8;
/// Usage lines on the panel, one per account; the usage button shows every limit.
const USAGE_LINES_SHOWN: usize = 6;
const ISSUES_SHOWN: usize = 3;
const BAR_CELLS: usize = 8;

const GREEN: u32 = 0x002E_CC71;
const AMBER: u32 = 0x00F1_C40F;
/// A limit of a provider a live session uses at this per cent or more makes the panel worth a look.
const HIGH_LIMIT: f64 = 90.0;
const RED: u32 = 0x00E7_4C3C;
const GREY: u32 = 0x0095_A5A6;

/// How serious the worst thing on the panel is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Fine,
    Watch,
    Act,
}

/// The host's figures; the health job tells when it is low.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Host {
    pub(crate) load: Option<f64>,
    pub(crate) cpu_busy_percent: Option<f64>,
    pub(crate) memory_free: Option<f64>,
    pub(crate) disk_free_gb: Option<f64>,
    pub(crate) sessions: usize,
}

/// One account's worst limit, or one limit in the usage table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Limit {
    pub(crate) provider: String,
    /// The account's name, when its provider has more than one account.
    pub(crate) account: Option<String>,
    pub(crate) label: String,
    pub(crate) percent: Option<f64>,
    pub(crate) reset_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadState {
    Working,
    Idle,
    /// Waiting for an answer or an approval.
    Blocked,
    Error,
    Starting,
    /// Its start passed the 15 s notice or waits for a retry; the conversation is kept.
    Recovering,
    Stopped,
    Held,
    /// Its OMP stopped after a long idle; a normal state that wakes on the next message.
    Asleep,
    Off,
}

impl LeadState {
    /// The lead's state from its running session (if any), its phase and whether its start is
    /// recovering: one rule for the panel, `cataly status` and the Discord presence.
    pub(crate) fn of(
        session: Option<&crate::host::Snapshot>,
        phase: crate::host::lead::Phase,
        recovering: bool,
    ) -> Self {
        use crate::host::Status;
        use crate::host::lead::Phase;
        match (session, phase) {
            (Some(s), _) if s.quota_blocked.is_some() => Self::Held,
            (Some(s), _) => match s.status {
                Status::Working => Self::Working,
                Status::Blocked => Self::Blocked,
                Status::Error => Self::Error,
                Status::Idle | Status::Unknown => Self::Idle,
            },
            (None, Phase::Starting | Phase::Stopped) if recovering => Self::Recovering,
            (None, Phase::Starting) => Self::Starting,
            (None, Phase::Stopped) => Self::Stopped,
            (None, Phase::Held) => Self::Held,
            (None, Phase::Asleep) => Self::Asleep,
            (None, Phase::NotStarted | Phase::Live) => Self::Off,
        }
    }

    /// The state in the owner's words, as the panel shows it.
    pub(crate) fn word(self, lang: Language) -> &'static str {
        match self {
            Self::Working => t(lang, "작업 중", "working"),
            Self::Idle => t(lang, "대기", "idle"),
            Self::Blocked => t(lang, "답 기다림", "waiting for you"),
            Self::Error => t(lang, "오류", "error"),
            Self::Starting => t(lang, "시작 중", "starting"),
            Self::Recovering => t(lang, "복구 중(대화 보존)", "recovering, conversation kept"),
            Self::Stopped => t(lang, "멈춤", "stopped"),
            Self::Held => t(lang, "보류", "held"),
            Self::Asleep => t(lang, "쉬는 중", "asleep"),
            Self::Off => t(lang, "꺼짐", "off"),
        }
    }
}

/// The lead and the lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct People {
    pub(crate) lead: LeadState,
    /// The lead's configured model while it runs on a fallback, else the model it runs.
    pub(crate) model: Option<String>,
    /// The fallback the lead runs on instead of its configured model.
    pub(crate) fallback: Option<crate::host::OnFallback>,
    pub(crate) running: usize,
    pub(crate) waiting: usize,
    /// The model (`provider/id`, or the requested selector until OMP names one) of every live
    /// session the hub runs, the lead's first. Its length is the count the session cap holds.
    pub(crate) models: Vec<String>,
    /// Every configured worker (docs/design/workers.md 3).
    pub(crate) workers: Vec<WorkerLine>,
    pub(crate) work: Vec<work::Line>,
    pub(crate) work_error: Option<String>,
    /// Open decisions on the decisions board; `None` while the board is off.
    pub(crate) decisions: Option<usize>,
}

/// One worker on the panel: what the hub knows of it, and its lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerLine {
    pub(crate) view: crate::worker::link::View,
    /// Its open lanes, lost ones included.
    pub(crate) lanes: usize,
    /// Lanes lost with its connection; they resume when it answers again.
    pub(crate) lost: usize,
}

/// Characters of a fallback's cause on the panel.
const FALLBACK_CAUSE: usize = 40;

/// Workers with their own line and details button on the panel; the rest share one.
pub(crate) const WORKERS_SHOWN: usize = 4;

impl Default for People {
    fn default() -> Self {
        Self {
            lead: LeadState::Off,
            model: None,
            fallback: None,
            running: 0,
            waiting: 0,
            models: Vec::new(),
            workers: Vec::new(),
            work: Vec::new(),
            work_error: None,
            decisions: None,
        }
    }
}

impl People {
    /// Whether the hub rests: the lead asleep or stopped, no work session open and no session
    /// live. An unreadable work list counts as open.
    pub(crate) fn resting(&self) -> bool {
        matches!(self.lead, LeadState::Asleep | LeadState::Stopped)
            && self.work.is_empty()
            && self.work_error.is_none()
            && self.models.is_empty()
    }
}

/// A worker's state in a few words. One that is not connected while its lost lanes wait for it is
/// reconnecting; an idle one whose check answered is reachable.
fn worker_state(w: &WorkerLine, lang: Language) -> &'static str {
    use crate::worker::link::State;
    match w.view.state {
        State::Online => t(lang, "🟢 연결됨", "🟢 online"),
        State::Idle | State::Offline if w.lost > 0 => t(lang, "🟡 다시 연결 중", "🟡 reconnecting"),
        State::Idle if w.view.checked_ms.is_some() => {
            t(lang, "⚪ 쉬는 중 (연결 가능)", "⚪ idle (reachable)")
        }
        State::Idle => t(lang, "⚪ 쉬는 중", "⚪ idle"),
        State::Offline => t(lang, "🔴 연결 끊김", "🔴 offline"),
        State::Refused => t(lang, "⛔ 연결 거부", "⛔ refused"),
        State::Incompatible => t(lang, "⛔ 버전 비호환", "⛔ incompatible"),
    }
}

/// A worker can run a different OS than the hub. Use its own CPU measure and label in both
/// its panel line and its details, where there is also room for a bar.
fn resources_text(r: &crate::worker::link::Resources, lang: Language, details: bool) -> String {
    let label = if r.cpu_busy_percent.is_some() {
        t(lang, "CPU 사용률", "CPU busy")
    } else if details {
        t(lang, "부하", "Load")
    } else {
        t(lang, "부하", "load")
    };
    let cpu = r.cpu_busy_percent.or(r.load);
    let mut heading = label.to_string();
    if details {
        heading.push(':');
        if let Some(value) = cpu {
            let _ = write!(heading, " {}", bar(f64::from(value)));
        }
    }
    let share = |n: Option<u32>| n.map_or_else(|| "?".to_string(), |n| percent(f64::from(n), 5.0));
    let disk = r
        .disk_free_gb
        .map_or_else(|| "?".to_string(), |d| format!("{d} GB"));
    format!(
        "{heading} {} · {} {} · {} {disk}",
        share(cpu),
        t(lang, "메모리 여유", "memory free"),
        share(r.memory_free),
        t(lang, "디스크 여유", "disk free"),
    )
}

/// `🛰️ linux-box 🟢 연결됨 · Cataly 0.2.9 · 작업 세션 1/2 · 부하 15% · …`: its name, state, Cataly
/// version (when known), lanes, and its load, memory and disk while it is reachable.
fn worker_line(w: &WorkerLine, lang: Language) -> String {
    use crate::worker::link::State;
    let mut line = format!("🛰️ {} {}", plain(&w.view.display), worker_state(w, lang));
    if let Some(v) = &w.view.version {
        let _ = write!(line, " · Cataly {}", plain(v));
    }
    let _ = match lang {
        Language::Korean => write!(line, " · 작업 세션 {}/{}", w.lanes, w.view.lanes_max),
        Language::English => write!(line, " · work sessions {}/{}", w.lanes, w.view.lanes_max),
    };
    if let Some(r) = &w.view.resources
        && matches!(w.view.state, State::Online | State::Idle)
    {
        let _ = write!(line, " · {}", resources_text(r, lang, false));
    }
    line
}

/// The panel's worker lines with their details buttons: one per shown worker, then `🛰️ 외 3대`
/// for the rest.
fn worker_rows(workers: &[WorkerLine], lang: Language, limit: usize) -> Vec<(String, String)> {
    let shown = workers.get(..limit).unwrap_or(workers);
    let mut rows: Vec<(String, String)> = shown
        .iter()
        .map(|w| (worker_line(w, lang), format!("{WORKER}{}", w.view.name)))
        .collect();
    let more = workers.len() - shown.len();
    if more > 0 {
        let text = match lang {
            Language::Korean => format!("🛰️ 외 {more}대"),
            Language::English => format!("🛰️ {more} more workers"),
        };
        rows.push((text, WORKERS.to_string()));
    }
    rows
}

/// A job that is not fine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Issue {
    pub(crate) job: String,
    /// Failed runs or ticks in a row.
    pub(crate) failures: i64,
    /// Held after a broken run until the owner acknowledges it.
    pub(crate) needs_ack: bool,
}

/// One line of the recent list: an event as stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Recent {
    pub(crate) at_ms: i64,
    pub(crate) kind: String,
    pub(crate) job: String,
    #[serde(default)]
    pub(crate) fields: Option<String>,
    pub(crate) text: String,
}

/// Everything the panel shows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Panel {
    pub(crate) host: Host,
    /// `None` when no usage data was read.
    pub(crate) limits: Option<Vec<Limit>>,
    /// The time of a cached usage answer served stale, otherwise `None`.
    pub(crate) stale_usage_ms: Option<i64>,
    pub(crate) people: People,
    /// `None` when the unanswered-message count could not be read.
    pub(crate) unanswered: Option<i64>,
    pub(crate) voice: Option<super::voice::Voice>,
    pub(crate) jobs: usize,
    pub(crate) issues: Vec<Issue>,
    pub(crate) recent: Vec<Recent>,
    pub(crate) muted_until_ms: Option<i64>,
    /// The mute button's length, in minutes.
    pub(crate) mute_minutes: u64,
    /// The panel is not pinned because the bot may not pin messages.
    pub(crate) pin_refused: bool,
    /// The attachment name of the banner the body shows (`attachment://<name>`).
    pub(crate) banner: String,
}

/// Stands for the update time in a rendered panel; [`stamp`] puts the time in its place when the
/// message is sent, so an unchanged panel renders the same body.
const UPDATED_AT: &str = "\u{1}updated\u{1}";

/// Puts the update time `now`, as a relative time the reader's client words, wherever a message
/// body holds [`UPDATED_AT`]; a body without it is left as it is.
pub(crate) fn stamp(body: &mut Value, now: i64) {
    match body {
        Value::String(s) if s.contains(UPDATED_AT) => *s = s.replace(UPDATED_AT, &when(now, 'R')),
        Value::Array(list) => list.iter_mut().for_each(|v| stamp(v, now)),
        Value::Object(map) => map.values_mut().for_each(|v| stamp(v, now)),
        _ => {}
    }
}

/// The small last line: the version, after the unpinned note while the bot may not pin.
fn footer(pin_refused: bool, lang: Language, version: &str) -> String {
    let tail = format!("Cataly {version}");
    if pin_refused {
        let note = t(
            lang,
            "⚠️ 고정 안 됨: 봇에 메시지 고정 권한이 없어요",
            "⚠️ Not pinned: the bot has no permission to pin messages",
        );
        format!("-# {note} · {tail}")
    } else {
        format!("-# {tail}")
    }
}

/// Korean or English.
fn t(lang: Language, ko: &'static str, en: &'static str) -> &'static str {
    match lang {
        Language::Korean => ko,
        Language::English => en,
    }
}

/// A Discord timestamp the reader's client shows in its own time and words (`R`: relative, `t`:
/// short time, `f`: date and time).
pub(crate) fn when(ms: i64, style: char) -> String {
    format!("<t:{}:{style}>", ms.div_euclid(1000))
}

/// A text bar of eight cells for a share in per cent.
pub(crate) fn bar(percent: f64) -> String {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let full = ((percent.clamp(0.0, 100.0) / 100.0) * BAR_CELLS as f64).round() as usize;
    let full = full.min(BAR_CELLS);
    format!("`{}{}`", "▰".repeat(full), "▱".repeat(BAR_CELLS - full))
}

/// A share rounded to whole per cent; values that move every tick are rounded to 5 so the panel is
/// not edited for noise.
fn percent(p: f64, step: f64) -> String {
    format!("{:.0}%", (p / step).round() * step)
}

/// Cuts to `max` characters, ending a cut with an ellipsis.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Plain text for inside an embed: markdown characters are escaped, control characters flattened.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '`' | '*' | '_' | '~' | '|' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Why the panel is not green, most important first.
enum Reason<'a> {
    Held,
    /// Jobs failing twice or more in a row.
    Failing(Vec<&'a str>),
    /// Jobs held until the owner acknowledges them.
    Ack(Vec<&'a str>),
    Limit(&'a Limit),
    /// Jobs with one failure.
    Erring(Vec<&'a str>),
    LeadError,
    /// The lead restarting on its kept conversation.
    LeadRecovering,
}

/// The reasons named after the summary; the rest are counted.
const REASONS_SHOWN: usize = 4;

impl Panel {
    /// Red only when the owner must act: a job failing or waiting for an ack, or the lead held.
    pub(crate) fn level(&self) -> Level {
        self.reasons().first().map_or(Level::Fine, |(l, _)| *l)
    }

    /// The panel without the numbers that move on their own: load, free memory and disk (the
    /// host's and each worker's), usage shares and reset times. A usage share keeps the side of
    /// [`HIGH_LIMIT`] it is on, which names a reason; states, reasons, colour and counts stay as
    /// they are.
    pub(crate) fn steady(&self) -> Self {
        let mut p = self.clone();
        let host = &mut p.host;
        for n in [
            &mut host.load,
            &mut host.cpu_busy_percent,
            &mut host.memory_free,
            &mut host.disk_free_gb,
        ]
        .into_iter()
        .flatten()
        {
            *n = 0.0;
        }
        for l in p.limits.iter_mut().flatten() {
            if let Some(n) = &mut l.percent {
                *n = if *n >= HIGH_LIMIT { HIGH_LIMIT } else { 0.0 };
            }
            if let Some(r) = &mut l.reset_ms {
                *r = 0;
            }
        }
        // A connected worker is seen now, on every pass; a worker's figures and check times move.
        for w in &mut p.people.workers {
            w.view.seen_ms = None;
            w.view.checked_ms = w.view.checked_ms.map(|_| 0);
            if let Some(r) = &mut w.view.resources {
                for n in [
                    &mut r.load,
                    &mut r.cpu_busy_percent,
                    &mut r.memory_free,
                    &mut r.disk_free_gb,
                ]
                .into_iter()
                .flatten()
                {
                    *n = 0;
                }
                r.at_ms = 0;
            }
        }
        // Context use moves between turns. TODO counts and metric availability remain meaningful.
        for work in &mut p.people.work {
            work.context_percent = work.context_percent.map(|_| 0);
        }
        p
    }

    /// Every reason the panel is not green, the most serious first.
    fn reasons(&self) -> Vec<(Level, Reason<'_>)> {
        let mut out = Vec::new();
        if self.people.lead == LeadState::Held {
            out.push((Level::Act, Reason::Held));
        }
        let jobs = |keep: fn(&Issue) -> bool| -> Vec<&str> {
            self.issues
                .iter()
                .filter(|i| keep(i))
                .map(|i| i.job.as_str())
                .collect()
        };
        let failing = jobs(|i| !i.needs_ack && i.failures >= 2);
        if !failing.is_empty() {
            out.push((Level::Act, Reason::Failing(failing)));
        }
        let ack = jobs(|i| i.needs_ack);
        if !ack.is_empty() {
            out.push((Level::Act, Reason::Ack(ack)));
        }
        for l in self.limits.iter().flatten() {
            if self.used_by_a_session(&l.provider) && l.percent.is_some_and(|p| p >= HIGH_LIMIT) {
                out.push((Level::Watch, Reason::Limit(l)));
            }
        }
        let erring = jobs(|i| !i.needs_ack && i.failures < 2);
        if !erring.is_empty() {
            out.push((Level::Watch, Reason::Erring(erring)));
        }
        if self.people.lead == LeadState::Error {
            out.push((Level::Watch, Reason::LeadError));
        }
        if self.people.lead == LeadState::Recovering {
            out.push((Level::Watch, Reason::LeadRecovering));
        }
        out
    }

    /// Whether a live session uses `provider`. A model without a provider may use any of them.
    fn used_by_a_session(&self, provider: &str) -> bool {
        self.people.models.iter().any(|m| match m.split_once('/') {
            Some((p, _)) if !p.is_empty() => p == provider,
            _ => true,
        })
    }

    /// The reasons after the summary, in a few words each: `작업 실패 (github) · openai 한도 92%`.
    fn reason_words(&self, lang: Language) -> String {
        let names = |jobs: &[&str]| jobs.iter().map(|j| plain(j)).collect::<Vec<_>>().join(", ");
        let reasons = self.reasons();
        let mut words: Vec<String> = reasons
            .iter()
            .take(REASONS_SHOWN)
            .map(|(_, r)| match r {
                Reason::Held => t(lang, "Cataly 보류", "Cataly held").into(),
                Reason::Failing(jobs) => {
                    format!("{} ({})", t(lang, "작업 실패", "job failing"), names(jobs))
                }
                Reason::Ack(jobs) => format!(
                    "{} ({})",
                    t(lang, "작업 확인 필요", "job needs your ack"),
                    names(jobs)
                ),
                Reason::Limit(l) => {
                    let p = l
                        .percent
                        .map_or_else(|| "?".to_string(), |p| percent(p, 1.0));
                    format!("{} {} {p}", limit_name(l), t(lang, "한도", "limit"))
                }
                Reason::Erring(jobs) => {
                    format!("{} ({})", t(lang, "작업 오류", "job error"), names(jobs))
                }
                Reason::LeadError => t(lang, "Cataly 오류", "Cataly error").into(),
                Reason::LeadRecovering => t(lang, "Cataly 복구 중", "Cataly recovering").into(),
            })
            .collect();
        if reasons.len() > REASONS_SHOWN {
            let more = reasons.len() - REASONS_SHOWN;
            words.push(match lang {
                Language::Korean => format!("외 {more}개"),
                Language::English => format!("{more} more"),
            });
        }
        cut(&words.join(" · "), REASONS_MAX)
    }
}

/// The reasons after the summary stay within about two lines.
const REASONS_MAX: usize = 160;

/// What the host is low on, as short labels: `디스크 부족 · 메모리 부족`.
pub(crate) fn low_labels(low: Low, lang: Language) -> String {
    [
        (low.disk, t(lang, "디스크 부족", "low disk")),
        (low.memory, t(lang, "메모리 부족", "low memory")),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, w)| *w)
    .collect::<Vec<_>>()
    .join(" · ")
}

fn host_value(h: &Host, lang: Language) -> String {
    let mut out = String::new();
    let label = if h.cpu_busy_percent.is_some() || (cfg!(windows) && h.load.is_none()) {
        t(lang, "CPU 사용률", "CPU busy")
    } else {
        t(lang, "부하", "Load")
    };
    match h.cpu_busy_percent.or(h.load) {
        Some(l) => {
            let _ = writeln!(out, "{label} {} {}", bar(l), percent(l, 5.0));
        }
        None => {
            let _ = writeln!(out, "{label} ?");
        }
    }
    let memory = h
        .memory_free
        .map_or_else(|| "?".to_string(), |m| percent(m, 5.0));
    let disk = h
        .disk_free_gb
        .map_or_else(|| "?".to_string(), |d| format!("{d:.0} GB"));
    let _ = writeln!(
        out,
        "{} {memory} · {} {disk}",
        t(lang, "메모리 여유", "Memory free"),
        t(lang, "디스크 여유", "disk free"),
    );
    let _ = write!(out, "{} {}", t(lang, "세션", "Sessions"), h.sessions);
    out
}

/// The body of a job alert: the failures in a row and the last reason.
pub(crate) fn job_detail(failures: i64, error: Option<&str>, lang: Language) -> String {
    let mut out = match lang {
        Language::Korean => format!("{failures}회 연속 실패했어요."),
        Language::English => format!("Failed {failures} times in a row."),
    };
    if let Some(e) = error.filter(|e| !e.trim().is_empty()) {
        let _ = write!(out, "\n{}", plain(&cut(e, 300)));
    }
    out
}

/// The provider by the name OMP reports, with the account's name beside it when there is one.
fn limit_name(l: &Limit) -> String {
    match &l.account {
        Some(account) => format!("{} ({})", plain(&l.provider), plain(account)),
        None => plain(&l.provider),
    }
}

fn limit_line(l: &Limit, lang: Language, label: bool) -> String {
    let mut line = match &l.account {
        Some(account) => format!("**{}** ({})", plain(&l.provider), plain(account)),
        None => format!("**{}**", plain(&l.provider)),
    };
    if label && !l.label.is_empty() {
        let _ = write!(line, " · {}", plain(&l.label));
    }
    match l.percent {
        Some(p) => {
            let _ = write!(line, " {} {}", bar(p), percent(p, 1.0));
        }
        None => line.push_str(" ?"),
    }
    if let Some(r) = l.reset_ms {
        let _ = write!(line, " · {} {}", t(lang, "리셋", "resets"), when(r, 'R'));
    }
    line
}

fn usage_value(limits: Option<&[Limit]>, stale_ms: Option<i64>, lang: Language) -> String {
    let Some(limits) = limits else {
        return t(lang, "사용량 정보 없음", "no usage data").to_string();
    };
    let mut lines = Vec::new();
    if let Some(at) = stale_ms {
        lines.push(format!(
            "⚠️ {} {}",
            t(
                lang,
                "갱신 실패 · 사용량 캐시 기준:",
                "Refresh failed · cached usage as of"
            ),
            when(at, 'f')
        ));
    }
    if limits.is_empty() {
        lines.push(t(lang, "보고된 한도 없음", "no limits reported").to_string());
    }
    lines.extend(
        limits
            .iter()
            .take(USAGE_LINES_SHOWN)
            .map(|l| limit_line(l, lang, false)),
    );
    if limits.len() > USAGE_LINES_SHOWN {
        lines.push(match lang {
            Language::Korean => format!("외 {}개", limits.len() - USAGE_LINES_SHOWN),
            Language::English => format!("{} more", limits.len() - USAGE_LINES_SHOWN),
        });
    }
    lines.join("\n")
}

pub(crate) fn people_value(p: &People, unanswered: Option<i64>, lang: Language) -> String {
    let lead = p.lead.word(lang);
    let name = |m: &str| plain(m.rsplit('/').next().unwrap_or(m));
    let model = p
        .model
        .as_deref()
        .map_or_default(|m| format!(" · {}", name(m)));
    // The configured model leads; the fallback and its cause follow.
    let fallback = p.fallback.as_ref().map_or_default(|f| {
        let cause = if f.limit {
            t(lang, "한도", "limit").to_string()
        } else {
            plain(&cut(crate::host::fallback_cause(&f.reason), FALLBACK_CAUSE))
        };
        let on = t(lang, "대체 중", "on fallback");
        format!(" ({on}: {}, {cause})", name(&f.model))
    });
    // The lanes in the words their threads show.
    let working = ThreadStatus::Working.word(lang);
    let needs = ThreadStatus::NeedsYou.word(lang);
    let unanswered = unanswered.map_or_else(|| "?".to_string(), |n| n.to_string());
    let decisions = p
        .decisions
        .map_or_default(|n| format!(" · {} {n}", t(lang, "결정 대기", "Open decisions")));
    format!(
        "Cataly: {lead}{model}{fallback}\n{}: {working} {} · {needs} {}\n{} {unanswered}{decisions}",
        t(lang, "작업 세션", "Work sessions"),
        p.running,
        p.waiting,
        t(lang, "답 안 한 메시지", "Unanswered messages")
    )
}

fn jobs_value(jobs: usize, issues: &[Issue], lang: Language) -> String {
    if issues.is_empty() {
        return match lang {
            Language::Korean => format!("✅ 모두 정상 ({jobs}개)"),
            Language::English => format!("✅ all fine ({jobs})"),
        };
    }
    let mut lines: Vec<String> = issues
        .iter()
        .take(ISSUES_SHOWN)
        .map(|i| {
            let job = plain(&i.job);
            match (lang, i.needs_ack) {
                (Language::Korean, true) => format!("⏸️ {job}: 확인 필요"),
                (Language::English, true) => format!("⏸️ {job}: needs your ack"),
                (Language::Korean, false) => format!("⚠️ {job}: {}회 연속 실패", i.failures),
                (Language::English, false) => format!("⚠️ {job}: failed {} in a row", i.failures),
            }
        })
        .collect();
    if issues.len() > ISSUES_SHOWN {
        lines.push(match lang {
            Language::Korean => format!("외 {}개", issues.len() - ISSUES_SHOWN),
            Language::English => format!("{} more", issues.len() - ISSUES_SHOWN),
        });
    }
    lines.join("\n")
}

fn recent_value(recent: &[Recent], lang: Language) -> String {
    if recent.is_empty() {
        return format!("-# {}", t(lang, "아직 없음", "nothing yet"));
    }
    recent
        .iter()
        .rev()
        .map(|r| format!("- {} · {}", cut(&line(r, lang), 160), when(r.at_ms, 'R')))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The top of the panel and its accent colour: a small overline with the update time, the state as
/// the headline, then why it is not green and the mute.
fn headline(p: &Panel, lang: Language) -> (u32, String) {
    let (colour, summary) = match p.level() {
        Level::Fine => (GREEN, t(lang, "🟢 모두 정상", "🟢 All fine")),
        Level::Watch => (AMBER, t(lang, "🟡 살펴볼 것이 있어요", "🟡 Worth a look")),
        Level::Act => (RED, t(lang, "🔴 확인이 필요해요", "🔴 Needs you")),
    };
    let mut header = format!(
        "-# {} · 🕒 {} {UPDATED_AT}\n## {summary}",
        t(lang, "Cataly 상황판", "Cataly status"),
        t(lang, "갱신", "updated"),
    );
    let reasons = p.reason_words(lang);
    if !reasons.is_empty() {
        let _ = write!(header, "\n{reasons}");
    }
    if let Some(until) = p.muted_until_ms {
        let _ = write!(
            header,
            "\n🔕 {} {}",
            t(lang, "알림 꺼짐 ·", "Alerts muted until"),
            when(until, 't')
        );
        if lang == Language::Korean {
            header.push_str("까지");
        }
    }
    (colour, header)
}

/// The panel message with [`UPDATED_AT`] for its update time (the messenger fills it in), so equal
/// bodies mean nothing changed.
pub(crate) fn panel(p: &Panel, lang: Language, version: &str) -> Value {
    let (colour, mut header) = headline(p, lang);
    let section = |title: &str, body: String| format!("### {title}\n{body}");
    let mut host = section(t(lang, "🖥️ 서버", "🖥️ Host"), host_value(&p.host, lang));
    let mut people = section(
        t(lang, "👥 Cataly와 작업 세션", "👥 Cataly and work sessions"),
        people_value(&p.people, p.unanswered, lang),
    );
    let mut usage_title = format!("### {}", t(lang, "🔋 사용량", "🔋 Usage"));
    let mut usage = usage_value(p.limits.as_deref(), p.stale_usage_ms, lang);
    let mut jobs = section(
        t(lang, "🛠️ 작업", "🛠️ Jobs"),
        jobs_value(p.jobs, &p.issues, lang),
    );
    let mut recent = section(
        t(lang, "📮 최근", "📮 Recent"),
        recent_value(&p.recent, lang),
    );
    let mut voice = p
        .voice
        .as_ref()
        .map(|v| section(t(lang, "🎙️ 음성", "🎙️ Voice"), plain(&v.text(lang))));
    let mut last = footer(p.pin_refused, lang, version);
    // Each shown worker's line beside its details button; the rest share one.
    let mut work = work::rows(&p.people.work, p.people.work_error.as_deref(), lang);
    let worker_limit = if work.is_empty() { WORKERS_SHOWN } else { 1 };
    let mut workers = worker_rows(&p.people.workers, lang, worker_limit);
    let mut all = vec![
        &mut header,
        &mut host,
        &mut people,
        &mut usage_title,
        &mut usage,
        &mut jobs,
        &mut recent,
        &mut last,
    ];
    all.extend(voice.as_mut());
    all.extend(workers.iter_mut().map(|(text, _)| text));
    all.extend(work.iter_mut().map(|(text, _)| text));
    fit_texts(&mut all, TEXT_TOTAL_MAX - STAMP_GROWTH);
    let mute = if p.muted_until_ms.is_some() {
        button(
            t(lang, "알림 다시 켜기", "Unmute alerts"),
            "🔔",
            MUTE,
            SUCCESS,
        )
    } else {
        let label = match lang {
            Language::Korean => format!("{} 조용히", minutes_words(p.mute_minutes, lang)),
            Language::English => format!("Mute {}", minutes_words(p.mute_minutes, lang)),
        };
        button(&label, "🔕", MUTE, SECONDARY)
    };
    let details = t(lang, "자세히", "Details");
    let mut parts = vec![
        json!({ "type": 12, "items": [{
            "media": { "url": format!("attachment://{}", p.banner) },
            "description": "Cataly",
        }]}),
        text_display(&header),
        separator(),
        text_display(&host),
        separator(),
        text_display(&people),
    ];
    parts.extend(work.into_iter().map(|(text, control)| {
        json!({ "type": 9, "components": [text_display(&text)], "accessory": control })
    }));
    parts.extend(workers.iter().map(|(text, id)| {
        json!({ "type": 9, "components": [text_display(text)],
            "accessory": button(details, "🔎", id, SECONDARY) })
    }));
    parts.extend([
        separator(),
        // The details button beside the usage title; the lines below keep the full width, which
        // a narrow phone needs for a bar and a reset time.
        json!({ "type": 9, "components": [text_display(&usage_title)],
            "accessory": button(details, "📊", USAGE, SECONDARY) }),
        text_display(&usage),
        separator(),
        text_display(&jobs),
        separator(),
        text_display(&recent),
    ]);
    if let Some(v) = &voice {
        parts.extend([separator(), text_display(v)]);
    }
    parts.extend([
        separator(),
        json!({ "type": 1, "components": [
            button(t(lang, "새로고침", "Refresh"), "🔄", REFRESH, PRIMARY),
            mute,
            button(t(lang, "감시 채널", "Watched channels"), "📡", WATCH, SECONDARY),
            button(t(lang, "모델", "Models"), "🎛️", models::OPEN, SECONDARY),
        ]}),
        text_display(&last),
    ]);
    json!({
        "flags": COMPONENTS_V2,
        "components": [{ "type": 17, "accent_color": colour, "components": parts }],
    })
}

/// Button styles.
const PRIMARY: u8 = 1;
const SECONDARY: u8 = 2;
const SUCCESS: u8 = 3;

fn text_display(content: &str) -> Value {
    json!({ "type": 10, "content": content })
}

/// A thin divider with small padding between the panel's parts.
fn separator() -> Value {
    json!({ "type": 14, "divider": true, "spacing": 1 })
}

fn button(label: &str, emoji: &str, id: &str, style: u8) -> Value {
    json!({ "type": 2, "style": style, "label": cut(label, 80), "emoji": { "name": emoji }, "custom_id": id })
}

/// Keeps text displays within Discord's total: the longest shortened until all fit in `max`.
fn fit_texts(texts: &mut [&mut String], max: usize) {
    loop {
        let total: usize = texts.iter().map(|s| s.chars().count()).sum();
        if total <= max {
            return;
        }
        let Some(longest) = texts.iter_mut().max_by_key(|s| s.chars().count()) else {
            return;
        };
        let len = longest.chars().count();
        if len <= 1 {
            return;
        }
        **longest = cut(longest, len.saturating_sub(total - max).max(1));
    }
}

/// `1시간`, `30분`, `1h30m` style words for a length in minutes.
pub(crate) fn minutes_words(minutes: u64, lang: Language) -> String {
    let (h, m) = (minutes / 60, minutes % 60);
    match (lang, h, m) {
        (Language::Korean, 0, m) => format!("{m}분"),
        (Language::Korean, h, 0) => format!("{h}시간"),
        (Language::Korean, h, m) => format!("{h}시간 {m}분"),
        (Language::English, 0, m) => format!("{m} min"),
        (Language::English, 1, 0) => "1 hour".into(),
        (Language::English, h, 0) => format!("{h} hours"),
        (Language::English, h, m) => format!("{h}h{m}m"),
    }
}

/// Keeps an embed within Discord's limits: each part cut to its own limit, then the longest field
/// values shortened until the whole fits.
pub(crate) fn fit(mut embed: Value) -> Value {
    if let Some(title) = text_of(&embed, "title") {
        set(&mut embed, "title", json!(cut(&title, TITLE_MAX)));
    }
    loop {
        let total = embed_size(&embed);
        if total <= EMBED_TOTAL_MAX {
            return embed;
        }
        let Some(fields) = embed.get_mut("fields").and_then(Value::as_array_mut) else {
            let d = text_of(&embed, "description").unwrap_or_default();
            let keep = d.chars().count().saturating_sub(total - EMBED_TOTAL_MAX);
            set(&mut embed, "description", json!(cut(&d, keep)));
            return embed;
        };
        let Some(longest) = fields
            .iter_mut()
            .max_by_key(|f| text_of(f, "value").map_or(0, |v| v.chars().count()))
        else {
            return embed;
        };
        let value = text_of(longest, "value").unwrap_or_default();
        let len = value.chars().count();
        let keep = len.saturating_sub(total - EMBED_TOTAL_MAX).max(1);
        set(longest, "value", json!(cut(&value, keep)));
        if keep == 1 && len <= 1 {
            return embed;
        }
    }
}

fn text_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

pub(crate) fn set(v: &mut Value, key: &str, value: Value) {
    if let Some(map) = v.as_object_mut() {
        map.insert(key.to_string(), value);
    }
}

/// Characters Discord counts toward an embed's 6000.
pub(crate) fn embed_size(embed: &Value) -> usize {
    let len = |v: Option<&Value>| v.and_then(Value::as_str).map_or(0, |s| s.chars().count());
    let mut total = len(embed.get("title"))
        + len(embed.get("description"))
        + len(embed.pointer("/footer/text"));
    let fields = embed.get("fields").and_then(Value::as_array);
    for f in fields.into_iter().flatten() {
        total += len(f.get("name")) + len(f.get("value"));
    }
    total
}

/// The usage table for the usage button: every limit with its bar, reset and hold.
pub(crate) fn usage_table(
    limits: Option<&[Limit]>,
    fetched_ms: Option<i64>,
    lang: Language,
) -> Value {
    let mut text = match limits {
        None => t(lang, "사용량 정보가 아직 없어요.", "No usage data yet.").to_string(),
        Some([]) => t(lang, "보고된 한도가 없어요.", "No limits reported.").to_string(),
        Some(list) => list
            .iter()
            .map(|l| limit_line(l, lang, true))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let mut head = format!("## {}", t(lang, "📊 사용량 자세히", "📊 Usage details"));
    if let Some(at) = fetched_ms {
        let _ = write!(
            head,
            "\n-# {} {}",
            t(lang, "읽은 시각", "Read"),
            when(at, 'R')
        );
    }
    fit_texts(&mut [&mut head, &mut text], TEXT_TOTAL_MAX);
    json!({ "type": 4, "data": {
        "flags": EPHEMERAL | COMPONENTS_V2,
        "allowed_mentions": { "parse": [] },
        "components": [{ "type": 17, "accent_color": GREY, "components": [
            text_display(&head),
            separator(),
            text_display(&text),
        ]}],
    }})
}

/// A worker's details for its button, from what the hub knows of it (its last `hello`, `status`
/// and check, its record and its lanes); `checking` when the press started a check, whose result
/// the panel shows. Ephemeral, as the usage table is.
pub(crate) fn worker_details(w: &WorkerLine, lang: Language, checking: bool) -> Value {
    use crate::worker::link::Outcome;
    let v = &w.view;
    let known =
        |value: Option<&str>| value.map_or_else(|| t(lang, "모름", "unknown").to_string(), plain);
    let mut head = format!("## 🛰️ {}", plain(&v.display));
    if v.display != v.name {
        let _ = write!(head, " ({})", plain(&v.name));
    }
    let mut lines = vec![format!(
        "{} {}",
        t(lang, "상태:", "State:"),
        worker_state(w, lang)
    )];
    if let Some(reason) = &v.reason {
        lines.push(format!("-# {}", cut(&plain(reason), 300)));
    }
    lines.push(format!("Cataly: {}", known(v.version.as_deref())));
    match v.update.as_ref().map(|u| (&u.outcome, u.at_ms)) {
        Some((Outcome::Pending { to, .. }, _)) => lines.push(match lang {
            Language::Korean => format!("⏳ {} 설치됨, 쉴 때 적용돼요", plain(to)),
            Language::English => format!("⏳ installed {}, applies when idle", plain(to)),
        }),
        Some((outcome, at)) => lines.push(format!(
            "{} {} · {}",
            t(lang, "최근 업데이트:", "Last update:"),
            cut(&plain(&outcome.text(lang)), 300),
            when(at, 'R')
        )),
        None => {}
    }
    let number = |n: Option<u64>| n.map_or_else(|| "?".to_string(), |n| n.to_string());
    let (worker, bridge) = (number(v.protocol.map(u64::from)), number(v.bridge));
    lines.push(match lang {
        Language::Korean => format!("프로토콜: 워커 {worker} · 브리지 {bridge}"),
        Language::English => format!("Protocols: worker {worker} · bridge {bridge}"),
    });
    lines.push(match (&v.os, &v.arch) {
        (Some(os), Some(arch)) => format!("OS: {} {}", plain(os), plain(arch)),
        _ => format!("OS: {}", known(None)),
    });
    lines.push(format!("OMP: {}", known(v.omp.as_deref())));
    let mut count = match lang {
        Language::Korean => format!("작업 세션: {}/{}", w.lanes, v.lanes_max),
        Language::English => format!("Work sessions: {}/{}", w.lanes, v.lanes_max),
    };
    if w.lost > 0 {
        let _ = match lang {
            Language::Korean => write!(count, " (다시 연결을 기다리는 작업 세션 {})", w.lost),
            Language::English => write!(count, " ({} waiting for it to reconnect)", w.lost),
        };
    }
    lines.push(count);
    worker_times(v, lang, &mut lines);
    let tailscale = if v.tailscale {
        t(lang, "사용", "on")
    } else {
        t(lang, "안 씀", "off")
    };
    lines.push(match lang {
        Language::Korean => format!("저장소 {}개 · Tailscale {tailscale}", v.repos.len()),
        Language::English => format!("Repositories: {} · Tailscale {tailscale}", v.repos.len()),
    });
    if checking {
        lines.push(
            t(
                lang,
                "🔄 지금 확인하고 있어요. 끝나면 상황판에 반영돼요.",
                "🔄 Checking it now; the panel shows the result.",
            )
            .to_string(),
        );
    }
    let mut text = lines.join("\n");
    fit_texts(&mut [&mut head, &mut text], TEXT_TOTAL_MAX);
    json!({ "type": 4, "data": {
        "flags": EPHEMERAL | COMPONENTS_V2,
        "allowed_mentions": { "parse": [] },
        "components": [{ "type": 17, "accent_color": GREY, "components": [
            text_display(&head),
            separator(),
            text_display(&text),
        ]}],
    }})
}

/// A worker's load, memory and disk from its last `status`, and when the hub last reached and
/// checked it, as lines of its details.
fn worker_times(v: &crate::worker::link::View, lang: Language, lines: &mut Vec<String>) {
    if let Some(r) = &v.resources {
        lines.push(format!(
            "{} · {}",
            resources_text(r, lang, true),
            when(r.at_ms, 'R')
        ));
    }
    let never = || t(lang, "없음", "never").to_string();
    lines.push(format!(
        "{} {}",
        t(lang, "마지막 연결:", "Last seen:"),
        v.seen_ms.map_or_else(never, |at| when(at, 'R'))
    ));
    lines.push(format!(
        "{} {}",
        t(lang, "마지막 확인:", "Last checked:"),
        v.checked_ms.map_or_else(never, |at| when(at, 'R'))
    ));
}

/// The select of the workers the panel only counts, for their details; ephemeral. Discord shows
/// 25 at most; `cataly status workers` shows every worker.
pub(crate) fn worker_picker(rest: &[WorkerLine], lang: Language) -> Value {
    let options: Vec<Value> = rest
        .iter()
        .take(PICKER_MAX)
        .map(|w| {
            let mut about = worker_state(w, lang).to_string();
            if let Some(v) = &w.view.version {
                let _ = write!(about, " · Cataly {v}");
            }
            json!({
                "label": cut(&w.view.display, 100),
                "value": w.view.name,
                "description": cut(&about, 100),
            })
        })
        .collect();
    let mut text = t(
        lang,
        "🛰️ 자세히 볼 워커를 고르세요.",
        "🛰️ Choose a worker to see.",
    )
    .to_string();
    let left = rest.len().saturating_sub(PICKER_MAX);
    if left > 0 {
        let _ = match lang {
            Language::Korean => write!(
                text,
                " 목록에 없는 {left}대는 `cataly status workers`로 볼 수 있어요."
            ),
            Language::English => write!(text, " `cataly status workers` shows the other {left}."),
        };
    }
    json!({ "type": 4, "data": {
        "content": text,
        "flags": EPHEMERAL,
        "allowed_mentions": { "parse": [] },
        "components": [{ "type": 1, "components": [{
            "type": 3,
            "custom_id": WORKER_PICK,
            "options": options,
            "min_values": 1,
            "max_values": 1,
        }]}],
    }})
}

/// An ephemeral answer to a button press.
pub(crate) fn private(text: &str) -> Value {
    json!({ "type": 4, "data": { "content": cut(text, 2000), "flags": 64, "allowed_mentions": { "parse": [] } } })
}

/// The owner's picker of watched channels: Discord's channel select (text and forum channels)
/// with the first 25 watched channels chosen, ephemeral.
pub(crate) fn watch_picker(watched: &[crate::relay::discord::Snowflake], lang: Language) -> Value {
    let defaults: Vec<Value> = watched
        .iter()
        .take(PICKER_MAX)
        .map(|c| json!({ "id": c.to_string(), "type": "channel" }))
        .collect();
    let rest = watched.len().saturating_sub(PICKER_MAX);
    let mut text = t(
        lang,
        "📡 Cataly가 지켜볼 채널을 고르세요.",
        "📡 Choose the channels Cataly watches.",
    )
    .to_string();
    if rest > 0 {
        let _ = match lang {
            Language::Korean => write!(
                text,
                " 목록에 다 담기지 않는 {rest}개 채널은 그대로 지켜봐요."
            ),
            Language::English => write!(
                text,
                " The other {rest} watched channels do not fit in the list and stay watched."
            ),
        };
    }
    json!({ "type": 4, "data": {
        "content": text,
        "flags": 64,
        "allowed_mentions": { "parse": [] },
        "components": [{ "type": 1, "components": [{
            "type": 8,
            "custom_id": WATCHED,
            "channel_types": [0, 15],
            "min_values": 1,
            "max_values": PICKER_MAX,
            "default_values": defaults,
        }]}],
    }})
}

/// The picker's answer once the list is applied: the watched channels as mentions, in place of
/// the picker. `kept` channels the picker could not show stay watched.
pub(crate) fn watching(
    channels: &[crate::relay::discord::Snowflake],
    kept: usize,
    lang: Language,
) -> Value {
    let mentions: Vec<String> = channels
        .iter()
        .take(PICKER_MAX)
        .map(|c| format!("<#{c}>"))
        .collect();
    let mut text = format!(
        "{} {}",
        t(lang, "📡 지켜보는 채널:", "📡 Watching:"),
        mentions.join(" ")
    );
    let more = channels.len().saturating_sub(PICKER_MAX);
    if more > 0 {
        let _ = match lang {
            Language::Korean => write!(text, " 외 {more}개"),
            Language::English => write!(text, " and {more} more"),
        };
    }
    if kept > 0 {
        let _ = match lang {
            Language::Korean => write!(text, " (목록에 없던 {kept}개 채널은 그대로 둬요)"),
            Language::English => {
                write!(text, " ({kept} channels the list could not show are kept)")
            }
        };
    }
    replace(&text)
}

/// The picker's answer when nothing changed.
pub(crate) fn watch_failed(why: &str, lang: Language) -> Value {
    let head = t(
        lang,
        "⚠️ 감시 채널을 바꾸지 못했어요. 지금 설정을 그대로 써요:",
        "⚠️ The watched channels were not changed; the running config stays:",
    );
    replace(&format!("{head} {why}"))
}

/// Replaces the ephemeral message a component sits on with one line and no components.
fn replace(text: &str) -> Value {
    json!({ "type": 7, "data": { "content": cut(text, 2000), "components": [], "allowed_mentions": { "parse": [] } } })
}

/// An open alert: a small embed with the thumbnail.
pub(crate) fn alert(
    title: &str,
    detail: &str,
    opened_ms: i64,
    level: Level,
    lang: Language,
    thumbnail: &str,
) -> Value {
    let colour = if level == Level::Act { RED } else { AMBER };
    let embed = json!({
        "title": cut(title, TITLE_MAX),
        "description": cut(detail, DESCRIPTION_MAX),
        "color": colour,
        "thumbnail": { "url": format!("attachment://{thumbnail}") },
        "fields": [{ "name": t(lang, "시작", "Since"), "value": format!("{} ({})", when(opened_ms, 't'), when(opened_ms, 'R')), "inline": true }],
    });
    json!({ "embeds": [fit(embed)] })
}

/// The same alert, resolved: edited in place instead of a new post.
pub(crate) fn resolved(
    title: &str,
    detail: &str,
    opened_ms: i64,
    resolved_ms: i64,
    lang: Language,
    thumbnail: &str,
) -> Value {
    let embed = json!({
        "title": cut(&format!("✅ {} · {title}", t(lang, "해결됨", "Resolved")), TITLE_MAX),
        "description": cut(detail, DESCRIPTION_MAX),
        "color": GREEN,
        "thumbnail": { "url": format!("attachment://{thumbnail}") },
        "fields": [
            { "name": t(lang, "시작", "Since"), "value": when(opened_ms, 't'), "inline": true },
            { "name": t(lang, "해결", "Resolved"), "value": format!("{} ({})", when(resolved_ms, 't'), when(resolved_ms, 'R')), "inline": true },
        ],
    });
    json!({ "embeds": [fit(embed)] })
}

fn get(r: &Recent, name: &str) -> String {
    plain(&field(r.fields.as_deref(), name).unwrap_or_default())
}

/// A quota event's provider, with its account's name beside it when the provider has several
/// (`account_name` is empty otherwise, and absent from events before it).
fn quota_provider(r: &Recent) -> String {
    let (provider, name) = (get(r, "provider"), get(r, "account_name"));
    if name.is_empty() {
        provider
    } else {
        format!("{provider} ({name})")
    }
}

/// The short line of an event: the alert title for alert kinds, a few words for the rest, the
/// event's own text for kinds without words here.
#[allow(clippy::too_many_lines)]
pub(crate) fn line(r: &Recent, lang: Language) -> String {
    let job = plain(&r.job);
    let ko = lang == Language::Korean;
    let pick = |k: String, e: String| if ko { k } else { e };
    match r.kind.as_str() {
        "host.low" => {
            let low = Low::parse(&field(r.fields.as_deref(), "cause").unwrap_or_default());
            match (low.disk, low.memory) {
                (true, false) => t(lang, "💾 디스크 여유가 부족해요", "💾 Disk space low").into(),
                (false, true) => t(lang, "🧠 메모리 여유가 부족해요", "🧠 Memory low").into(),
                _ => pick(
                    format!("⚠️ 서버 여유가 부족해요: {}", low_labels(low, lang)),
                    format!("⚠️ Host low: {}", low_labels(low, lang)),
                ),
            }
        }
        "host.cleared" => t(lang, "✅ 서버 여유 돌아옴", "✅ Host has room again").into(),
        "quota.level" => {
            let (p, pc) = (quota_provider(r), get(r, "percent"));
            pick(
                format!("🔋 {p} 사용량 {pc}%"),
                format!("🔋 {p} usage at {pc}%"),
            )
        }
        "quota.pace" => {
            let (p, pc, left) = (quota_provider(r), get(r, "percent"), get(r, "runs_out_in"));
            pick(
                format!("🔋 {p} 사용량 {pc}%, 이 속도면 {left} 뒤 소진"),
                format!("🔋 {p} usage at {pc}%, runs out in {left} at this rate"),
            )
        }
        "quota.login_expired" => {
            let p = quota_provider(r);
            pick(
                format!("🔑 {p} 로그인이 만료됐어요. `omp login`으로 다시 로그인해 주세요"),
                format!("🔑 {p} login expired. Sign in again with `omp login`"),
            )
        }
        "quota.recovered" => {
            let (p, pc) = (quota_provider(r), get(r, "percent"));
            pick(
                format!("🔋 {p} 사용량 {pc}%로 내려감"),
                format!("🔋 {p} usage back to {pc}%"),
            )
        }
        "job.failed" => pick(
            format!("🛠️ 작업 실패: {job}"),
            format!("🛠️ Job failing: {job}"),
        ),
        "job.recovered" => pick(
            format!("✅ 작업 복구: {job}"),
            format!("✅ Job works again: {job}"),
        ),
        "run.broken" => pick(
            format!("⏸️ {job}: 실행이 끊겨 보류됨"),
            format!("⏸️ {job}: run broken off, on hold"),
        ),
        "probe.error" => pick(
            format!("⚠️ {job}: 확인 오류"),
            format!("⚠️ {job}: probe error"),
        ),
        "probe.recovered" => pick(
            format!("✅ {job}: 확인 정상"),
            format!("✅ {job}: probe works again"),
        ),
        "backup.refused" => {
            let rule = get(r, "rule");
            pick(
                format!("🗄️ 백업 거부됨 ({rule})"),
                format!("🗄️ Backup refused ({rule})"),
            )
        }
        "backup.clean" => t(lang, "✅ 백업 정상", "✅ Backup clean again").into(),
        "backup.push_failed" => t(lang, "🗄️ 백업 푸시 실패", "🗄️ Backup push failed").into(),
        "health.problem" => {
            let c = get(r, "check");
            pick(format!("🩺 점검 문제: {c}"), format!("🩺 Health: {c}"))
        }
        "health.cleared" => {
            let c = get(r, "check");
            pick(format!("✅ 점검 정상: {c}"), format!("✅ Health fine: {c}"))
        }
        "github.pr" => {
            let (repo, n) = (get(r, "repo"), get(r, "number"));
            pick(
                format!("🐙 새 PR {repo}#{n}"),
                format!("🐙 New PR {repo}#{n}"),
            )
        }
        "github.notification" => {
            let (repo, reason) = (get(r, "repo"), get(r, "reason"));
            pick(
                format!("🔔 GitHub {repo}: {reason}"),
                format!("🔔 GitHub {repo}: {reason}"),
            )
        }
        "pr.feedback" => {
            let (pr, who) = (get(r, "pr"), get(r, "author"));
            pick(
                format!("💬 {pr}: {who}의 피드백"),
                format!("💬 {pr}: feedback from {who}"),
            )
        }
        "pr.check_failed" => {
            let (pr, check) = (get(r, "pr"), get(r, "check"));
            pick(
                format!("❌ {pr}: 체크 {check} 실패"),
                format!("❌ {pr}: check {check} failed"),
            )
        }
        "pr.merged" => {
            let pr = get(r, "pr");
            pick(format!("🟣 {pr} 병합됨"), format!("🟣 {pr} merged"))
        }
        "pr.closed" => {
            let pr = get(r, "pr");
            pick(format!("⚪ {pr} 닫힘"), format!("⚪ {pr} closed"))
        }
        "items.new" => pick(
            format!("📬 새 소식 · {job}"),
            format!("📬 New item · {job}"),
        ),
        _ => plain(&r.text),
    }
}

/// The body under an alert's title, from the event's fields.
pub(crate) fn detail(r: &Recent, lang: Language) -> String {
    let ko = lang == Language::Korean;
    match r.kind.as_str() {
        "backup.refused" => {
            let (rule, files) = (get(r, "rule"), get(r, "files"));
            if ko {
                format!("아무것도 커밋하지 않았어요.\n규칙: {rule}\n파일: {files}")
            } else {
                format!("Nothing was committed.\nRule: {rule}\nFiles: {files}")
            }
        }
        "github.pr" => {
            let (title, author, url) = (get(r, "title"), get(r, "author"), get(r, "url"));
            format!("{title}\n{author} · {url}")
        }
        "github.notification" => {
            let (title, kind) = (get(r, "title"), get(r, "kind"));
            format!("{kind}: {title}")
        }
        "pr.feedback" => {
            let (what, excerpt, url) = (get(r, "what"), get(r, "excerpt"), get(r, "url"));
            format!("{what}: {excerpt}\n{url}")
        }
        "pr.check_failed" => {
            let (conclusion, head) = (get(r, "conclusion"), get(r, "head"));
            format!("{conclusion} · {head}")
        }
        "pr.merged" => get(r, "commit"),
        "items.new" => get(r, "title"),
        "host.low" => get(r, "detail"),
        _ => String::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> Panel {
        Panel {
            banner: BANNER.into(),
            host: Host {
                load: Some(38.0),
                cpu_busy_percent: None,
                memory_free: Some(62.0),
                disk_free_gb: Some(210.4),
                sessions: 3,
            },
            limits: Some(vec![
                Limit {
                    provider: "anthropic".into(),
                    account: None,
                    label: "5h".into(),
                    percent: Some(64.0),
                    reset_ms: Some(1_800_000_000_000),
                },
                Limit {
                    provider: "openai-codex".into(),
                    account: None,
                    label: "weekly".into(),
                    percent: Some(97.0),
                    reset_ms: None,
                },
            ]),
            stale_usage_ms: None,
            people: People {
                lead: LeadState::Working,
                model: Some("anthropic/claude-opus-5-5".into()),
                fallback: None,
                running: 2,
                waiting: 1,
                models: vec![
                    "anthropic/claude-opus-5-5".into(),
                    "openai-codex/gpt-5.5".into(),
                    "anthropic/claude-sonnet-5".into(),
                ],
                workers: Vec::new(),
                work: Vec::new(),
                work_error: None,
                decisions: None,
            },
            unanswered: Some(2),
            voice: None,
            jobs: 5,
            issues: Vec::new(),
            recent: vec![Recent {
                at_ms: 1_700_000_000_000,
                kind: "github.pr".into(),
                job: "watch".into(),
                fields: Some(r#"{"repo":"me/app","number":"12"}"#.into()),
                text: "new PR me/app#12".into(),
            }],
            muted_until_ms: None,
            mute_minutes: 60,
            pin_refused: false,
        }
    }

    /// A worker as the hub knows it, with `lanes` open lanes, `lost` of them lost.
    pub(crate) fn worker(
        name: &str,
        state: crate::worker::link::State,
        lanes: usize,
        lost: usize,
    ) -> WorkerLine {
        WorkerLine {
            view: crate::worker::link::View {
                name: name.into(),
                display: name.into(),
                destination: "dev@box".into(),
                port: 22,
                state,
                reason: None,
                version: Some("0.2.9".into()),
                protocol: Some(2),
                bridge: Some(1),
                os: Some("linux".into()),
                arch: Some("x86_64".into()),
                omp: Some("omp/19.1.1".into()),
                lanes: 0,
                lanes_max: 2,
                seen_ms: Some(1_795_660_000_000),
                repos: vec!["github.com/vntrevx/cataly".into()],
                tailscale: false,
                update: None,
                checked_ms: None,
                resources: None,
            },
            lanes,
            lost,
        }
    }

    /// The worker sections of a panel: each line and its details button.
    fn worker_sections(body: &Value) -> Vec<(String, String)> {
        components(body)
            .into_iter()
            .filter(|c| c["type"] == 9 && c["accessory"]["custom_id"] != USAGE)
            .map(|c| {
                (
                    c["components"][0]["content"].as_str().unwrap().to_string(),
                    c["accessory"]["custom_id"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// Each shown worker has its line (name, state, Cataly version, lanes) beside its own details
    /// button; past four, one line counts the rest beside one button.
    #[test]
    fn workers_show_their_state_version_and_lanes() {
        use crate::worker::link::State;
        let mut p = sample();
        assert_eq!(worker_sections(&panel(&p, Language::Korean, "x")), []);
        p.people.workers = vec![
            worker("linux-box", State::Online, 1, 0),
            worker("mac-mini", State::Idle, 0, 0),
            worker("old-box", State::Refused, 1, 1),
            worker("laptop", State::Offline, 2, 1),
        ];
        p.people.workers[1].view.version = None;
        let line = |text: &str, id: &str| (text.to_string(), format!("ops:worker:{id}"));
        assert_eq!(
            worker_sections(&panel(&p, Language::Korean, "x")),
            [
                line(
                    "🛰️ linux-box 🟢 연결됨 · Cataly 0.2.9 · 작업 세션 1/2",
                    "linux-box"
                ),
                line("🛰️ mac-mini ⚪ 쉬는 중 · 작업 세션 0/2", "mac-mini"),
                line(
                    "🛰️ old-box ⛔ 연결 거부 · Cataly 0.2.9 · 작업 세션 1/2",
                    "old-box"
                ),
                line(
                    "🛰️ laptop 🟡 다시 연결 중 · Cataly 0.2.9 · 작업 세션 2/2",
                    "laptop"
                ),
            ]
        );
        let en = worker_sections(&panel(&p, Language::English, "x"));
        assert_eq!(
            en[3].0,
            "🛰️ laptop 🟡 reconnecting · Cataly 0.2.9 · work sessions 2/2"
        );
        // The button names the worker by its config name, whatever its display name.
        p.people.workers[0].view.display = "Linux Box".into();
        let ko = worker_sections(&panel(&p, Language::Korean, "x"));
        assert_eq!(
            ko[0],
            line(
                "🛰️ Linux Box 🟢 연결됨 · Cataly 0.2.9 · 작업 세션 1/2",
                "linux-box"
            )
        );
        p.people.workers = (0..6)
            .map(|i| worker(&format!("w{i}"), State::Offline, 0, 0))
            .collect();
        let ko = worker_sections(&panel(&p, Language::Korean, "x"));
        assert_eq!(ko.len(), 5);
        assert_eq!(ko[3].1, "ops:worker:w3");
        assert_eq!(ko[4], ("🛰️ 외 2대".to_string(), WORKERS.to_string()));
        let en = worker_sections(&panel(&p, Language::English, "x"));
        assert_eq!(en[4].0, "🛰️ 2 more workers");
        // When it was last seen moves on its own; it never makes the panel change.
        let mut seen = p.clone();
        seen.people.workers[0].view.seen_ms = Some(1);
        assert_eq!(seen.steady(), p.steady());
    }

    /// An idle worker whose check answered is reachable, with its load, memory and disk rounded as
    /// the host's own; an offline one shows no figures. The figures and the check time move on
    /// their own; the first check, which names the worker reachable, is a change.
    #[test]
    fn checked_workers_show_reachable_with_their_figures() {
        use crate::worker::link::{Resources, State};
        let mut p = sample();
        let figures = Resources {
            load: Some(13),
            cpu_busy_percent: None,
            memory_free: Some(61),
            disk_free_gb: Some(120),
            at_ms: 1_795_660_200_000,
        };
        let mut idle = worker("cue", State::Idle, 0, 0);
        idle.view.checked_ms = Some(1_795_660_200_000);
        idle.view.resources = Some(figures);
        let mut gone = worker("gone", State::Offline, 0, 0);
        gone.view.checked_ms = Some(1_795_660_200_000);
        gone.view.resources = Some(figures);
        let never = worker("new", State::Idle, 0, 0);
        p.people.workers = vec![idle, gone, never];
        let lines = |lang| {
            worker_sections(&panel(&p, lang, "x"))
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines(Language::Korean),
            [
                "🛰️ cue ⚪ 쉬는 중 (연결 가능) · Cataly 0.2.9 · 작업 세션 0/2 · 부하 15% · 메모리 여유 60% \
                 · 디스크 여유 120 GB",
                "🛰️ gone 🔴 연결 끊김 · Cataly 0.2.9 · 작업 세션 0/2",
                "🛰️ new ⚪ 쉬는 중 · Cataly 0.2.9 · 작업 세션 0/2",
            ]
        );
        assert_eq!(
            lines(Language::English)[0],
            "🛰️ cue ⚪ idle (reachable) · Cataly 0.2.9 · work sessions 0/2 · load 15% · memory free 60% · \
             disk free 120 GB"
        );
        let mut later = p.clone();
        let w = &mut later.people.workers[0].view;
        w.checked_ms = Some(1_795_660_800_000);
        w.resources = Some(Resources {
            load: Some(80),
            cpu_busy_percent: None,
            memory_free: Some(30),
            disk_free_gb: Some(90),
            at_ms: 1_795_660_800_000,
        });
        assert_eq!(later.steady(), p.steady());
        let mut first = p.clone();
        first.people.workers[2].view.checked_ms = Some(1);
        assert_ne!(first.steady(), p.steady());
    }

    #[test]
    fn cpu_busy_is_distinct_from_load_on_the_host_and_worker() {
        use crate::worker::link::{Resources, State};
        let mut p = sample();
        p.host.load = None;
        p.host.cpu_busy_percent = Some(48.0);
        let mut w = worker("windows-box", State::Online, 0, 0);
        w.view.os = Some("windows".into());
        w.view.resources = Some(Resources::of(&json!({"cpu_busy_percent": 73.0}), 7));
        p.people.workers.push(w);
        for (lang, label) in [
            (Language::English, "CPU busy"),
            (Language::Korean, "CPU 사용률"),
        ] {
            let body = panel(&p, lang, "x");
            let host = texts(&body);
            assert!(
                host.contains(&format!("{label} {} 50%", bar(48.0))),
                "{host}"
            );
            let worker = &worker_sections(&body)[0].0;
            assert!(worker.contains(&format!("{label} 75%")), "{worker}");
            let details = texts(&worker_details(&p.people.workers[0], lang, false)["data"]);
            assert!(
                details.contains(&format!("{label}: {} 75%", bar(73.0))),
                "{details}"
            );
        }
        let before = p.steady();
        p.host.cpu_busy_percent = Some(100.0);
        p.people.workers[0].view.resources =
            Some(Resources::of(&json!({"cpu_busy_percent": 0}), 8));
        assert_eq!(p.steady(), before);
    }

    /// The details name each fact the hub knows of the worker, and an installed update that waits
    /// for it to be idle, in the owner's language.
    #[test]
    fn worker_details_name_every_fact() {
        use crate::worker::link::{Outcome, State, Update};
        let mut w = worker("linux-box", State::Offline, 2, 1);
        w.view.display = "Linux Box".into();
        w.view.reason = Some("unreachable: ssh: connect to host box".into());
        w.view.tailscale = true;
        w.view.update = Some(Update {
            at_ms: 1_795_660_100_000,
            outcome: Outcome::Updated {
                from: "0.2.8".into(),
                to: "0.2.9".into(),
            },
        });
        let body = worker_details(&w, Language::Korean, false);
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], EPHEMERAL | COMPONENTS_V2);
        assert_eq!(
            texts(&body["data"]),
            "## 🛰️ Linux Box (linux-box)\n\
             상태: 🟡 다시 연결 중\n\
             -# unreachable: ssh: connect to host box\n\
             Cataly: 0.2.9\n\
             최근 업데이트: 업데이트됨 0.2.8 → 0.2.9 · <t:1795660100:R>\n\
             프로토콜: 워커 2 · 브리지 1\n\
             OS: linux x86\\_64\n\
             OMP: omp/19.1.1\n\
             작업 세션: 2/2 (다시 연결을 기다리는 작업 세션 1)\n\
             마지막 연결: <t:1795660000:R>\n\
             마지막 확인: 없음\n\
             저장소 1개 · Tailscale 사용"
        );
        w.view.update = Some(Update {
            at_ms: 1,
            outcome: Outcome::Pending {
                from: "0.2.9".into(),
                to: "0.3.0".into(),
            },
        });
        let mut fresh = worker("box", State::Online, 0, 0);
        fresh.view.update.clone_from(&w.view.update);
        fresh.view.version = None;
        fresh.view.seen_ms = None;
        assert_eq!(
            texts(&worker_details(&fresh, Language::English, false)["data"]),
            "## 🛰️ box\n\
             State: 🟢 online\n\
             Cataly: unknown\n\
             ⏳ installed 0.3.0, applies when idle\n\
             Protocols: worker 2 · bridge 1\n\
             OS: linux x86\\_64\n\
             OMP: omp/19.1.1\n\
             Work sessions: 0/2\n\
             Last seen: never\n\
             Last checked: never\n\
             Repositories: 1 · Tailscale off"
        );
        let ko = texts(&worker_details(&w, Language::Korean, false)["data"]);
        assert!(ko.contains("\n⏳ 0.3.0 설치됨, 쉴 때 적용돼요\n"), "{ko}");
        assert!(!ko.contains("최근 업데이트"), "{ko}");
    }

    /// A checked worker's details show its figures with the load bar and when they were read, when
    /// it was last checked, and that the press started a new check.
    #[test]
    fn worker_details_show_the_last_check_and_a_new_one() {
        use crate::worker::link::{Resources, State};
        let mut w = worker("cue", State::Idle, 0, 0);
        w.view.checked_ms = Some(1_795_660_200_000);
        w.view.resources = Some(Resources {
            load: Some(13),
            cpu_busy_percent: None,
            memory_free: Some(61),
            disk_free_gb: None,
            at_ms: 1_795_660_200_000,
        });
        let ko = texts(&worker_details(&w, Language::Korean, true)["data"]);
        assert!(ko.contains("\n상태: ⚪ 쉬는 중 (연결 가능)\n"), "{ko}");
        assert!(
            ko.contains(
                "\n작업 세션: 0/2\n\
                 부하: `▰▱▱▱▱▱▱▱` 15% · 메모리 여유 60% · 디스크 여유 ? · <t:1795660200:R>\n\
                 마지막 연결: <t:1795660000:R>\n\
                 마지막 확인: <t:1795660200:R>\n"
            ),
            "{ko}"
        );
        assert!(
            ko.ends_with("\n🔄 지금 확인하고 있어요. 끝나면 상황판에 반영돼요."),
            "{ko}"
        );
        let en = texts(&worker_details(&w, Language::English, false)["data"]);
        assert!(
            en.contains("\nLoad: `▰▱▱▱▱▱▱▱` 15% · memory free 60% · disk free ? · "),
            "{en}"
        );
        assert!(!en.contains("🔄"), "{en}");
    }

    /// The workers the panel only counts are chosen from one select: 25 at most, the rest named.
    #[test]
    fn the_worker_select_lists_the_rest() {
        use crate::worker::link::State;
        let rest: Vec<WorkerLine> = (0..3)
            .map(|i| worker(&format!("w{i}"), State::Idle, 0, 0))
            .collect();
        let body = worker_picker(&rest, Language::Korean);
        assert_eq!(body["data"]["flags"], EPHEMERAL);
        let select = &body["data"]["components"][0]["components"][0];
        assert_eq!(select["type"], 3);
        assert_eq!(select["custom_id"], WORKER_PICK);
        assert_eq!(
            select["options"][1],
            json!({"label": "w1", "value": "w1", "description": "⚪ 쉬는 중 · Cataly 0.2.9"})
        );
        let many: Vec<WorkerLine> = (0..30)
            .map(|i| worker(&format!("w{i}"), State::Idle, 0, 0))
            .collect();
        let body = worker_picker(&many, Language::English);
        let options = body["data"]["components"][0]["components"][0]["options"]
            .as_array()
            .unwrap();
        assert_eq!(options.len(), PICKER_MAX);
        assert!(
            body["data"]["content"]
                .as_str()
                .unwrap()
                .ends_with("`cataly status workers` shows the other 5.")
        );
    }

    /// The panel's container: its accent colour and parts.
    fn container(body: &Value) -> &Value {
        &body["components"][0]
    }

    /// Every component of a message, at every depth, in order.
    fn components(v: &Value) -> Vec<&Value> {
        let mut out = Vec::new();
        let children = v["components"].as_array().into_iter().flatten();
        for c in children.chain(v.get("accessory")) {
            out.push(c);
            out.extend(components(c));
        }
        out
    }

    /// The text displays' contents, one per line.
    fn texts(body: &Value) -> String {
        components(body)
            .into_iter()
            .filter(|c| c["type"] == 10)
            .map(|c| c["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The buttons' labels and styles, in order.
    fn buttons(body: &Value) -> Vec<(&str, &str, u64)> {
        components(body)
            .into_iter()
            .filter(|c| c["type"] == 2)
            .map(|b| {
                let label = b["label"].as_str().unwrap();
                (
                    label,
                    b["custom_id"].as_str().unwrap(),
                    b["style"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    /// The first text display: the overline, the headline and what keeps it from green.
    fn header(p: &Panel, lang: Language) -> String {
        let body = panel(p, lang, "x");
        container(&body)["components"][1]["content"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn korean_and_english_panels() {
        let ko = panel(&sample(), Language::Korean, "0.1.1");
        assert_eq!(ko["flags"], COMPONENTS_V2);
        assert!(ko.get("embeds").is_none() && ko.get("content").is_none());
        let c = container(&ko);
        assert_eq!(c["type"], 17);
        assert_eq!(
            c["accent_color"], AMBER,
            "a lane's provider at 97 % is worth a look"
        );
        assert_eq!(
            c["components"][0]["items"][0]["media"]["url"], "attachment://panel-banner.jpg",
            "the banner leads"
        );
        assert!(!ko.to_string().contains(THUMB), "the banner alone");
        let text = texts(&ko);
        for want in [
            "-# Cataly 상황판 · 🕒 갱신 ",
            "\n## 🟡 살펴볼 것이 있어요\nopenai-codex 한도 97%\n",
            "### 🖥️ 서버\n부하 `▰▰▰▱▱▱▱▱` 40%",
            "세션 3",
            "### 👥 Cataly와 작업 세션\nCataly: 작업 중 · claude-opus-5-5",
            "작업 세션: 진행 2 · 확인 필요 1",
            "답 안 한 메시지 2",
            "### 🛠️ 작업\n✅ 모두 정상 (5개)",
            "### 📮 최근\n- 🐙 새 PR me/app#12 · <t:1700000000:R>",
            "<t:1800000000:R>",
            "\n-# Cataly 0.1.1",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        assert!(text.contains(UPDATED_AT), "the time is added when sent");
        // The usage details sit beside the usage title, the lines below at full width.
        let parts = c["components"].as_array().unwrap();
        let at = parts.iter().position(|c| c["type"] == 9).unwrap();
        assert_eq!(parts[at]["components"][0]["content"], "### 🔋 사용량");
        assert_eq!(parts[at]["accessory"]["custom_id"], USAGE);
        assert!(
            parts[at + 1]["content"]
                .as_str()
                .unwrap()
                .starts_with("**anthropic** `▰▰▰▰▰▱▱▱` 64%")
        );
        assert_eq!(
            buttons(&ko),
            [
                ("자세히", USAGE, 2),
                ("새로고침", REFRESH, 1),
                ("1시간 조용히", MUTE, 2),
                ("감시 채널", WATCH, 2),
                ("모델", models::OPEN, 2),
            ]
        );
        let en = panel(&sample(), Language::English, "0.1.1");
        let text = texts(&en);
        for want in [
            "-# Cataly status · 🕒 updated ",
            "## 🟡 Worth a look\nopenai-codex limit 97%",
            "### 🖥️ Host",
            "### 👥 Cataly and work sessions\nCataly: working",
            "Work sessions: In progress 2 · Needs you 1",
            "Unanswered messages 2",
            "✅ all fine (5)",
            "🐙 New PR me/app#12",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        let labels: Vec<&str> = buttons(&en).into_iter().map(|b| b.0).collect();
        assert_eq!(
            labels,
            [
                "Details",
                "Refresh",
                "Mute 1 hour",
                "Watched channels",
                "Models"
            ]
        );
    }

    #[test]
    fn panel_reflects_host_activity_lead_sleep_and_muted_alerts() {
        let mut calm = sample();
        calm.limits = Some(Vec::new());
        assert_eq!(
            container(&panel(&calm, Language::Korean, "x"))["accent_color"],
            GREEN
        );
        assert!(
            header(&calm, Language::Korean).ends_with("\n## 🟢 모두 정상"),
            "nothing listed under a green headline"
        );
        // A sleeping lead is a normal state: the panel stays green and says so.
        let mut asleep = calm.clone();
        asleep.people.lead = LeadState::Asleep;
        asleep.people.model = None;
        for (lang, want) in [
            (Language::Korean, "Cataly: 쉬는 중\n"),
            (Language::English, "Cataly: asleep\n"),
        ] {
            let body = panel(&asleep, lang, "x");
            assert_eq!(container(&body)["accent_color"], GREEN);
            assert!(texts(&body).contains(want), "{want}");
        }
        // A busy host is numbers only: the panel stays green.
        calm.host.load = Some(900.0);
        assert_eq!(
            container(&panel(&calm, Language::Korean, "x"))["accent_color"],
            GREEN
        );
        assert!(header(&calm, Language::Korean).ends_with("\n## 🟢 모두 정상"));
        calm.muted_until_ms = Some(1_700_000_360_000);
        let muted = panel(&calm, Language::Korean, "x");
        assert!(header(&calm, Language::Korean).ends_with("\n🔕 알림 꺼짐 · <t:1700000360:t>까지"));
        assert_eq!(buttons(&muted)[2], ("알림 다시 켜기", MUTE, 3));
    }

    /// On a fallback the lead's line names the configured model, then the fallback and its cause
    /// in a few words; a usage or rate limit is named as one.
    #[test]
    fn the_lead_line_names_a_fallback_and_why() {
        let mut p = sample();
        p.people.lead = LeadState::Idle;
        p.people.fallback = Some(crate::host::OnFallback {
            model: "inferhub/cb/deepseek-v4.1-flash".into(),
            reason: "Request failed: Refusal (cyber): Cyber safeguards flagged this message."
                .into(),
            limit: false,
        });
        for (lang, want) in [
            (
                Language::Korean,
                "Cataly: 대기 · claude-opus-5-5 (대체 중: deepseek-v4.1-flash, Refusal (cyber))\n",
            ),
            (
                Language::English,
                "Cataly: idle · claude-opus-5-5 (on fallback: deepseek-v4.1-flash, Refusal (cyber))\n",
            ),
        ] {
            let text = texts(&panel(&p, lang, "x"));
            assert!(text.contains(want), "{want} in {text}");
        }
        p.people.fallback = Some(crate::host::OnFallback {
            model: "openai-codex/gpt-6-astra".into(),
            reason: "Request failed: 429 {\"type\":\"rate_limit_error\"}".into(),
            limit: true,
        });
        let text = texts(&panel(&p, Language::Korean, "x"));
        assert!(
            text.contains("Cataly: 대기 · claude-opus-5-5 (대체 중: gpt-6-astra, 한도)\n"),
            "{text}"
        );
    }

    /// The reasons go on the line under the headline, the most serious first.
    #[test]
    fn the_headline_names_what_needs_the_owner() {
        let mut p = sample();
        p.host.load = Some(900.0);
        p.people.lead = LeadState::Held;
        p.issues = vec![
            Issue {
                job: "backup".into(),
                failures: 2,
                needs_ack: false,
            },
            Issue {
                job: "mail".into(),
                failures: 1,
                needs_ack: false,
            },
        ];
        assert_eq!(p.level(), Level::Act);
        assert_eq!(
            container(&panel(&p, Language::English, "x"))["accent_color"],
            RED
        );
        assert!(
            header(&p, Language::Korean).ends_with(
                "\n## 🔴 확인이 필요해요\nCataly 보류 · 작업 실패 (backup) · openai-codex 한도 97% · 작업 오류 (mail)"
            ),
            "{}",
            header(&p, Language::Korean)
        );
        assert!(header(&p, Language::English).ends_with(
            "\n## 🔴 Needs you\nCataly held · job failing (backup) · openai-codex limit 97% · job error (mail)"
        ));
        // One job with one failure is worth a look, not red.
        let mut p = sample();
        p.limits = Some(Vec::new());
        p.people.lead = LeadState::Error;
        p.issues = vec![Issue {
            job: "mail".into(),
            failures: 1,
            needs_ack: false,
        }];
        assert_eq!(p.level(), Level::Watch);
        assert!(
            header(&p, Language::English)
                .ends_with("\n## 🟡 Worth a look\njob error (mail) · Cataly error")
        );
    }

    #[test]
    fn messages_stay_within_discord_limits() {
        let mut big = sample();
        big.limits = Some(
            (0..40)
                .map(|i| Limit {
                    provider: format!("provider-{i}-{}", "x".repeat(200)),
                    account: Some("z".repeat(32)),
                    label: "y".repeat(300),
                    percent: Some(50.0),
                    reset_ms: Some(1_800_000_000_000),
                })
                .collect(),
        );
        big.issues = (0..10)
            .map(|i| Issue {
                job: format!("job-{i}-{}", "z".repeat(300)),
                failures: 3,
                needs_ack: false,
            })
            .collect();
        big.recent = (0..3)
            .map(|i| Recent {
                at_ms: i,
                kind: "other".into(),
                job: "j".into(),
                fields: None,
                text: "w".repeat(500),
            })
            .collect();
        // Thirty workers with long names, and the voice line: still one message within the limits.
        big.voice = Some(super::super::voice::Voice::Held("v".repeat(500)));
        big.people.workers = (0..30)
            .map(|i| {
                let name = format!("w{i:02}-{}", "n".repeat(60));
                let mut w = worker(&name, crate::worker::link::State::Online, 8, 1);
                w.view.display = "d".repeat(200);
                w.view.reason = Some("r".repeat(2000));
                w.view.checked_ms = Some(1_795_660_200_000);
                w.view.resources = Some(crate::worker::link::Resources {
                    load: Some(u32::MAX),
                    cpu_busy_percent: None,
                    memory_free: Some(100),
                    disk_free_gb: Some(u32::MAX),
                    at_ms: 1_795_660_200_000,
                });
                w
            })
            .collect();
        // Every provider spent and possibly in use: the headline names them all.
        big.people.models.push("no-provider".into());
        for l in big.limits.iter_mut().flatten() {
            l.percent = Some(95.0);
        }
        let total = |body: &Value| {
            components(body)
                .into_iter()
                .filter(|c| c["type"] == 10)
                .map(|c| c["content"].as_str().unwrap().chars().count())
                .sum::<usize>()
        };
        for lang in [Language::Korean, Language::English] {
            let mut body = panel(&big, lang, "0.1.1");
            assert!(header(&big, lang).chars().count() > 100);
            stamp(&mut body, 1_795_660_240_551);
            assert!(!body.to_string().contains(UPDATED_AT));
            assert!(total(&body) <= TEXT_TOTAL_MAX, "{}", total(&body));
            assert!(components(&body).len() <= 40, "Discord's 40 components");
            assert!(
                buttons(&body)
                    .iter()
                    .all(|(label, _, _)| label.chars().count() <= 80)
            );
            let ids: Vec<&str> = components(&body)
                .into_iter()
                .filter_map(|c| c["custom_id"].as_str())
                .collect();
            assert!(ids.contains(&WORKERS), "{ids:?}");
            assert!(ids.iter().all(|id| id.len() <= 100), "{ids:?}");
            let details = worker_details(&big.people.workers[0], lang, true);
            assert!(total(&details["data"]) <= TEXT_TOTAL_MAX);
            assert!(components(&details["data"]).len() <= 40);
            let picker = worker_picker(&big.people.workers[WORKERS_SHOWN..], lang);
            let select = &picker["data"]["components"][0]["components"][0];
            assert!(select["options"].as_array().unwrap().len() <= PICKER_MAX);
            let table = usage_table(big.limits.as_deref(), Some(1), lang);
            assert!(total(&table["data"]) <= TEXT_TOTAL_MAX);
            assert_eq!(table["data"]["flags"], EPHEMERAL | COMPONENTS_V2);
        }
    }

    /// An embed whose total is over 6000 shortens its longest values until it fits; an alert's
    /// title stays within its limit.
    #[test]
    fn embeds_stay_within_discord_limits() {
        let fat = json!({ "title": "t", "description": "d".repeat(3000), "fields": [
            { "name": "a", "value": "a".repeat(1024) }, { "name": "b", "value": "b".repeat(1024) },
            { "name": "c", "value": "c".repeat(1024) }, { "name": "d", "value": "d".repeat(1024) }] });
        assert!(embed_size(&fit(fat)) <= EMBED_TOTAL_MAX);
        let alert = alert(
            &"t".repeat(400),
            &"d".repeat(5000),
            0,
            Level::Act,
            Language::Korean,
            THUMB,
        );
        assert!(embed_size(&alert["embeds"][0]) <= EMBED_TOTAL_MAX);
        assert!(
            alert["embeds"][0]["title"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= TITLE_MAX
        );
    }

    #[test]
    fn words_and_bars() {
        assert_eq!(bar(0.0), "`▱▱▱▱▱▱▱▱`");
        assert_eq!(bar(100.0), "`▰▰▰▰▰▰▰▰`");
        assert_eq!(bar(250.0), "`▰▰▰▰▰▰▰▰`");
        assert_eq!(minutes_words(60, Language::Korean), "1시간");
        assert_eq!(minutes_words(90, Language::Korean), "1시간 30분");
        assert_eq!(minutes_words(30, Language::English), "30 min");
        assert_eq!(plain("a_b `x`\n"), "a\\_b \\`x\\` ");
        let r = Recent {
            at_ms: 0,
            kind: "items.new".into(),
            job: "gsc".into(),
            fields: Some(r#"{"title":"New issue on your site"}"#.into()),
            text: "gsc: New issue on your site".into(),
        };
        assert_eq!(line(&r, Language::Korean), "📬 새 소식 · gsc");
        assert_eq!(line(&r, Language::English), "📬 New item · gsc");
        assert_eq!(detail(&r, Language::Korean), "New issue on your site");
        let done = resolved("🔥 서버", "부하 172%", 0, 600_000, Language::Korean, THUMB);
        assert!(
            done["embeds"][0]["title"]
                .as_str()
                .unwrap()
                .starts_with("✅ 해결됨 · ")
        );
        assert_eq!(done["embeds"][0]["color"], GREEN);
    }

    /// The live panel of 0.1.4: the lead alone on anthropic, `openai-codex` and `devin` at 100 %,
    /// six jobs all fine.
    fn spent_elsewhere() -> Panel {
        let mut p = sample();
        let limit = |provider: &str, percent: f64| {
            let mut l = p.limits.iter().flatten().next().cloned().unwrap();
            l.provider = provider.into();
            l.percent = Some(percent);
            l
        };
        p.limits = Some(vec![
            limit("openai-codex", 100.0),
            limit("anthropic", 40.0),
            limit("devin", 100.0),
        ]);
        p.jobs = 6;
        p.issues.clear();
        p.people.running = 0;
        p.people.waiting = 0;
        p.people.models = vec!["anthropic/claude-opus-5-5".into()];
        p.host.sessions = p.people.models.len();
        p
    }

    #[test]
    fn a_spent_provider_no_live_session_uses_stays_green() {
        let p = spent_elsewhere();
        assert_eq!(p.level(), Level::Fine);
        let ko = panel(&p, Language::Korean, "x");
        assert_eq!(container(&ko)["accent_color"], GREEN);
        for lang in [Language::Korean, Language::English] {
            let d = header(&p, lang);
            assert!(!d.contains('⛔') && !d.contains("🔋"), "{d}");
        }
        assert!(header(&p, Language::English).ends_with("\n## 🟢 All fine"));
        let usage = texts(&ko);
        assert!(
            usage.contains("**devin** `▰▰▰▰▰▰▰▰` 100%"),
            "the bars stay: {usage}"
        );
    }

    #[test]
    fn a_limit_turns_amber_at_ninety_per_cent() {
        let mut p = spent_elsewhere();
        let anthropic = |p: &mut Panel, percent: f64| {
            for l in p.limits.iter_mut().flatten() {
                if l.provider == "anthropic" {
                    l.percent = Some(percent);
                }
            }
        };
        anthropic(&mut p, 85.0);
        assert_eq!(p.level(), Level::Fine);
        anthropic(&mut p, 90.0);
        assert_eq!(p.level(), Level::Watch);
        assert_eq!(
            container(&panel(&p, Language::English, "x"))["accent_color"],
            AMBER
        );
        assert!(
            header(&p, Language::English).ends_with("\n## 🟡 Worth a look\nanthropic limit 90%")
        );
        // A lane on a spent provider counts as much as the lead.
        let mut p = spent_elsewhere();
        p.people.models.push("devin/swe-1".into());
        assert_eq!(p.level(), Level::Watch);
        // A lead held by OMP's usage limit needs the owner.
        let mut p = spent_elsewhere();
        p.people.lead = LeadState::Held;
        assert_eq!(p.level(), Level::Act);
    }

    #[test]
    fn sessions_count_the_lead_and_the_time_is_relative() {
        let p = spent_elsewhere();
        for (lang, want, updated) in [
            (Language::Korean, "세션 1", "-# Cataly 상황판 · 🕒 갱신 "),
            (
                Language::English,
                "Sessions 1",
                "-# Cataly status · 🕒 updated ",
            ),
        ] {
            let mut body = panel(&p, lang, "0.1.4");
            assert!(texts(&body).contains(want), "{want}");
            assert!(texts(&body).ends_with("\n-# Cataly 0.1.4"));
            stamp(&mut body, 1_795_660_240_551);
            let text = texts(&body);
            assert!(
                text.starts_with(&format!("{updated}<t:1795660240:R>\n")),
                "{text}"
            );
        }
        // An alert has no update time: it is left as it is.
        let mut a = alert("t", "d", 0, Level::Watch, Language::Korean, THUMB);
        let before = a.clone();
        stamp(&mut a, 1_795_660_240_551);
        assert_eq!(a, before);
    }

    /// Every red or yellow reason is named after the summary, most serious first, in both languages;
    /// the host is numbers only and never colours the panel.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn the_summary_names_every_reason() {
        let calm = || {
            let mut p = spent_elsewhere();
            p.limits = Some(Vec::new());
            p
        };
        let issue = |job: &str, failures, needs_ack| Issue {
            job: job.into(),
            failures,
            needs_ack,
        };
        // The headline and the reason line under it, as `summary: reasons`.
        let head = |p: &Panel, lang| {
            let h = header(p, lang);
            let mut lines = h.lines().skip(1);
            let summary = lines.next().unwrap().trim_start_matches("## ").to_string();
            match lines.next() {
                Some(reasons) => format!("{summary}: {reasons}"),
                None => summary,
            }
        };
        let host = |p: &Panel, lang| {
            texts(&panel(p, lang, "x"))
                .split("### ")
                .find(|s| s.starts_with("🖥️"))
                .unwrap()
                .to_string()
        };
        let p = calm();
        assert_eq!(head(&p, Language::Korean), "🟢 모두 정상");
        assert_eq!(head(&p, Language::English), "🟢 All fine");
        // Little disk and memory under a high load: the numbers, and still green.
        let mut low = calm();
        low.host.load = Some(172.0);
        low.host.memory_free = Some(8.0);
        low.host.disk_free_gb = Some(3.2);
        assert_eq!(low.level(), Level::Fine);
        let ko = host(&low, Language::Korean);
        assert!(
            ko.contains("170%\n메모리 여유 10% · 디스크 여유 3 GB"),
            "{ko}"
        );
        assert!(host(&low, Language::English).contains("170%\nMemory free 10% · disk free 3 GB"));
        // Several at once: all named, the most serious first; red before yellow.
        let mut many = low.clone();
        many.issues = vec![issue("github", 3, false), issue("mail", 1, false)];
        many.people.lead = LeadState::Held;
        assert_eq!(
            head(&many, Language::Korean),
            "🔴 확인이 필요해요: Cataly 보류 · 작업 실패 (github) · 작업 오류 (mail)"
        );
        assert_eq!(
            head(&many, Language::English),
            "🔴 Needs you: Cataly held · job failing (github) · job error (mail)"
        );
        let mut jobs = calm();
        jobs.issues = vec![issue("github", 2, false), issue("backup", 0, true)];
        assert_eq!(
            head(&jobs, Language::Korean),
            "🔴 확인이 필요해요: 작업 실패 (github) · 작업 확인 필요 (backup)"
        );
        assert_eq!(
            head(&jobs, Language::English),
            "🔴 Needs you: job failing (github) · job needs your ack (backup)"
        );
        let mut on_hold = calm();
        on_hold.people.lead = LeadState::Held;
        assert_eq!(
            head(&on_hold, Language::Korean),
            "🔴 확인이 필요해요: Cataly 보류"
        );
        assert_eq!(
            head(&on_hold, Language::English),
            "🔴 Needs you: Cataly held"
        );
        // Yellow.
        let mut limit = spent_elsewhere();
        for l in limit.limits.iter_mut().flatten() {
            if l.provider == "anthropic" {
                l.percent = Some(100.0);
            }
        }
        assert_eq!(
            head(&limit, Language::Korean),
            "🟡 살펴볼 것이 있어요: anthropic 한도 100%"
        );
        assert_eq!(
            head(&limit, Language::English),
            "🟡 Worth a look: anthropic limit 100%"
        );
        let mut watch = calm();
        watch.issues = vec![issue("mail", 1, false)];
        watch.people.lead = LeadState::Error;
        assert_eq!(
            head(&watch, Language::Korean),
            "🟡 살펴볼 것이 있어요: 작업 오류 (mail) · Cataly 오류"
        );
        assert_eq!(
            head(&watch, Language::English),
            "🟡 Worth a look: job error (mail) · Cataly error"
        );
        let mut restarting = calm();
        restarting.people.lead = LeadState::Recovering;
        assert_eq!(
            head(&restarting, Language::Korean),
            "🟡 살펴볼 것이 있어요: Cataly 복구 중"
        );
        assert_eq!(
            head(&restarting, Language::English),
            "🟡 Worth a look: Cataly recovering"
        );
    }

    /// The recent line of a low host names what is low.
    #[test]
    fn a_host_low_line_names_its_cause() {
        let low = |cause: &str| Recent {
            at_ms: 0,
            kind: "host.low".into(),
            job: "health".into(),
            fields: Some(format!(r#"{{"cause":"{cause}","detail":"x"}}"#)),
            text: "host low: x".into(),
        };
        for (cause, ko, en) in [
            ("disk", "💾 디스크 여유가 부족해요", "💾 Disk space low"),
            ("memory", "🧠 메모리 여유가 부족해요", "🧠 Memory low"),
            (
                "disk,memory",
                "⚠️ 서버 여유가 부족해요: 디스크 부족 · 메모리 부족",
                "⚠️ Host low: low disk · low memory",
            ),
        ] {
            assert_eq!(line(&low(cause), Language::Korean), ko);
            assert_eq!(line(&low(cause), Language::English), en);
        }
    }

    #[test]
    fn the_hub_rests_only_with_the_lead_down_and_nothing_open() {
        let down = |lead| People {
            lead,
            ..People::default()
        };
        assert!(down(LeadState::Asleep).resting());
        assert!(down(LeadState::Stopped).resting());
        for lead in [
            LeadState::Working,
            LeadState::Idle,
            LeadState::Blocked,
            LeadState::Error,
            LeadState::Starting,
            LeadState::Recovering,
            LeadState::Held,
            LeadState::Off,
        ] {
            assert!(!down(lead).resting(), "{lead:?}");
        }
        let mut live = down(LeadState::Asleep);
        live.models.push("p/m".into());
        assert!(!live.resting());
        let mut open = down(LeadState::Asleep);
        open.work.push(work::Line {
            key: "k".into(),
            run: "r".into(),
            title: "t".into(),
            status: ThreadStatus::Done,
            todo_counts: None,
            context_percent: None,
        });
        assert!(!open.resting());
        let mut unread = down(LeadState::Asleep);
        unread.work_error = Some("unreadable".into());
        assert!(!unread.resting());
    }
}
