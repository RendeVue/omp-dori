//! Slack (SLACK-01 to SLACK-10, SLACK-12, DISC-OUT-14): one installed app in Socket Mode, taking part
//! as its bot user. Slack's Events API delivers bot events to an app's Socket Mode connection, so no
//! public endpoint is needed.
//!
//! - Tokens (SLACK req. 35): one owner-only file holding `app=xapp-…` (opens the socket) and
//!   `api=xoxb-…`. Only the hub reads it.
//! - Start (SLACK req. 36): `auth.test` names the workspace and the account; 10 s, then unhealthy and
//!   tried again in the background. State is bound to (workspace/account, owner).
//! - Intake (SLACK req. 38-44): Socket Mode events for DMs, group DMs, mentions, and replies in
//!   threads the account posted in (thread memory: one room per thread, `<channel>:<root ts>`, whose
//!   position is the seen timestamp). Envelopes are acknowledged within 3 s only after durable
//!   admission or a deliberate drop; failed or timed-out admissions remain unacknowledged for Slack
//!   to redeliver. Dedupe uses the message's queue or hand-off record, not a newer room position.
//!   After start and every reconnect, remembered threads, DMs and known group DMs are read from
//!   their positions (200 at most, oldest first), alongside socket reads and durable admission.
//!   Each recovering room waits for its history before hand-off; other rooms keep running.
//!   Transient read failures reconnect; permanent read failures hold only the unreadable room.
//!   Own and bot messages are dropped; a reply whose
//!   channel or root disagrees with where it was read stops that read. Only allowlisted senders are
//!   admitted (owner decision 10: the owner alone by default).
//! - Posts (SLACK req. 45-47): a post answers in the request's thread and records that thread; the
//!   answer must carry the channel and a `digits.digits` timestamp, else it is uncertain. Uploads
//!   allocate a ticket whose URL must be https on exactly `files.slack.com` under Slack's upload path
//!   before any byte is sent. The receipt is `hourglass_flowing_sand`, replaced by
//!   `white_check_mark` once the answer is posted (SLACK req. 48).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use hyper::Method;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as Frame;

use super::http::{self, Base, Kind, Outcome, Policy, Request};
use super::intake::{self, Env, Round, Shared, Stop};
use super::pipeline::{Pipeline, superkit_notice};
use super::superkit::Command;
use super::text::{self, Checks};
use super::{Facts, Inbound, PartOutcome, Relay};
use crate::config::Config;
use crate::config::relays::slack_channel;
use crate::host::Runtime;
use crate::log;
use crate::store::lead::{LeadDone, LeadWrite, SuperkitSource};
use crate::store::relay::{Arrived, PositionRow, QueueRow, RelayWrite, slack_mpim_flag};
use crate::store::{Store, StoreError};
use crate::sys::backoff::Backoff;
use crate::sys::now_ms;

/// The relay's store key.
pub(crate) const NAME: &str = "slack";
const SEEN: &str = "hourglass_flowing_sand";
/// The real Web API; tests use a loopback base instead.
pub(crate) const API: &str = "https://slack.com/api";
/// Answer parts (Slack advises 4,000 characters per message).
const LIMIT: usize = 4000;
const IDENTITY_TIMEOUT: Duration = Duration::from_secs(10);
/// Envelopes are acknowledged within 3 s (SLACK req. 38); admission gets this much of it.
const ADMIT_WITHIN: Duration = Duration::from_millis(2500);
/// The remaining envelope budget: a stalled acknowledgement must not prevent a restart.
const ACK_WITHIN: Duration = Duration::from_millis(500);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const FRAME_MAX: usize = 1024 * 1024;
/// Catch-up reads take this many messages at most per room (SLACK req. 39).
const CATCH_UP_MAX: usize = 200;
/// Largest file uploaded; it is held in memory while it is sent.
pub(crate) const UPLOAD_MAX: u64 = 32 * 1024 * 1024;
/// How long an untagged thread reply whose thread is not recorded waits for posts in flight; well
/// inside [`ADMIT_WITHIN`].
const RECORD_WAIT: Duration = Duration::from_secs(1);
/// Held shared by every post until its thread is recorded (SLACK req. 40-41): the owner can answer a
/// post before its response arrives, and the reply must not be judged before the record exists.
static POSTING: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// A `digits.digits` message timestamp.
pub(crate) fn valid_ts(ts: &str) -> bool {
    ts.split_once('.').is_some_and(|(s, f)| {
        !s.is_empty()
            && !f.is_empty()
            && s.len() <= 12
            && f.len() <= 6
            && s.bytes().all(|b| b.is_ascii_digit())
            && f.bytes().all(|b| b.is_ascii_digit())
    })
}

/// A timestamp as an ordering number: microseconds.
pub(crate) fn ts_seq(ts: &str) -> Option<i64> {
    if !valid_ts(ts) {
        return None;
    }
    let (s, f) = ts.split_once('.')?;
    let micros: i64 = format!("{f:0<6}").parse().ok()?;
    s.parse::<i64>()
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(micros)
}

/// A position as a timestamp again.
fn seq_ts(seq: i64) -> String {
    format!(
        "{}.{:06}",
        seq.div_euclid(1_000_000),
        seq.rem_euclid(1_000_000)
    )
}

/// A room: `<channel>` or `<channel>:<thread root ts>`.
pub(crate) fn room_of(room: &str) -> Option<(&str, Option<&str>)> {
    match room.split_once(':') {
        Some((c, t)) if slack_channel(c) && valid_ts(t) => Some((c, Some(t))),
        None if slack_channel(room) => Some((room, None)),
        _ => None,
    }
}

/// A Web API failure. Never carries a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub(crate) status: Option<u16>,
    /// Slack's error code, or a transport reason.
    pub(crate) why: String,
    pub(crate) uncertain: bool,
}

impl ApiError {
    /// Connection, response and token failures reconnect; they must not hold individual rooms.
    fn retry_catch_up(&self) -> bool {
        self.status
            .is_none_or(|status| matches!(status, 401 | 408 | 429 | 500..=599))
            || UNCERTAIN_ERRORS.contains(&self.why.as_str())
            || matches!(
                self.why.as_str(),
                "ratelimited"
                    | "no success field"
                    | "invalid_auth"
                    | "token_expired"
                    | "token_revoked"
                    | "account_inactive"
                    | "not_authed"
            )
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "HTTP {s}: {}", self.why),
            None => f.write_str(&self.why),
        }
    }
}

/// The two tokens of the token file.
struct Tokens {
    app: String,
    api: String,
}

fn tokens(text: &str) -> Result<Tokens, String> {
    let mut app = None;
    let mut api = None;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        match line.split_once('=') {
            Some(("app", v)) => app = Some(v.trim().to_string()),
            Some(("api", v)) => api = Some(v.trim().to_string()),
            _ => return Err("the Slack token file holds a line that is not app=… or api=…".into()),
        }
    }
    let app = app
        .filter(|t| t.starts_with("xapp-"))
        .ok_or("the Slack token file needs app=xapp-… (the app-level token for Socket Mode)")?;
    let api = api
        .filter(|t| t.starts_with("xoxb-"))
        .ok_or("the Slack token file needs api=xoxb-… (the app's bot token)")?;
    let shape = |t: &str| t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !shape(&app) || !shape(&api) {
        return Err("a Slack token holds characters a token never has".into());
    }
    Ok(Tokens { app, api })
}

