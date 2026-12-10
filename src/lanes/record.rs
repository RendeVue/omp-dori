//! The lane record (LANE req. 28-35) and the pure rules of opening a lane (LANE req. 1-14): key,
//! model, origin and brief validation, and the assembled brief with its instruction block.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::checks::{self, Signal};
use crate::config::lanes::LaneSettings;
use crate::config::session::THINKING;
use crate::omp::transcript::model_selector;

/// Words no lane key may be (LANE req. 3, COORD-48).
const RESERVED: [&str; 6] = ["lead", "owner", "hub", "cataly", "none", "all"];
const TITLE_MAX: usize = 200;
const BRIEF_MAX: usize = 64 * 1024;

/// Legacy keys accepted from older callers; queued launches still write the inline key.
pub(super) const LEGACY_REQUEST: &str = "brief";
pub(super) const LEGACY_REQUEST_FILE: &str = "brief_file";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Starting,
    Running,
    Held,
    Claimed,
    Rejected,
    Closing,
    Closed,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Held => "held",
            Self::Claimed => "claimed",
            Self::Rejected => "rejected",
            Self::Closing => "closing",
            Self::Closed => "closed",
        }
    }
}

/// No longer used; written because the 0.2.11 and 0.2.12 readers fail without it. This reader
/// does not need it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Ceilings {
    pub(crate) minutes: Option<f64>,
    pub(crate) tokens: Option<f64>,
    pub(crate) cost: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Claim {
    pub(crate) at_ms: i64,
    pub(crate) evidence: String,
    pub(crate) close_at_ms: i64,
}

/// A recorded close, park or abandon intent (LANE req. 51, 58, 62). `step` is the last step done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Intent {
    /// `completed`, `parked` or `abandoned`.
    pub(crate) outcome: String,
    pub(crate) note: String,
    pub(crate) condition: Option<String>,
    pub(crate) checks: Vec<String>,
    pub(crate) step: String,
    pub(crate) receipt: Vec<String>,
    /// No longer used; written for one version so 0.2.10 still reads the record after a rollback.
    pub(crate) lesson: Option<String>,
    /// Durable exit evidence; legacy close intents have no authority to discard work.
    #[serde(default)]
    pub(super) quiescence: crate::host::startup::Cleanup,
}

/// A one-attempt grant for one rule of one command (LANE req. 75).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Grant {
    pub(crate) rule: usize,
    pub(crate) digest: String,
    pub(crate) reason: String,
    pub(crate) used: bool,
}

/// The lane pass's memory of one run (WS req. 18, 24-27, LANE req. 47).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Watch {
    /// No longer used; written because the 0.2.11 and 0.2.12 readers fail without it. This reader
    /// does not need it.
    #[serde(default)]
    pub(crate) round_ms: i64,
    /// As `round_ms`.
    #[serde(default)]
    pub(crate) reminders: u8,
    /// As `round_ms`.
    #[serde(default)]
    pub(crate) alerted: bool,
    /// As `round_ms`.
    #[serde(default)]
    pub(crate) stuck: bool,
    /// As `round_ms`.
    #[serde(default)]
    pub(crate) active_ms: i64,
    /// No longer used; written for one version so 0.2.10 still reads the record after a rollback.
    pub(crate) ceiling: Option<String>,
    /// As `round_ms`.
    #[serde(default)]
    pub(crate) ceiling_warned: Vec<String>,
    pub(crate) dialogs: Vec<String>,
    /// A held lane started a turn and the lead heard it for this active stretch (LANE req. 47).
    pub(crate) active_noticed: bool,
    /// As `ceiling`.
    pub(crate) thread_post_ms: Option<i64>,
    /// Why the owner's or the lead's messages wait undelivered, once the lead heard it.
    #[serde(default)]
    pub(crate) held_back: Option<String>,
    /// The stretch the session has sat settled idle with its goal active.
    #[serde(default)]
    pub(crate) goal_idle: Option<GoalIdle>,
}

/// A stretch a session sat settled idle with its goal active: one alert per stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GoalIdle {
    /// When the lane pass first saw it.
    pub(crate) since: i64,
    /// Its alert went out.
    pub(crate) told: bool,
}