/// Percent-encodes a query value.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A Web API client for one account.
pub(crate) struct Api {
    base: Base,
    tokens: Tokens,
    /// Workspace and account, once `auth.test` named them (SLACK-04).
    pub(crate) account: Mutex<Option<(String, String)>>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// Slack errors that leave a write's effect unknown (SLACK req. 46).
const UNCERTAIN_ERRORS: [&str; 5] = [
    "internal_error",
    "fatal_error",
    "request_timeout",
    "service_unavailable",
    "timeout",
];

impl Api {
    /// The client for the current config's token file.
    pub(crate) fn from_config(
        config: &Config,
        config_file: &std::path::Path,
    ) -> Result<Self, String> {
        let path = intake::secret_path(
            config.slack.token_file.as_ref(),
            config_file,
            "slack-tokens",
        );
        let tokens = tokens(&intake::read_secret(&path)?)?;
        // The file as a whole holds a line break, so read_secret could not learn its two tokens.
        for token in [&tokens.app, &tokens.api] {
            crate::sys::secrets::learn(token);
        }
        let base = match &config.slack.api_base {
            Some(b) => b.clone(),
            None => Base::parse(API)?,
        };
        Ok(Self {
            base,
            tokens,
            account: Mutex::new(None),
        })
    }

    fn bearer(token: &str) -> Result<HeaderValue, ApiError> {
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| ApiError {
            status: None,
            why: "the token cannot be sent".into(),
            uncertain: false,
        })
    }

    /// One Web API method: a JSON body (POST) or query arguments (GET).
    async fn call(
        &self,
        method: &str,
        args: &Value,
        kind: Kind,
        app_token: bool,
    ) -> Result<Value, ApiError> {
        let token = if app_token {
            &self.tokens.app
        } else {
            &self.tokens.api
        };
        let mut headers = vec![(AUTHORIZATION, Self::bearer(token)?)];
        let (verb, path, json) = if kind == Kind::Read {
            let query: Vec<String> = args
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| {
                    let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                    format!("{k}={}", encode(&v))
                })
                .collect();
            (Method::GET, format!("/{method}?{}", query.join("&")), None)
        } else {
            headers.push((
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ));
            (
                Method::POST,
                format!("/{method}"),
                Some(args.to_string().into_bytes()),
            )
        };
        let req = Request {
            method: verb,
            path: &path,
            headers,
            json: json.map(Into::into),
            kind,
        };
        let writes = kind != Kind::Read;
        let fail = |status, why: String, uncertain| ApiError {
            status,
            why,
            uncertain,
        };
        match http::call(&self.base, &req, Policy::CHAT, |_| {}).await {
            Outcome::Done(resp) => {
                let v: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                match v.get("ok").and_then(Value::as_bool) {
                    Some(true) => Ok(v),
                    Some(false) => {
                        let code = v.get("error").and_then(Value::as_str).unwrap_or("error");
                        Err(fail(
                            Some(resp.status),
                            code.to_string(),
                            writes && UNCERTAIN_ERRORS.contains(&code),
                        ))
                    }
                    None => Err(fail(Some(resp.status), "no success field".into(), writes)),
                }
            }
            Outcome::Rejected(resp) => Err(fail(Some(resp.status), "refused".into(), false)),
            Outcome::RateLimited(d) => Err(fail(
                Some(429),
                format!("rate limited for {} s", d.as_secs()),
                false,
            )),
            Outcome::Uncertain(why) => Err(fail(None, why, writes)),
            Outcome::Failed(why) => Err(fail(None, why, false)),
        }
    }

    /// `auth.test`: the workspace and the account (SLACK req. 36).
    async fn identity(&self) -> Result<(String, String), ApiError> {
        let v = self
            .call("auth.test", &json!({}), Kind::Read, false)
            .await?;
        let id = |k: &str| {
            v.get(k).and_then(Value::as_str).filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        };
        match (id("team_id"), id("user_id")) {
            (Some(team), Some(user)) => Ok((team.to_string(), user.to_string())),
            _ => Err(ApiError {
                status: None,
                why: "the identity check named no valid workspace and account".into(),
                uncertain: false,
            }),
        }
    }

    /// Posts one message; its timestamp (SLACK req. 45).
    async fn post_message(
        &self,
        channel: &str,
        thread: Option<&str>,
        text: &str,
    ) -> Result<String, ApiError> {
        let mut body = json!({"channel": channel, "text": text, "unfurl_links": false});
        if let (Some(t), Some(map)) = (thread, body.as_object_mut()) {
            map.insert("thread_ts".into(), json!(t));
        }
        let v = self
            .call("chat.postMessage", &body, Kind::Once, false)
            .await?;
        let ts = v.get("ts").and_then(Value::as_str).filter(|t| valid_ts(t));
        let same = v.get("channel").and_then(Value::as_str) == Some(channel);
        match ts {
            Some(ts) if same => Ok(ts.to_string()),
            _ => Err(ApiError {
                status: None,
                why: "the answer named no channel and timestamp".into(),
                uncertain: true,
            }),
        }
    }
}

/// Records a thread the account posted in (SLACK req. 40): its room's position starts at the post;
/// a thread already recorded keeps its older position.
async fn remember(store: &Store, channel: &str, root: &str, posted: &str) -> Result<(), String> {
    let position = ts_seq(posted).ok_or("bad timestamp")?;
    store
        .relay(RelayWrite::Baseline {
            relay: NAME.into(),
            room: format!("{channel}:{root}"),
            position,
            parent: Some(channel.to_string()),
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Whether a thread room is recorded.
async fn recorded(store: &Store, room: &str) -> bool {
    let room = room.to_string();
    store
        .read(|s| s.positions(NAME))
        .await
        .is_ok_and(|p| p.iter().any(|p| p.room == room))
}

/// Posts one message and records its thread (SLACK req. 40, 45): a recording failure keeps the
/// confirmed post. Holds [`POSTING`] throughout, so a reply cannot be judged before its thread is
/// recorded.
async fn post_and_record(
    api: &Api,
    store: &Store,
    channel: &str,
    thread: Option<&str>,
    text: &str,
) -> Result<String, ApiError> {
    let _posting = POSTING.read().await;
    let ts = api.post_message(channel, thread, text).await?;
    if let Err(e) = remember(store, channel, thread.unwrap_or(&ts), &ts).await {
        log::warn("Slack thread not recorded; post kept", &[("error", &e)]);
    }
    Ok(ts)
}

/// A post to a destination `<workspace>/<conversation>` (job events, the board): split, the first
/// part may start or join a thread; every post records its thread. Confirmed timestamps, or the
/// failure with those already confirmed.
pub(crate) async fn send(
    api: &Api,
    store: &Store,
    target: &str,
    thread: Option<&str>,
    text: &str,
    checks: &Checks,
) -> Result<Vec<String>, (Vec<String>, ApiError)> {
    let refuse = |why: String| {
        (
            Vec::new(),
            ApiError {
                status: None,
                why,
                uncertain: false,
            },
        )
    };
    let channel = resolve(api, store, target)
        .await
        .map_err(|e| (Vec::new(), e))?;
    if thread.is_some_and(|t| !valid_ts(t)) {
        return Err(refuse("not a Slack conversation and thread".into()));
    }
    text::check(text, checks)
        .map_err(|e| refuse(format!("refused by the outgoing text checks: {e}")))?;
    let parts = text::split(&text::render_tables(text.trim()), LIMIT)
        .ok_or_else(|| refuse("empty text".into()))?;
    let mut done = Vec::new();
    for part in parts {
        match post_and_record(api, store, channel, thread, &part).await {
            Ok(ts) => done.push(ts),
            Err(e) => return Err((done, e)),
        }
    }
    Ok(done)
}

/// Whether an upload URL may receive bytes (SLACK req. 47): https on exactly `files.slack.com`, no
/// user or password, under Slack's upload path.
pub(crate) fn upload_url_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    authority.eq_ignore_ascii_case("files.slack.com") && path.starts_with("/upload/")
}

/// A destination `<workspace>/<conversation>` (SLACK-04), such as `T0123/C0456`.
pub(crate) fn destination(target: &str) -> Option<(&str, &str)> {
    let (team, channel) = target.split_once('/')?;
    (team.starts_with('T') && crate::config::relays::slack_id(team) && slack_channel(channel))
        .then_some((team, channel))
}

/// The conversation of `target`, once its workspace is this hub's Slack account's: the one the
/// intake bound at its identity check, else what `auth.test` names now. Another workspace is refused
/// before any post or upload request (SLACK-04).
pub(crate) async fn resolve<'a>(
    api: &Api,
    store: &Store,
    target: &'a str,
) -> Result<&'a str, ApiError> {
    let refuse = |why: String| ApiError {
        status: None,
        why,
        uncertain: false,
    };
    let (team, channel) = destination(target)
        .ok_or_else(|| refuse("not a Slack destination <workspace>/<conversation>".into()))?;
    let bound = store
        .read(|r| r.binding(NAME))
        .await
        .map_err(|e| refuse(format!("the Slack binding is unreadable: {e}")))?
        .and_then(|b| b.split_once('/').map(|(t, _)| t.to_string()));
    let own = match bound {
        Some(t) => t,
        None => api.identity().await?.0,
    };
    if own == team {
        Ok(channel)
    } else {
        Err(refuse(format!(
            "{team} is not the workspace of this Slack account; nothing was sent"
        )))
    }
}

/// Uploads a file into a conversation (SLACK req. 47); the file ID.
pub(crate) async fn upload(
    api: &Api,
    store: &Store,
    target: &str,
    thread: Option<&str>,
    name: &str,
    bytes: Vec<u8>,
) -> Result<String, ApiError> {
    let refuse = |why: &str| ApiError {
        status: None,
        why: why.to_string(),
        uncertain: false,
    };
    let channel = resolve(api, store, target).await?;
    if thread.is_some_and(|t| !valid_ts(t)) {
        return Err(refuse("not a Slack conversation and thread"));
    }
    if bytes.is_empty()
        || bytes.len() as u64 > UPLOAD_MAX
        || name.trim().is_empty()
        || name.len() > 255
    {
        return Err(refuse("the file must be 1 byte to 32 MiB with a name"));
    }
    let ticket = api
        .call(
            "files.getUploadURLExternal",
            &json!({"filename": name, "length": bytes.len().to_string()}),
            Kind::Read,
            false,
        )
        .await?;
    let file = ticket
        .get("file_id")
        .and_then(Value::as_str)
        .filter(|f| {
            f.len() > 1
                && f.starts_with('F')
                && f.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
        .ok_or_else(|| refuse("the upload ticket named no valid file ID"))?
        .to_string();
    let url = ticket
        .get("upload_url")
        .and_then(Value::as_str)
        .filter(|u| upload_url_ok(u))
        .ok_or_else(|| {
            refuse("the upload URL is not https://files.slack.com/upload/…; nothing was sent")
        })?;
    transfer(api, url, bytes).await?;
    let mut body = json!({"files": [{"id": file, "title": name}], "channel_id": channel});
    if let (Some(t), Some(map)) = (thread, body.as_object_mut()) {
        map.insert("thread_ts".into(), json!(t));
    }
    let done = api
        .call("files.completeUploadExternal", &body, Kind::Once, false)
        .await?;
    let listed = done
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|f| {
            f.iter()
                .any(|x| x.get("id").and_then(Value::as_str) == Some(file.as_str()))
        });
    if listed {
        Ok(file)
    } else {
        Err(ApiError {
            status: None,
            why: "the completion did not list the file".into(),
            uncertain: true,
        })
    }
}

/// Sends the file bytes to a checked upload URL; a loopback API base (tests) stands in for
/// files.slack.com.
async fn transfer(api: &Api, url: &str, bytes: Vec<u8>) -> Result<(), ApiError> {
    let refuse = |why: String| ApiError {
        status: None,
        why,
        uncertain: false,
    };
    let path = url.strip_prefix("https://files.slack.com").unwrap_or("/");
    let base = if api.base.is_loopback() {
        api.base.clone()
    } else {
        Base::parse("https://files.slack.com").map_err(refuse)?
    };
    let req = Request {
        method: Method::POST,
        path,
        headers: vec![(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        )],
        json: Some(bytes.into()),
        kind: Kind::Once,
    };
    match http::call(&base, &req, Policy::TRANSFER, |_| {}).await {
        Outcome::Done(resp) if resp.status == 200 => Ok(()),
        Outcome::Done(resp) | Outcome::Rejected(resp) => Err(ApiError {
            status: Some(resp.status),
            why: "the upload was not taken".into(),
            uncertain: false,
        }),
        Outcome::Uncertain(why) => Err(ApiError {
            status: None,
            why,
            uncertain: true,
        }),
        Outcome::RateLimited(_) | Outcome::Failed(_) => {
            Err(refuse("the upload was not sent".into()))
        }
    }
}

/// The Slack side of the relay trait.
pub(crate) struct SlackRelay {
    pub(crate) api: Arc<Api>,
    store: Store,
    owner: String,
    mention: String,
    checks: Checks,
    shared: Arc<Shared>,
    /// Cleared when the app lacks the reactions scope (SLACK req. 48).
    receipts: AtomicBool,
}

impl SlackRelay {
    /// Adds (`reactions.add`) or removes (`reactions.remove`) the reaction `name` on an admitted
    /// message when the app has the reactions scope (SLACK req. 48); one already there, or already
    /// gone, counts as done.
    async fn react(
        &self,
        method: &str,
        room: &str,
        message: &str,
        name: &str,
    ) -> Result<(), String> {
        if !self.receipts.load(Ordering::Acquire) {
            return Ok(());
        }
        let (channel, _) = room_of(room).ok_or("bad room")?;
        let body = json!({"channel": channel, "timestamp": message, "name": name});
        match self.api.call(method, &body, Kind::Idempotent, false).await {
            Ok(_) => Ok(()),
            Err(e) if e.why == "already_reacted" || e.why == "no_reaction" => Ok(()),
            Err(e) if e.why == "missing_scope" || e.why == "not_allowed_token_type" => {
                self.receipts.store(false, Ordering::Release);
                self.shared.set(|h| {
                    h.last_error = Some("seen marks skipped: the app lacks reactions:write".into());
                });
                log::warn("Slack seen marks skipped: no reactions scope", &[]);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

impl Relay for SlackRelay {
    const NAME: &'static str = NAME;
    const REPEATABLE: bool = false;
    const LIVE_ONCE: bool = false;
    const REFUSED_FALLBACK: bool = false;
    const POSITION_DEDUPE: bool = false;

    fn parts(&self, answer: &str) -> Result<Vec<String>, String> {
        let answer = answer.trim();
        text::check(answer, &self.checks)
            .map_err(|e| format!("refused by the outgoing text checks: {e}"))?;
        text::split(&text::render_tables(answer), LIMIT).ok_or_else(|| "empty answer".into())
    }

    fn nonce(&self, room: &str, source: &str, index: usize) -> String {
        format!("{room}/{source}/{index}")
    }

    /// The message's `ts`.
    fn sent_ms(&self, row: &QueueRow) -> Option<i64> {
        let m: Value = serde_json::from_str(&row.raw).ok()?;
        ts_seq(m.get("ts")?.as_str()?).map(|micros| micros / 1000)
    }

    fn normalise(&self, row: &QueueRow) -> Result<Inbound, String> {
        let m: Value = serde_json::from_str(&row.raw).map_err(|e| e.to_string())?;
        let text = m
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attachments: Vec<String> = m
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|f| {
                let id = f.get("id").and_then(Value::as_str).unwrap_or("?");
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                match f.get("size").and_then(Value::as_i64) {
                    Some(n) => format!("file {id} {name} ({n} bytes)"),
                    None => format!("file {id} {name}"),
                }
            })
            .collect();
        Ok(Inbound {
            room: row.room.clone(),
            parent: row.parent.clone(),
            message: row.message.clone(),
            seq: row.seq,
            reply_to: None,
            plain: attachments.is_empty(),
            authenticated_owner: m.get("user").and_then(Value::as_str) == Some(self.owner.as_str())
                && m.get("bot_id").is_none(),
            // Live `message_changed` events are dropped; history returns the edited message.
            edited: m.get("edited").is_some_and(|edit| !edit.is_null()),
            stable: format!("{}|{text}|{attachments:?}", row.message),
            text,
            data: Vec::new(),
            attachments,
        })
    }

    fn control_text<'a>(&self, _row: &QueueRow, text: &'a str) -> Option<&'a str> {
        Some(
            text.trim_start()
                .strip_prefix(self.mention.as_str())
                .unwrap_or(text),
        )
    }

    /// A request at the top of a channel is answered in its own thread, every part and every
    /// later turn; the first part there still counts as the linked reply.
    fn answer_room(
        &self,
        room: &str,
        source: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send {
        std::future::ready(Ok(match room_of(room) {
            Some((channel, None)) if valid_ts(source) => Some(format!("{channel}:{source}")),
            _ => None,
        }))
    }

    async fn post(
        &self,
        room: &str,
        reply_to: Option<&str>,
        text: &str,
        _nonce: &str,
    ) -> PartOutcome {
        let Some((channel, thread_ts)) = room_of(room) else {
            return PartOutcome::Rejected("bad room".into());
        };
        // An answer goes into the request's thread: the room's root, else under the request.
        let thread = thread_ts.or(reply_to.filter(|t| valid_ts(t)));
        match post_and_record(&self.api, &self.store, channel, thread, text).await {
            Ok(ts) => PartOutcome::Posted {
                id: ts,
                linked: thread.is_some(),
            },
            Err(e) if e.why == "thread_not_found" || e.why == "message_not_found" => {
                PartOutcome::SourceGone
            }
            Err(e) if e.uncertain => PartOutcome::Uncertain(e.to_string()),
            Err(e) => PartOutcome::Rejected(e.to_string()),
        }
    }

    async fn seen(&self, room: &str, message: &str) -> Result<(), String> {
        self.react("reactions.add", room, message, SEEN).await
    }

    /// Add the check mark before removing the hourglass.
    async fn done(&self, room: &str, message: &str) -> Result<(), String> {
        self.react("reactions.add", room, message, "white_check_mark")
            .await?;
        self.react("reactions.remove", room, message, SEEN)
            .await
            .map_err(|e| format!("the seen mark was not removed: {e}"))
    }

    fn typing(&self, _room: &str) -> impl Future<Output = Result<(), String>> + Send {
        std::future::ready(Err("Slack shows no typing for answers".into()))
    }

    async fn facts(&self, room: &str) -> Result<Facts, String> {
        let (channel, thread_ts) = room_of(room).ok_or("bad room")?;
        if let Some(root) = thread_ts {
            return Ok(Facts {
                name: Some(format!("thread {root}")),
                topic: None,
                dm: false,
            });
        }
        let v = self
            .api
            .call(
                "conversations.info",
                &json!({"channel": channel}),
                Kind::Read,
                false,
            )
            .await
            .map_err(|e| e.to_string())?;
        let c = v.get("channel").cloned().unwrap_or(Value::Null);
        Ok(Facts {
            name: c.get("name").and_then(Value::as_str).map(str::to_string),
            topic: c
                .get("topic")
                .and_then(|t| t.get("value"))
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string),
            dm: c.get("is_im").and_then(Value::as_bool) == Some(true),
        })
    }
}

/// The supervised Slack intake task.
pub(crate) async fn run<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let off = |c: &Config| (!c.slack.intake()).then(|| "set [slack] owner to start intake".into());
    let (task, stop) = (Arc::clone(&shared), shutdown.clone());
    let events = Arc::clone(&env.events);
    intake::supervise(
        NAME,
        shared,
        env.config.clone(),
        shutdown,
        events,
        off,
        move |config| {
            let (shared, env, stop) = (Arc::clone(&task), Arc::clone(&env), stop.clone());
            async move { start(shared, env, config, stop).await }
        },
    )
    .await
}

async fn start<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    config: Arc<Config>,
    shutdown: watch::Receiver<bool>,
) -> Stop {
    let settings = config.slack.clone();
    let Some(owner) = settings.owner.clone() else {
        return Stop::Fatal("no owner configured".into());
    };
    shared.set(|h| h.owner = Some(owner.clone()));
    let api = match Api::from_config(&config, &env.config_file) {
        Ok(api) => Arc::new(api),
        Err(e) => return Stop::Fatal(e),
    };
    let (team, account) = match tokio::time::timeout(IDENTITY_TIMEOUT, api.identity()).await {
        Ok(Ok(id)) => id,
        Ok(Err(e))
            if e.why == "invalid_auth" || e.why == "not_authed" || e.why == "token_revoked" =>
        {
            return Stop::Fatal(format!("the Slack token was refused ({})", e.why));
        }
        Ok(Err(e)) => return Stop::Retry(format!("identity check: {e}")),
        Err(_) => {
            shared.set(|h| h.state = "unhealthy".into());
            return Stop::Retry("identity check: no answer within 10 s".into());
        }
    };
    *api.account.lock().unwrap_or_else(PoisonError::into_inner) =
        Some((team.clone(), account.clone()));
    if let Err(stop) = intake::bind(&env.store, NAME, &format!("{team}/{account}"), &owner).await {
        return stop;
    }
    shared.set(|h| {
        h.bot = Some(format!("{team}/{account}"));
        h.reason = None;
        h.state = "connecting".into();
    });
    let relay = Arc::new(SlackRelay {
        api: Arc::clone(&api),
        store: env.store.clone(),
        owner,
        mention: format!("<@{account}>"),
        checks: config.outgoing.clone(),
        shared: Arc::clone(&shared),
        receipts: AtomicBool::new(true),
    });
    let pipeline = Arc::new(Pipeline::new(relay, env.parts(&shutdown), &shared));
    let round = Arc::new(Round::new(
        pipeline,
        env.store.clone(),
        Arc::clone(&env.lead),
    ));
    // A queue retained across restart must not overtake history either.
    round.recovering(None).await;
    let socket = Socket {
        api,
        team,
        account,
        senders: settings.senders(),
        shared: Arc::clone(&shared),
        round: Arc::clone(&round),
        store: env.store.clone(),
        loopback: settings.api_base.as_ref().is_some_and(Base::is_loopback),
    };
    round
        .serve(
            |stop| socket.run(stop),
            env.config.clone(),
            |c| c.slack.clone(),
            &shared,
            shutdown,
        )
        .await
}