/// The lane record, stored as JSON (LANE req. 28, "State that must survive a restart").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) key: String,
    pub(crate) title: String,
    /// The assembled brief the lane receives (LANE req. 12).
    pub(crate) brief: String,
    #[serde(flatten, with = "checks::storage")]
    pub(crate) checks: Vec<Signal>,
    pub(crate) thread: Option<String>,
    pub(crate) cwd: String,
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) look_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) workflow: Option<crate::host::Workflow>,
    /// No longer used; written because the 0.2.11 and 0.2.12 readers fail without it. This reader
    /// does not need it.
    #[serde(default)]
    pub(crate) ceilings: Ceilings,
    pub(crate) worktrees: Vec<String>,
    pub(crate) state: State,
    pub(crate) prev: Option<State>,
    pub(crate) outcome: Option<String>,
    pub(crate) opened_ms: i64,
    pub(crate) closed_ms: Option<i64>,
    pub(crate) run_id: String,
    pub(crate) handle: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) earlier_ids: Vec<String>,
    pub(crate) pid: Option<u32>,
    /// `start held: model`, `unconfirmed`, or why the start did not finish.
    pub(crate) start_note: Option<String>,
    /// Exit evidence for `handle`; absent only in records written before startup supervision.
    #[serde(default)]
    pub(super) startup_cleanup: Option<crate::host::startup::Cleanup>,
    /// An accepted reopen's episode, new-run checkpoint and note; absent in older records.
    #[serde(default)]
    pub(super) pending_reopen: Option<super::reopen::Pending>,
    pub(crate) held_by: Option<String>,
    pub(crate) hold_reason: Option<String>,
    pub(crate) claim: Option<Claim>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) submissions: Vec<super::proof::Submission>,
    pub(crate) objection: Vec<String>,
    pub(crate) intent: Option<Intent>,
    pub(crate) receipt: Vec<String>,
    pub(crate) lost: Option<String>,
    /// Retired shell fields. `deny`, `allow` and `grants` are written because the 0.2.11 and 0.2.12
    /// readers fail without them; this reader does not need them.
    #[serde(default)]
    pub(crate) deny: Vec<String>,
    #[serde(default)]
    pub(crate) allow: Vec<String>,
    #[serde(default)]
    pub(crate) grants: Vec<Grant>,
    pub(crate) last_block: Option<(String, Vec<usize>)>,
    /// An uncertain delivery, retained for status and worktree preservation.
    pub(crate) doubt: Option<String>,
    pub(crate) watch: Watch,
    /// Final spend reading of the run: tokens and cost (WS req. 29).
    pub(crate) spend: Option<(f64, f64)>,
    /// No longer used; written for one version so 0.2.10 still reads the record after a rollback.
    #[serde(default = "default_priority")]
    pub(crate) priority: u8,
    /// The runtime the lane's session was started with; a resume or reopen stays on it (HOST req. 91).
    #[serde(default)]
    pub(crate) runtime: crate::config::session::RuntimeKind,
    /// The worker the lane runs on (docs/design/workers.md 2.6); `None` runs it on this machine.
    /// Its `cwd` and `worktrees` are then paths on that worker.
    #[serde(default)]
    pub(crate) worker: Option<String>,
    /// Ownership token for an explicitly empty worker workspace. Older records use a checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) empty_workspace: Option<String>,
    /// The first empty-workspace save consumed the owner's original admission.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) empty_owner_admitted: bool,
    /// A requested first message still owns the opening of the new thread.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) empty_kickoff_pending: bool,
}

pub(crate) const fn default_priority() -> u8 {
    5
}

impl Record {
    pub(crate) fn open(&self) -> bool {
        self.state != State::Closed
    }

    pub(super) fn unbound_empty_open(&self) -> bool {
        self.empty_workspace.is_some()
            && matches!(self.state, State::Starting | State::Held)
            && self.intent.is_none()
            && self.pending_reopen.is_none()
            && self.session_id.is_none()
            && self.session_file.is_none()
    }

    pub(super) fn retryable_empty_open(&self) -> bool {
        self.unbound_empty_open()
            && matches!(
                self.startup_cleanup,
                Some(
                    crate::host::startup::Cleanup::NotSpawned
                        | crate::host::startup::Cleanup::Unknown
                )
            )
    }

    /// Where the lane's per-machine work runs: here, or on its worker.
    pub(crate) fn place(&self) -> crate::worker::Place {
        crate::worker::Place::of(self.worker.as_deref())
    }