/// Where a Socket Mode URL may point: Slack's own hosts, or loopback when the API base is loopback.
fn socket_url(url: &str, loopback: bool) -> Option<(bool, String, u16)> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else {
        (false, url.strip_prefix("ws://")?)
    };
    let authority = rest.split(['/', '?']).next()?;
    if authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_ascii_lowercase(), p.parse().ok()?),
        None => (authority.to_ascii_lowercase(), if tls { 443 } else { 80 }),
    };
    let is_loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let ok = if loopback {
        is_loopback
    } else {
        tls && (host == "slack.com" || host.ends_with(".slack.com"))
    };
    ok.then_some((tls, host, port))
}

/// Acknowledges an admitted or dropped envelope. On failure the caller drops the connection,
/// keeping the admitted message even if Slack has to redeliver its envelope.
async fn acknowledge(
    ws: &mut http::WebSocket,
    envelope: &str,
    text: Option<&str>,
) -> Result<(), String> {
    let ack = match text {
        Some(text) => {
            json!({"envelope_id": envelope, "payload": {"response_type": "ephemeral", "text": text}})
        }
        None => json!({"envelope_id": envelope}),
    };
    match tokio::time::timeout(ACK_WITHIN, ws.send(Frame::text(ack.to_string()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("acknowledgement not sent: {e}")),
        Err(_) => Err("acknowledgement not sent within 500 ms".into()),
    }
}

/// Why one Socket Mode connection ended.
enum Down {
    Again(String),
    Fatal(String),
    Shutdown,
}

/// The Socket Mode connection and its catch-up reads.
struct Socket<T: Runtime> {
    api: Arc<Api>,
    team: String,
    account: String,
    senders: Vec<String>,
    shared: Arc<Shared>,
    round: Arc<Round<SlackRelay, T>>,
    store: Store,
    loopback: bool,
}

impl<T: Runtime> Socket<T> {
    async fn run(self, mut shutdown: watch::Receiver<bool>) -> Stop {
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        loop {
            let started = Instant::now();
            let down = self.connect(&mut shutdown).await;
            match down {
                Down::Shutdown => return Stop::Shutdown,
                Down::Fatal(why) => return Stop::Fatal(why),
                Down::Again(why) => {
                    log::info("Slack socket reconnecting", &[("reason", &why)]);
                    self.shared.set(|h| {
                        h.state = "connecting".into();
                        h.caught_up = false;
                        h.last_error = Some(why);
                    });
                }
            }
            backoff.reset_after(started.elapsed(), Duration::from_secs(60));
            let wait = backoff.next_delay();
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = shutdown.changed() => return Stop::Shutdown,
            }
        }
    }

    /// Opens one Socket Mode connection; a halt wins over each step.
    async fn open(&self, shutdown: &mut watch::Receiver<bool>) -> Result<http::WebSocket, Down> {
        if *shutdown.borrow() {
            return Err(Down::Shutdown);
        }
        let args = json!({});
        let opened = tokio::select! {
            biased;
            _ = shutdown.changed() => return Err(Down::Shutdown),
            opened = self.api.call("apps.connections.open", &args, Kind::Once, true) => match opened {
                Ok(v) => v,
                Err(e) if e.why == "invalid_auth" || e.why == "not_authed" => {
                    return Err(Down::Fatal("the app-level token was refused".into()));
                }
                Err(e) => return Err(Down::Again(format!("opening the socket: {e}"))),
            },
        };
        let Some(url) = opened.get("url").and_then(Value::as_str) else {
            return Err(Down::Again("no socket URL".into()));
        };
        let Some((tls, host, port)) = socket_url(url, self.loopback) else {
            return Err(Down::Fatal("the socket URL is not Slack's".into()));
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => Err(Down::Shutdown),
            connected = http::websocket(tls, &host, port, url, FRAME_MAX) => connected.map_err(Down::Again),
        }
    }

    async fn connect(&self, shutdown: &mut watch::Receiver<bool>) -> Down {
        self.round.recovering(None).await;
        let mut ws = match self.open(shutdown).await {
            Ok(ws) => ws,
            Err(down) => return down,
        };
        let established = Instant::now();
        let mut greeted = false;
        let mut catching_up = false;
        // Completed or permanently held rooms release their catch-up fence. A transient error
        // keeps unread rooms fenced until the next connection resets the scope.
        let catch_up = self.catch_up();
        tokio::pin!(catch_up);
        loop {
            // Stop only between frames: a read envelope must finish admission and its ack before
            // an intake restart can replace this socket. A pending halt wins over the next frame.
            // Catch-up has no envelope to acknowledge; a halt drops it and the next intake reads
            // again from the saved positions.
            let frame = tokio::select! {
                biased;
                _ = shutdown.changed() => return Down::Shutdown,
                result = &mut catch_up, if catching_up => {
                    catching_up = false;
                    match result {
                        Ok(()) => {
                            self.shared.catch_up_latency.record(established.elapsed());
                            self.shared.set(|h| h.caught_up = true);
                        }
                        Err(e) => return Down::Again(format!("catch-up read: {e}")),
                    }
                    continue;
                }
                incoming = ws.next() => match incoming {
                    Some(Ok(f)) => f,
                    Some(Err(e)) => return Down::Again(format!("socket read: {e}")),
                    None => return Down::Again("socket closed".into()),
                },
            };
            let read_at = Instant::now();
            let text = match frame {
                Frame::Text(t) => t.to_string(),
                Frame::Close(_) => return Down::Again("socket closed".into()),
                _ => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match v.get("type").and_then(Value::as_str) {
                Some("hello") => {
                    self.shared.set(|h| {
                        h.state = "connected".into();
                        h.connected_ms = Some(now_ms());
                        h.reason = None;
                    });
                    if !greeted {
                        greeted = true;
                        catching_up = true;
                    }
                }
                Some("disconnect") => {
                    let reason = v.get("reason").and_then(Value::as_str).unwrap_or("asked");
                    return Down::Again(format!("Slack asked to reconnect ({reason})"));
                }
                _ => {}
            }
            let Some(envelope) = v.get("envelope_id").and_then(Value::as_str) else {
                continue;
            };
            let Ok(reply) = self.admit_envelope(&v, read_at).await else {
                continue;
            };
            if let Err(e) = acknowledge(&mut ws, envelope, reply.as_deref()).await {
                return Down::Again(e);
            }
        }
    }

    /// Returns a response to acknowledge, or leaves a failed admission eligible for redelivery.
    async fn admit_envelope(
        &self,
        envelope: &Value,
        read_at: Instant,
    ) -> Result<Option<String>, ()> {
        match envelope.get("type").and_then(Value::as_str) {
            Some("events_api") => {
                if let Some(event) = envelope.get("payload").and_then(|p| p.get("event"))
                    && !matches!(
                        tokio::time::timeout(ADMIT_WITHIN, self.event(event, read_at)).await,
                        Ok(true)
                    )
                {
                    return Err(());
                }
                Ok(None)
            }
            Some("slash_commands")
                if envelope
                    .get("accepts_response_payload")
                    .and_then(Value::as_bool)
                    == Some(true) =>
            {
                let reply =
                    tokio::time::timeout(ADMIT_WITHIN, self.slash_command(envelope, now_ms()))
                        .await
                        .map_err(|_| ())?;
                reply.transpose().map_err(|e| {
                    log::warn(
                        "Slack command admission failed",
                        &[("error", &e.to_string())],
                    );
                })
            }
            _ => Ok(None),
        }
    }

    /// A native `/superkit` configured on the Slack app is delivered on the authenticated socket.
    /// Its short-lived Slack trigger ID is independent of the envelope's delivery attempts.
    async fn slash_command(
        &self,
        envelope: &Value,
        received_ms: i64,
    ) -> Option<Result<String, StoreError>> {
        let envelope_id = envelope
            .get("envelope_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 512)?;
        let payload = envelope.get("payload")?;
        let field = |key| payload.get(key).and_then(Value::as_str);
        if field("command") != Some("/superkit") || field("team_id") != Some(self.team.as_str()) {
            return None;
        }
        let room = field("channel_id").filter(|c| slack_channel(c))?;
        let id = field("trigger_id").filter(|s| {
            !s.is_empty()
                && s.len() <= 512
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })?;
        let user = field("user_id")?;
        let command = if user == self.round.pipeline.relay.owner.as_str() {
            Command::arguments(field("text").unwrap_or(""))
        } else {
            Command::OwnerOnly
        };
        intake::touched(&self.shared);
        let language = self.round.pipeline.core.superkit_language();
        let Command::Set(enabled) = command else {
            return Some(Ok(superkit_notice(command, language).into()));
        };
        // Slack's documented slash envelope has neither an issue timestamp nor retry metadata.
        // The writer uses the first observation of its opaque IDs; an envelope marked as a retry
        // cannot supply a new admission time, and a known trigger or envelope is never re-admitted.
        let first = envelope
            .get("retry_attempt")
            .is_none_or(|n| n.as_u64() == Some(0))
            && envelope
                .get("retry_reason")
                .is_none_or(|why| why.as_str() == Some(""));
        Some(
            self.store
                .lead(LeadWrite::SlackSuperkit {
                    source: SuperkitSource {
                        relay: NAME.into(),
                        room: room.into(),
                        message: id.into(),
                    },
                    envelope_id: envelope_id.into(),
                    first_received_ms: first.then_some(received_ms),
                    enabled,
                })
                .await
                .map(|done| match done {
                    LeadDone::Done => superkit_notice(command, language).into(),
                    LeadDone::Refused(why) => why,
                    LeadDone::Count(_) => "the store did not confirm the Superkit setting".into(),
                }),
        )
    }

    /// One live event: gate, then the durable queue (SLACK req. 41-44). True means safe to ack.
    async fn event(&self, e: &Value, read_at: Instant) -> bool {
        intake::touched(&self.shared);
        let kind = e.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("message" | "app_mention")) {
            return true;
        }
        let Some(channel) = e
            .get("channel")
            .and_then(Value::as_str)
            .filter(|c| slack_channel(c))
        else {
            return true;
        };
        let channel_type = e.get("channel_type").and_then(Value::as_str);
        let direct = matches!(channel_type, Some("im" | "mpim")) || channel.starts_with('D');
        self.take(channel, e, direct, read_at).await
    }

    /// Admits an allowlisted human's message addressed to the account, or a reply in a remembered
    /// thread; anything else is dropped before any receipt (SLACK req. 41-44). False means retry.
    async fn take(&self, channel: &str, m: &Value, direct: bool, read_at: Instant) -> bool {
        let subtype = m.get("subtype").and_then(Value::as_str);
        if subtype.is_some_and(|s| s != "file_share" && s != "thread_broadcast") {
            return true;
        }
        let user = m.get("user").and_then(Value::as_str).unwrap_or("");
        if m.get("bot_id").is_some()
            || user == self.account
            || !self.senders.iter().any(|s| s == user)
        {
            return true;
        }
        let Some(ts) = m.get("ts").and_then(Value::as_str).filter(|t| valid_ts(t)) else {
            return true;
        };
        let thread_ts = m
            .get("thread_ts")
            .and_then(Value::as_str)
            .filter(|t| valid_ts(t) && *t != ts);
        let room = match thread_ts {
            Some(r) => format!("{channel}:{r}"),
            None => channel.to_string(),
        };
        let mention = m
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains(&format!("<@{}>", self.account)));
        let remembered = match thread_ts {
            Some(_) if !(direct || mention) => {
                if recorded(&self.store, &room).await {
                    true
                } else {
                    // The owner may answer a post before its thread is recorded: wait for the posts
                    // in flight, then look again.
                    let _ = tokio::time::timeout(RECORD_WAIT, POSTING.write()).await;
                    recorded(&self.store, &room).await
                }
            }
            _ => false,
        };
        if !(direct || mention || remembered) {
            return true;
        }
        let Some(seq) = ts_seq(ts) else {
            return true;
        };
        let parent = thread_ts.map(|_| channel.to_string());
        match self
            .round
            .arrive(&room, ts, seq, parent.as_deref(), m.to_string(), read_at)
            .await
        {
            Ok(Arrived::Full) => {
                log::warn("Slack queue full", &[("message", &ts)]);
                false
            }
            Ok(Arrived::Queued | Arrived::Duplicate | Arrived::Handled) => true,
            Err(e) => {
                log::warn("Slack owner message not queued", &[("error", &e)]);
                false
            }
        }
    }

    /// Reads remembered threads and known direct conversations from their positions (SLACK req.
    /// 39, 43). Use the same selected rooms for both the recovery fence and the reads.
    async fn catch_up(&self) -> Result<(), String> {
        let (threads, positions) = self
            .store
            .read(|r| {
                let positions = r.positions(NAME)?;
                let threads = positions.iter().filter(|p| p.room.contains(':')).count();
                let mut recovering = Vec::new();
                for p in positions.into_iter().filter(|p| p.held.is_none()) {
                    let Some((channel, root)) = room_of(&p.room) else {
                        continue;
                    };
                    if root.is_some()
                        || channel.starts_with('D')
                        || r.flag(NAME, &slack_mpim_flag(channel))?
                    {
                        recovering.push(p);
                    }
                }
                Ok((threads, recovering))
            })
            .await
            .map_err(|e| e.to_string())?;
        self.shared.set(|h| h.followed_threads = threads);
        self.round
            .recovering(Some(positions.iter().map(|p| p.room.clone()).collect()))
            .await;
        for p in &positions {
            self.catch_up_room(p).await?;
            self.round.recovered(&p.room).await;
        }
        Ok(())
    }

    /// A permanent read error holds only this room; transient errors leave its catch-up pending.
    async fn catch_up_room(&self, p: &PositionRow) -> Result<(), String> {
        let Some((channel, root)) = room_of(&p.room) else {
            return Ok(());
        };
        let oldest = seq_ts(p.position);
        let (method, args) = match root {
            Some(root) => (
                "conversations.replies",
                json!({"channel": channel, "ts": root, "oldest": oldest, "limit": CATCH_UP_MAX}),
            ),
            // Only positively classified direct rooms were selected in catch_up.
            None => (
                "conversations.history",
                json!({"channel": channel, "oldest": oldest, "limit": CATCH_UP_MAX}),
            ),
        };
        let v = match self.api.call(method, &args, Kind::Read, false).await {
            Ok(v) => v,
            Err(e) if e.retry_catch_up() => return Err(format!("{}: {e}", p.room)),
            Err(e) => {
                let reason = format!("catch-up read: {e}");
                self.store
                    .relay(RelayWrite::Hold {
                        relay: NAME.into(),
                        room: p.room.clone(),
                        reason: Some(reason.clone()),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                log::warn(
                    "Slack catch-up room held",
                    &[("room", &p.room), ("error", &e)],
                );
                self.shared.set(|h| h.last_error = Some(reason));
                return Ok(());
            }
        };
        let mut messages: Vec<Value> = v
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        messages.retain(|m| {
            m.get("ts")
                .and_then(Value::as_str)
                .and_then(ts_seq)
                .is_some_and(|s| s > p.position)
        });
        messages.sort_by_key(|m| m.get("ts").and_then(Value::as_str).and_then(ts_seq));
        messages.truncate(CATCH_UP_MAX);
        // A reply whose stated channel or root disagrees stops this read (SLACK req. 43).
        // Group-DM history normally has no channel_type; explicit contrary metadata must not
        // turn a private channel's messages into direct messages.
        let consistent = messages.iter().all(|m| {
            let ch = m.get("channel").and_then(Value::as_str);
            let rt = m.get("thread_ts").and_then(Value::as_str);
            ch.is_none_or(|c| c == channel)
                && root.is_none_or(|r| rt == Some(r))
                && (root.is_some()
                    || channel.starts_with('D')
                    || m.get("channel_type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "mpim"))
        });
        if !consistent {
            log::warn(
                "Slack read stopped: inconsistent message data",
                &[("room", &p.room)],
            );
            return Ok(());
        }
        let now = Instant::now();
        for m in &messages {
            self.take(channel, m, root.is_none(), now).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::task::Poll;

    use crate::host::headless::Headless;
    use crate::host::lead::{Events, Factory, Lead};
    use crate::relay::pipeline::Parts;
    use crate::store::WriterHandle;
    use crate::sys::fs::tests::Scratch;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// A real arrival queue, without starting the lead or draining a round.
    fn socket(base: Base) -> (Socket<Headless>, WriterHandle, Scratch) {
        let (store, writer, dir) = crate::store::tests::open_temp("slack-halt");
        let config = watch::channel(Arc::new(Config::default())).1;
        let omp = crate::omp::Omp::new();
        let make = || -> Factory<Headless> {
            Box::new(|_, _, _| panic!("socket tests must not start a session"))
        };
        let events: Events = Arc::new(|_| panic!("socket tests must not emit lead events"));
        let lead = Lead::new(crate::host::lead::Env {
            config: config.clone(),
            omp: Arc::clone(&omp),
            bridge_link: Arc::new(crate::omp::extension::check),
            events: Arc::clone(&events),
            store: store.clone(),
            state_dir: dir.to_path_buf(),
            make: make(),
        });
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("socket tests must not call Discord")),
        ));
        let live = Arc::clone(&lead);
        let lanes = crate::lanes::Lanes::new(crate::lanes::Env {
            config: config.clone(),
            omp,
            store: store.clone(),
            event_stream: crate::jobs::Stream::new(
                store.clone(),
                Arc::new(tokio::sync::Notify::new()),
            ),
            state_dir: dir.to_path_buf(),
            events: Arc::clone(&events),
            make: make(),
            bridge_link: Arc::new(crate::omp::extension::check),
            lead_live: Arc::new(move || live.snapshot().is_some()),
            lead_nudge: Arc::new(|| panic!("socket tests must not nudge the lead")),
            threads,
        });
        let api = Arc::new(Api {
            base,
            tokens: Tokens {
                app: "xapp-test".into(),
                api: "xoxb-test".into(),
            },
            account: Mutex::new(None),
        });
        let shared = Arc::new(Shared::default());
        let relay = Arc::new(SlackRelay {
            api: Arc::clone(&api),
            store: store.clone(),
            owner: "U0OWNER".into(),
            mention: "<@U0SELF>".into(),
            checks: Checks::default(),
            shared: Arc::clone(&shared),
            receipts: AtomicBool::new(true),
        });
        let pipeline = Arc::new(Pipeline::new(
            relay,
            Parts {
                store: store.clone(),
                lead: Arc::clone(&lead),
                lanes,
                spill_dir: dir.join("spill"),
                events,
                config,
                stop: watch::channel(false).1,
            },
            &shared,
        ));
        let socket = Socket {
            api,
            team: "T0TEAM".into(),
            account: "U0SELF".into(),
            senders: vec!["U0OWNER".into()],
            shared,
            round: Arc::new(Round::new(pipeline, store.clone(), lead)),
            store,
            loopback: true,
        };
        (socket, writer, dir)
    }

    /// Answers apps.connections.open, then accepts its socket without completing the handshake.
    async fn open_socket(listener: &TcpListener) -> TcpStream {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut args = [0; 2];
        stream.read_exact(&mut args).await.unwrap();
        assert_eq!(&args, b"{}");
        let response =
            json!({"ok": true, "url": format!("ws://{}/link", listener.local_addr().unwrap())})
                .to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(stream);
        listener.accept().await.unwrap().0
    }

    #[tokio::test]
    async fn a_slack_superkit_retry_cannot_replace_a_newer_setting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        let store = socket.store.clone();
        let newer = now_ms() - 100;
        assert_eq!(
            store
                .lead(LeadWrite::Superkit {
                    source: SuperkitSource {
                        relay: "discord".into(),
                        room: "room".into(),
                        message: "newer-command".into(),
                    },
                    sent_ms: newer,
                    enabled: true,
                    cited: false,
                })
                .await
                .unwrap(),
            LeadDone::Done
        );
        let mut envelope = json!({
            "type": "slash_commands", "accepts_response_payload": true, "envelope_id": "original",
            "payload": {"team_id": "T0TEAM", "channel_id": "C1", "user_id": "U0OWNER",
                "command": "/superkit", "trigger_id": "superseded.1.hash", "text": "off"}
        });
        let original = socket
            .slash_command(&envelope, newer - 1)
            .await
            .unwrap()
            .unwrap();
        assert!(original.contains("superseded"), "{original}");

        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let exchange = async {
                let mut ws = tokio_tungstenite::accept_async(open_socket(&listener).await)
                    .await
                    .unwrap();
                for (id, trigger, attempt, setting, reply) in [
                    (
                        "retry",
                        "old.1.hash",
                        Some(1),
                        "on",
                        Some("could not order"),
                    ),
                    (
                        "retry-as-first",
                        "old.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    (
                        "new-envelope",
                        "superseded.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    (
                        "original",
                        "different-trigger.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    ("first", "new.1.hash", None, "off", None),
                ] {
                    envelope["envelope_id"] = json!(id);
                    envelope["payload"]["trigger_id"] = json!(trigger);
                    if let Some(attempt) = attempt {
                        envelope["retry_attempt"] = json!(attempt);
                    } else {
                        envelope.as_object_mut().unwrap().remove("retry_attempt");
                    }
                    ws.send(Frame::text(envelope.to_string())).await.unwrap();
                    let ack = ws.next().await.unwrap().unwrap();
                    let ack: Value = serde_json::from_str(ack.to_text().unwrap()).unwrap();
                    assert_eq!(ack["envelope_id"], id);
                    assert_eq!(ack["payload"]["response_type"], "ephemeral");
                    if let Some(reply) = reply {
                        let text = ack["payload"]["text"].as_str().unwrap();
                        assert!(text.contains(reply), "{ack}");
                    }
                    let saved = store.read(|r| r.meta("superkit.enabled")).await.unwrap();
                    assert_eq!(saved.as_deref(), Some(setting), "{id}: {ack}");
                }
                halt.send(true).unwrap();
            };
            tokio::select! {
                _ = &mut run => panic!("socket stopped before answering the commands"),
                result = tokio::time::timeout(Duration::from_secs(5), exchange) => result.unwrap(),
            }
            assert!(matches!((&mut run).await, Stop::Shutdown));
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_halt_finishes_the_read_envelope_before_stopping() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        let shared = Arc::clone(&socket.shared);
        let store = socket.store.clone();
        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let mut ws = tokio::select! {
                _ = &mut run => panic!("socket stopped before connecting"),
                ws = async {
                    tokio_tungstenite::accept_async(open_socket(&listener).await).await
                } => ws.unwrap(),
            };
            // An untagged reply waits for a post's thread record, just as it does while the
            // Web API response to a post is still in flight.
            let posting = POSTING.read().await;
            tokio::time::pause();
            for (id, event) in [
                (
                    "read",
                    json!({"type": "message", "channel": "C1", "user": "U0OWNER",
                    "ts": "2.000001", "thread_ts": "1.000001", "text": "reply"}),
                ),
                (
                    "next",
                    json!({"type": "message", "channel": "D1", "user": "U0OWNER",
                    "ts": "3.000001", "text": "must wait for the next intake"}),
                ),
            ] {
                let envelope = json!({"type": "events_api", "envelope_id": id,
                    "payload": {"event": event}});
                ws.send(Frame::text(envelope.to_string())).await.unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(
                    poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                if shared.health().last_event_ms.is_some() {
                    break;
                }
                assert!(Instant::now() < deadline, "event was not read");
                tokio::task::yield_now().await;
            }
            halt.send(true).unwrap();
            assert!(
                poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "halt cancelled an envelope before its admission and acknowledgement"
            );
            tokio::time::resume();
            remember(&store, "C1", "1.000001", "1.000001")
                .await
                .unwrap();
            drop(posting);
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), &mut run)
                    .await
                    .unwrap(),
                Stop::Shutdown
            ));
            let ack = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let ack: Value = serde_json::from_str(ack.to_text().unwrap()).unwrap();
            assert_eq!(ack, json!({"envelope_id": "read"}));
            let queue = store.read(|r| r.queue_keys(NAME)).await.unwrap();
            assert_eq!(queue.len(), 1, "the next frame must not be admitted");
            assert_eq!(queue[0].room, "C1:1.000001");
            assert_eq!(queue[0].message, "2.000001");
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_halt_interrupts_connecting_and_waiting_for_a_frame() {
        for stage in ["open", "handshake", "frame"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let (socket, writer, _dir) = socket(base);
            let shared = Arc::clone(&socket.shared);
            let (halt, halted) = watch::channel(false);
            {
                let run = socket.run(halted);
                tokio::pin!(run);
                let stream = tokio::select! {
                    _ = &mut run => panic!("socket stopped before {stage}"),
                    stream = async {
                        if stage == "open" {
                            listener.accept().await.unwrap().0
                        } else {
                            open_socket(&listener).await
                        }
                    } => stream,
                };
                // Keep the unanswered request or established socket alive until the halt.
                let (_pending, mut peer) = if stage == "frame" {
                    let ws = tokio::select! {
                        _ = &mut run => panic!("socket stopped before its handshake"),
                        ws = tokio_tungstenite::accept_async(stream) => ws.unwrap(),
                    };
                    (None, Some(ws))
                } else {
                    (Some(stream), None)
                };
                if let Some(ws) = &mut peer {
                    ws.send(Frame::text(json!({"type": "hello"}).to_string()))
                        .await
                        .unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        assert!(
                            poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                                .await
                                .is_pending()
                        );
                        if shared.health().caught_up {
                            break;
                        }
                        assert!(Instant::now() < deadline, "hello was not handled");
                        tokio::task::yield_now().await;
                    }
                }
                halt.send(true).unwrap();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(1), &mut run)
                        .await
                        .unwrap(),
                    Stop::Shutdown
                ));
            }
            writer.join().unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_halt_interrupts_a_pending_catch_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        remember(&socket.store, "C1", "1.000001", "1.000001")
            .await
            .unwrap();
        let shared = Arc::clone(&socket.shared);
        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let mut ws = tokio::select! {
                _ = &mut run => panic!("socket stopped before connecting"),
                ws = async {
                    tokio_tungstenite::accept_async(open_socket(&listener).await).await
                } => ws.unwrap(),
            };
            ws.send(Frame::text(json!({"type": "hello"}).to_string()))
                .await
                .unwrap();
            // Keep the catch-up HTTP request unanswered, as with an unresponsive Web API.
            let (_pending, request) = tokio::select! {
                _ = &mut run => panic!("socket stopped before catch-up"),
                request = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    (stream, line)
                } => request,
            };
            assert!(
                request.starts_with("GET /conversations.replies?"),
                "{request}"
            );
            tokio::time::pause();
            halt.send(true).unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), &mut run).await,
                Ok(Stop::Shutdown)
            ));
            assert!(!shared.health().caught_up);
            tokio::time::resume();
        }
        writer.join().unwrap().unwrap();
    }

    /// A round reads each queued message when its turn comes, not all of them up front: one that
    /// left the queue while the round ran is not handed off (#306).
    #[tokio::test]
    async fn a_round_reads_each_queued_message_at_its_turn() {
        let (socket, writer, _dir) = socket(Base::parse("http://127.0.0.1:9").unwrap());
        let store = socket.store.clone();
        for room in ["C1", "C2"] {
            let baseline = RelayWrite::Baseline {
                relay: NAME.into(),
                room: room.into(),
                position: 0,
                parent: None,
            };
            store.relay(baseline).await.unwrap();
        }
        for (room, seq) in [("C1", 1), ("C1", 2), ("C2", 3)] {
            let arrive = RelayWrite::Arrive {
                relay: NAME.into(),
                position_dedupe: true,
                room: room.into(),
                message: seq.to_string(),
                seq,
                parent: None,
                raw: "{}".into(),
            };
            assert_eq!(
                store.relay(arrive).await.unwrap(),
                crate::store::relay::RelayDone::Arrived(Arrived::Queued)
            );
        }
        let pipeline = Arc::clone(&socket.round.pipeline.core);
        let handed = Mutex::new(Vec::new());
        pipeline
            .drain(|row| {
                handed.lock().unwrap().push(row.message.clone());
                let pipeline = Arc::clone(&pipeline);
                async move {
                    // Another path finishes C2's message while the round runs.
                    if row.message == "1" {
                        pipeline.finish("C2", "3", None).await?;
                    }
                    Ok(crate::relay::pipeline::Step::Done)
                }
            })
            .await
            .unwrap();
        assert_eq!(*handed.lock().unwrap(), ["1", "2"]);
        drop((socket, pipeline, store));
        writer.join().unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_acknowledgement_has_a_deadline() {
        let (stream, mut peer) = tokio::io::duplex(1);
        let io: Box<dyn http::Io> = Box::new(stream);
        let mut ws = http::WebSocket::from_raw_socket(
            io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let started = tokio::time::Instant::now();
        // The peer stays open but never drains its one-byte buffer. The outer deadline makes
        // removing the send timeout fail rather than leaving the test hung as well.
        let why = tokio::time::timeout(Duration::from_secs(1), acknowledge(&mut ws, "read", None))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(why, "acknowledgement not sent within 500 ms");
        assert!(started.elapsed() >= ACK_WITHIN);
        assert!(started.elapsed() < Duration::from_secs(1));
        // connect returns on this error, dropping the partially written socket, not the queue.
        drop(ws);
        let mut byte = [0];
        peer.read_exact(&mut byte).await.unwrap();
        assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
    }

    #[test]
    fn catch_up_errors_retry_only_when_transient() {
        for (status, why) in [
            (None, "send failed"),
            (Some(401), "refused"),
            (Some(408), "refused"),
            (Some(429), "rate limited"),
            (Some(500), "refused"),
            (Some(503), "refused"),
            (Some(599), "refused"),
            (Some(200), "ratelimited"),
            (Some(200), "no success field"),
            (Some(200), "invalid_auth"),
            (Some(200), "token_expired"),
            (Some(200), "token_revoked"),
            (Some(200), "account_inactive"),
            (Some(200), "not_authed"),
        ]
        .into_iter()
        .chain(UNCERTAIN_ERRORS.map(|why| (Some(200), why)))
        {
            let error = ApiError {
                status,
                why: why.into(),
                uncertain: false,
            };
            assert!(error.retry_catch_up(), "{error}");
        }
        for (status, why) in [
            (200, "thread_not_found"),
            (200, "channel_not_found"),
            (200, "not_in_channel"),
            (200, "missing_scope"),
            (403, "refused"),
            (404, "refused"),
        ] {
            let error = ApiError {
                status: Some(status),
                why: why.into(),
                uncertain: false,
            };
            assert!(!error.retry_catch_up(), "{error}");
        }
    }

    #[test]
    fn timestamps_rooms_and_urls() {
        assert!(valid_ts("1700000000.000100") && !valid_ts("1700000000") && !valid_ts("a.1"));
        assert_eq!(ts_seq("1.5"), Some(1_500_000));
        assert_eq!(seq_ts(1_500_000), "1.500000");
        assert_eq!(room_of("C1:1.000002"), Some(("C1", Some("1.000002"))));
        assert_eq!(room_of("U1"), None);
        assert!(upload_url_ok("https://files.slack.com/upload/v1/abc"));
        assert!(!upload_url_ok(
            "https://files.slack.com.evil.example/upload/v1/abc"
        ));
        assert!(!upload_url_ok(
            "https://user:pw@files.slack.com/upload/v1/abc"
        ));
        assert!(!upload_url_ok("http://files.slack.com/upload/v1/abc"));
        assert!(!upload_url_ok("https://files.slack.com/other"));
        assert!(socket_url("wss://wss-primary.slack.com/link/?ticket=1", false).is_some());
        assert!(socket_url("wss://evil.example/link", false).is_none());
        assert!(socket_url("ws://127.0.0.1:9/link", true).is_some());
        assert!(socket_url("ws://127.0.0.1:9/link", false).is_none());
    }

    #[test]
    fn token_file_names_both_tokens_of_the_app() {
        let app = format!("xapp-{}", "1-A1-1-abc");
        let bot = format!("xoxb-{}", "1-2-abc");
        let user = format!("xoxp-{}", "1-2-abc");
        assert!(tokens(&format!("app={app}\napi={bot}\n")).is_ok());
        assert!(tokens(&format!("app={app}\napi={user}")).is_err());
        assert!(tokens(&format!("api={bot}")).is_err());
        assert_eq!(encode("a b&c"), "a%20b%26c");
    }

    /// Both tokens of the Slack file are masked once its client is made.
    #[test]
    fn the_slack_tokens_read_are_masked() {
        let dir = crate::sys::fs::tests::scratch("slack-tokens");
        let file = dir.join("slack-tokens");
        let (app, bot) = (
            format!("xapp-{}", "1-Q-fern-9"),
            format!("xoxb-{}", "7-k-quill-3"),
        );
        let text = format!("app={app}\napi={bot}\n");
        crate::sys::fs::create_atomic(&file, text.as_bytes()).unwrap();
        let mut config = Config::default();
        config.slack.token_file = Some(file);
        assert!(Api::from_config(&config, &dir.join("config.toml")).is_ok());
        let both = format!("{app} {bot}");
        assert_eq!(crate::sys::secrets::mask_known(&both), "[masked] [masked]");
    }
}