    /// The lane's Discord room, where the owner follows it: its thread, else the room of the
    /// message it started from. `None` for a lane with neither, or one from Telegram or Slack.
    pub(crate) fn room(&self) -> Option<&str> {
        self.thread
            .as_deref()
            .and_then(|t| t.strip_prefix("discord:"))
            .or_else(|| {
                self.origin
                    .as_deref()
                    .and_then(|o| o.strip_prefix("discord:"))
                    .and_then(|o| o.split_once('/'))
                    .map(|(room, _)| room)
            })
    }

    /// The text of the state for listings.
    pub(crate) fn status(&self, language: crate::config::Language) -> String {
        let mut s = super::ThreadStatus::of(self.state)
            .word(language)
            .to_string();
        if let Some(o) = &self.outcome {
            let _ = write!(s, " ({o})");
        }
        if let Some(n) = &self.start_note {
            let _ = write!(s, ", {n}");
        }
        if self.lost.is_some() {
            s.push_str(", lost");
        }
        s
    }
}

/// The inputs of an open (LANE req. 2).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OpenInput {
    pub(crate) key: String,
    pub(crate) title: String,
    #[serde(rename = "request")]
    pub(crate) brief: Option<String>,
    #[serde(rename = "request_file")]
    pub(crate) brief_file: Option<String>,
    pub(crate) checks: Value,
    pub(crate) thread: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) look_only: bool,
    pub(super) workflow: Option<crate::host::Workflow>,
    pub(crate) request_id: Option<String>,
    pub(crate) worktree: Option<Worktree>,
    /// A queued launch expires after this many hours (LANE req. 23).
    pub(crate) expires_hours: Option<f64>,
    /// A configured worker to run the lane on (docs/design/workers.md 2.6).
    pub(crate) worker: Option<String>,
    pub(crate) workspace: Option<WorkspaceMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WorkspaceMode {
    Empty,
}

pub(super) fn check_workspace_fields(input: &OpenInput, value: &Value) -> Result<(), String> {
    use crate::params as p;

    if input.workspace.is_some()
        && (p::CWD.raw(value).is_some() || p::WORKTREE.raw(value).is_some())
    {
        return Err("workspace empty cannot be combined with cwd or worktree".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Worktree {
    pub(crate) path: String,
    pub(crate) branch: String,
    pub(crate) base: String,
}

/// The local checkout or hub source checkout of an ordinary lane.
#[derive(Debug, Clone)]
pub(crate) struct Checkout {
    pub(crate) cwd: PathBuf,
    pub(crate) worktree: Option<Worktree>,
}

/// An open that passed every check: the parts the record is built from.
#[derive(Debug, Clone)]
pub(crate) struct Validated {
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) brief: String,
    pub(crate) checks: Vec<Signal>,
    pub(crate) thread: Option<String>,
    /// Absent only for an explicitly empty worker workspace.
    pub(crate) checkout: Option<Checkout>,
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) look_only: bool,
    pub(super) workflow: Option<crate::host::Workflow>,
    pub(crate) worker: Option<String>,
    /// Authenticated for this attempt; never serialized into a lane record.
    pub(super) owner_word: Option<crate::hub::owner::Word>,
}

/// LANE req. 3.
pub(crate) fn key_error(key: &str) -> Option<String> {
    let len = key.chars().count();
    let first = key.chars().next();
    if !(2..=61).contains(&len)
        || !first.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Some(
            "a key is 2 to 61 lowercase letters, digits, '.', '_' or '-', starting with a letter or digit"
                .into(),
        );
    }
    RESERVED
        .contains(&key)
        .then(|| format!("'{key}' is a reserved word"))
}

/// One exact `provider/id`, optionally `:thinking` (LANE req. 14). Aliases, lists and wildcards are
/// refused.
pub(crate) fn model_error(model: &str) -> Option<String> {
    let (base, thinking) = match model.rsplit_once(':') {
        Some((b, t)) if THINKING.contains(&t) => (b, Some(t)),
        _ => (model, None),
    };
    let _ = thinking;
    if !model_selector(base) || base.contains(['*', ',', '?', '[']) || base.ends_with('/') {
        return Some(format!(
            "'{model}' is not one exact provider/model (aliases, lists and wildcards are refused)"
        ));
    }
    None
}

fn digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.chars().all(|c| c.is_ascii_digit())
}

/// A name given with blanks around it, or nothing when it is blank.
fn named(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// LANE req. 5: the exact form of a Discord, Telegram or Slack message reference.
pub(crate) fn origin_ok(origin: &str) -> bool {
    let Some((relay, rest)) = origin.split_once(':') else {
        return false;
    };
    let Some((room, message)) = rest.split_once('/') else {
        return false;
    };
    match relay {
        "discord" => digits(room, 17, 20) && digits(message, 17, 20),
        "telegram" => {
            digits(room.strip_prefix('-').unwrap_or(room), 1, 20) && digits(message, 1, 12)
        }
        "slack" => {
            (2..=24).contains(&room.len())
                && room
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && message
                    .split_once('.')
                    .is_some_and(|(a, b)| digits(a, 1, 12) && digits(b, 1, 9))
        }
        _ => false,
    }
}

/// A thread as a work session takes it: none, or `discord:<thread id>`.
pub(crate) fn thread(given: Option<&str>) -> Result<Option<String>, String> {
    match given.map(str::trim) {
        None | Some("") => Ok(None),
        Some(t)
            if t.strip_prefix("discord:")
                .is_some_and(|id| digits(id, 17, 20)) =>
        {
            Ok(Some(t.to_string()))
        }
        Some(_) => Err("thread must be discord:<thread id>".into()),
    }
}

/// Runs every open check without side effects (LANE req. 1-14). The request file is read here.
/// Every independent check runs; all failures are joined with "; and " in check order.
pub(crate) fn validate(input: &OpenInput, settings: &LaneSettings) -> Result<Validated, String> {
    let mut errors = Vec::new();
    let key = keep(&mut errors, key_error(&input.key).map_or(Ok(()), Err));
    let title = keep(&mut errors, title(&input.title));
    let brief = keep(&mut errors, brief(input));
    let checks = keep(&mut errors, checks::parse(&input.checks));
    let origin = keep(&mut errors, origin(input.origin.as_deref()));
    let model = keep(&mut errors, model(input, settings));
    let placement = keep(&mut errors, placement(input, settings));
    let thread = keep(&mut errors, thread(input.thread.as_deref()));
    match (key, title, brief, checks, origin, model, placement, thread) {
        (
            Some(()),
            Some(title),
            Some(brief),
            Some(checks),
            Some(()),
            Some((model, thinking)),
            Some((worker, checkout)),
            Some(thread),
        ) if errors.is_empty() => Ok(Validated {
            key: input.key.clone(),
            title,
            brief,
            checks,
            thread,
            checkout,
            model,
            thinking,
            origin: input.origin.clone(),
            look_only: input.look_only,
            workflow: input.workflow,
            worker,
            owner_word: None,
        }),
        _ => Err(errors.join("; and ")),
    }
}

/// The value of one check, or its error added to `errors`.
fn keep<T>(errors: &mut Vec<String>, result: Result<T, String>) -> Option<T> {
    result.map_err(|e| errors.push(e)).ok()
}

fn title(given: &str) -> Result<String, String> {
    let title = given.trim();
    if title.is_empty() || title.chars().count() > TITLE_MAX || title.contains('\n') {
        return Err("the title must be one line of 1 to 200 characters".into());
    }
    Ok(title.to_string())
}

fn brief(input: &OpenInput) -> Result<String, String> {
    let brief = match (&input.brief, &input.brief_file) {
        (Some(text), None) => text.clone(),
        (None, Some(file)) => {
            let path = Path::new(file);
            if !path.is_absolute() {
                return Err("request_file must be an absolute path".into());
            }
            let bytes = std::fs::read(path)
                .map_err(|e| format!("the request file is not readable: {e}"))?;
            String::from_utf8(bytes).map_err(|_| "the request file is not UTF-8".to_string())?
        }
        _ => return Err("give exactly one of request and request_file".into()),
    };
    if brief.trim().is_empty() || brief.len() > BRIEF_MAX {
        return Err("the request must hold 1 byte to 64 KiB of text".into());
    }
    Ok(brief)
}

fn origin(given: Option<&str>) -> Result<(), String> {
    match given {
        Some(o) if !origin_ok(o) => Err(format!(
            "origin '{o}' is not a Discord, Telegram or Slack message reference"
        )),
        _ => Ok(()),
    }
}

fn model(input: &OpenInput, settings: &LaneSettings) -> Result<(String, Option<String>), String> {
    let model = input
        .model
        .clone()
        .or_else(|| settings.model.clone())
        .ok_or("no model: give one or set [work] model")?;
    if let Some(e) = model_error(&model) {
        return Err(e);
    }
    Ok(match model.rsplit_once(':') {
        Some((b, t)) if THINKING.contains(&t) => (b.to_string(), Some(t.to_string())),
        _ => (model, None),
    })
}

fn placement(
    input: &OpenInput,
    settings: &LaneSettings,
) -> Result<(Option<String>, Option<Checkout>), String> {
    let worker = named(input.worker.as_deref());
    let checkout = match input.workspace {
        Some(WorkspaceMode::Empty) => {
            if worker.is_none() {
                return Err("workspace empty requires a named worker".into());
            }
            if input.cwd.is_some() || input.worktree.is_some() {
                return Err("workspace empty cannot be combined with cwd or worktree".into());
            }
            None
        }
        None => Some(checkout(input, settings)?),
    };
    Ok((worker, checkout))
}

fn checkout(input: &OpenInput, settings: &LaneSettings) -> Result<Checkout, String> {
    let cwd = input
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| settings.cwd.clone())
        .ok_or("no working directory: give cwd or set [work] cwd")?;
    let cwd = std::fs::canonicalize(&cwd).map_err(|e| {
        format!(
            "the working directory {} does not exist: {e}",
            cwd.display()
        )
    })?;
    if !cwd.is_dir() {
        return Err(format!("{} is not a directory", cwd.display()));
    }
    if let Some(w) = &input.worktree
        && (!Path::new(&w.path).is_absolute()
            || w.branch.trim().is_empty()
            || w.base.trim().is_empty())
    {
        return Err("worktree needs an absolute path, a branch and a base".into());
    }
    Ok(Checkout {
        cwd,
        worktree: input.worktree.clone(),
    })
}

/// Empty-workspace retries bind the resolved brief, thread creation, kickoff and owner message.
/// Ordinary opens retain their request-ID digest (LANE req. 10).
pub(super) fn open_digest(
    input: &OpenInput,
    valid: &Validated,
    thread_from: Option<&str>,
    kickoff: Option<&str>,
    owner: Option<&str>,
) -> String {
    let (brief, brief_file) = if input.workspace.is_some() {
        (Some(valid.brief.as_str()), None)
    } else {
        (input.brief.as_deref(), input.brief_file.as_deref())
    };
    let mut doc = serde_json::json!([
        input.key,
        input.title,
        brief,
        brief_file,
        input.checks,
        input.thread,
        input.cwd,
        input.model,
        input.origin,
        input.look_only,
        // The removed ceilings and priority keep their places, so earlier digests stay the same.
        Value::Null,
        input.worktree,
        Value::Null,
        [], // Preserve pre-0.2.9 request digests for opens without predecessors.
    ]);
    // Added last and only when set, so digests of earlier local opens stay the same.
    if let Some(list) = doc.as_array_mut() {
        if let Some(worker) = &input.worker {
            list.push(serde_json::json!(worker));
        }
        if let Some(workspace) = input.workspace {
            list.push(serde_json::json!([
                workspace,
                thread_from,
                kickoff,
                owner,
                input.request_id,
                input.expires_hours
            ]));
        }
        if let Some(workflow) = input.workflow {
            list.push(serde_json::json!({ "workflow": workflow }));
        }
    }
    crate::config::sha256_hex(doc.to_string().as_bytes())
}

/// The work session's kickoff: the owner's request, then the fixed instruction block (LANE req. 12-13,
/// OPC-60, OPC-93) and the steps already recorded (EVR req. 33).
pub(crate) fn kickoff(rec: &Record, steps: &[(String, String)]) -> String {
    let mut text = format!(
        "[work session {}] {}\n\n{}\n\n",
        rec.key,
        rec.title,
        rec.brief.trim()
    );
    let checks: Vec<String> = rec.checks.iter().map(Signal::description).collect();
    let _ = write!(
        text,
        "Work session instructions\n\
         - You are in work session {key}. Thread: {thread}. Done when every check passes: {checks}.\n\
         - Cataly owns the thread's title and finished state; never rename, archive or mark it.\n\
         - Keep to the recorded directory {cwd}, its repository, branch and acceptance. Report \
         missing or conflicting facts with needs: cataly; never invent them.\n\
         - Use the work tool offered here (cataly_work, or cataly_lane in an older session) to \
         report text with optional attachments. Set needs to owner or cataly when you need a \
         reply. When the work is complete, submit it. A failed proof comes back to this session \
         with the item that needs fixing.\n\
         - Never redeem coupons or resets, spend or buy credits, enable overage, or switch account, \
         provider or model yourself. OMP's configured fallback may change the model for you; when \
         it is exhausted, stop, save progress and report.\n\
         - Merging, deploying, publishing, spending and destroying data need an explicit owner grant.\n",
        key = rec.key,
        thread = rec.thread.as_deref().unwrap_or("none"),
        checks = checks.join("; "),
        cwd = rec.cwd,
    );
    if rec.look_only {
        text.push_str("- Look only: read and write up findings; change nothing.\n");
    }
    if !steps.is_empty() {
        text.push_str(
            "\nSteps already recorded (do not do them again; confirm an effect whose record may be \
             missing on the remote system before retrying it):\n",
        );
        for (name, result) in steps {
            let _ = writeln!(text, "- {name}: {result}");
        }
    }
    text
}

/// The goal objective set through OMP's goal feature (LANE req. 15g).
pub(crate) fn objective(rec: &Record) -> String {
    format!(
        "Lane {}: {}. Submit the work for proof when it is complete.",
        rec.key, rec.title
    )
}

#[cfg(test)]
#[path = "record_rollback_tests.rs"]
mod rollback_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input() -> OpenInput {
        OpenInput {
            key: "web-1".into(),
            title: "Fix it".into(),
            brief: Some("Do the thing".into()),
            checks: json!([{ "kind": "command", "argv": ["true"] }]),
            cwd: Some(std::env::temp_dir().display().to_string()),
            model: Some("p/m".into()),
            ..OpenInput::default()
        }
    }

    #[test]
    fn open_refuses_bad_keys_models_checks_and_origins() {
        let settings = LaneSettings::default();
        assert!(validate(&input(), &settings).is_ok());
        for key in ["Lead", "lead", "a", "-x", "x y", &"k".repeat(62)] {
            let mut i = input();
            i.key = key.into();
            assert!(validate(&i, &settings).is_err(), "{key}");
        }
        for model in ["sonnet", "p/*", "p/a,p/b", "p/"] {
            let mut i = input();
            i.model = Some(model.into());
            assert!(validate(&i, &settings).is_err(), "{model}");
        }
        let mut i = input();
        i.model = Some("p/m:high".into());
        let v = validate(&i, &settings).unwrap();
        assert_eq!(
            (v.model.as_str(), v.thinking.as_deref()),
            ("p/m", Some("high"))
        );
        let mut i = input();
        i.checks = json!([{ "kind": "pr_merged" }]);
        assert!(validate(&i, &settings).is_err());
        let mut i = input();
        i.origin = Some("discord:1/2".into());
        assert!(validate(&i, &settings).is_err());
        assert!(origin_ok("discord:123456789012345678/123456789012345679"));
        assert!(origin_ok("slack:C0123/1700000000.000100"));
        assert!(origin_ok("telegram:-100123/42"));
        let mut i = input();
        i.look_only = true;
        let v = validate(&i, &settings).unwrap();
        assert_ne!(
            open_digest(&input(), &v, None, None, None),
            open_digest(&i, &v, None, None, None)
        );
    }

    #[test]
    fn one_fault_keeps_its_own_refusal() {
        let settings = LaneSettings::default();
        let mut i = input();
        i.title = "two\nlines".into();
        assert_eq!(
            validate(&i, &settings).err().as_deref(),
            Some("the title must be one line of 1 to 200 characters")
        );
        let mut i = input();
        i.model = None;
        assert_eq!(
            validate(&i, &settings).err().as_deref(),
            Some("no model: give one or set [work] model")
        );
        let mut i = input();
        i.thread = Some("slack:1".into());
        assert_eq!(
            validate(&i, &settings).err().as_deref(),
            Some("thread must be discord:<thread id>")
        );
    }

    #[test]
    fn every_fault_is_reported_in_check_order() {
        let mut i = input();
        i.title = String::new();
        i.model = None;
        i.thread = Some("slack:1".into());
        assert_eq!(
            validate(&i, &LaneSettings::default()).err().as_deref(),
            Some(
                "the title must be one line of 1 to 200 characters; and \
                 no model: give one or set [work] model; and \
                 thread must be discord:<thread id>"
            )
        );
        assert!(validate(&input(), &LaneSettings::default()).is_ok());
    }
}
