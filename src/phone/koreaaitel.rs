//! 한국AI통신 (Korea AI Telecom, koreaaitel.com): Korean 070 numbers with a Twilio-like REST API.
//! Cataly takes the number's agent connection for the length of one call (the SDK-agent route):
//! a control WebSocket out to 한국AI통신, then `POST /calls`; when the owner answers, the control
//! connection names a media URL, and Cataly opens the media WebSocket itself (the same messages as
//! Twilio's stream: G.711 μ-law, `start`/`media`/`mark`/`stop`). Every connection is outbound, so
//! no tunnel is needed. Another program holding the same number's agent connection gets the
//! answered call's media instead of Cataly, so the number must not be shared.

use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use hyper::Method;
use hyper::body::Bytes;
use hyper::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use serde_json::{Value, json};

use super::listen::Arrival;
use super::twilio::CallState;
use crate::relay::http::{self, Base, Kind, Outcome, Policy, Request};

/// The account and its API key.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) account_id: String,
    api_key: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

fn token_like(s: &str) -> bool {
    (4..=200).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic() && b != b'"')
}

impl Credentials {
    pub(crate) fn new(account_id: &str, api_key: &str) -> Result<Self, String> {
        if !token_like(account_id) || account_id.contains('/') {
            return Err(
                "account_id: expected the Account ID from the console (Developer, API keys)".into(),
            );
        }
        if !token_like(api_key) {
            return Err(
                "api_key: expected the API key from the console (Developer, API keys)".into(),
            );
        }
        Ok(Self {
            account_id: account_id.to_string(),
            api_key: api_key.to_string(),
        })
    }

    /// Reads the owner-only file of `account_id=` and `api_key=` lines.
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        let text = crate::relay::intake::read_secret(path)?;
        let value = |key: &str| {
            text.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == key).then(|| v.trim())
            })
        };
        let (Some(id), Some(key)) = (value("account_id"), value("api_key")) else {
            return Err(format!(
                "{}: needs account_id and api_key lines",
                path.display()
            ));
        };
        Self::new(id, key).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(crate) fn file_text(&self) -> String {
        format!("account_id={}\napi_key={}\n", self.account_id, self.api_key)
    }
}

/// A Korean number as the API writes it: `+8210…` becomes `010…`.
pub(crate) fn domestic(e164: &str) -> String {
    e164.strip_prefix("+82")
        .map_or_else(|| e164.to_string(), |rest| format!("0{rest}"))
}

/// One account.
#[derive(Debug, Clone)]
pub(crate) struct KoreaAiTel {
    base: Base,
    creds: Credentials,
}

impl KoreaAiTel {
    pub(crate) fn new(base: Base, creds: Credentials) -> Self {
        Self { base, creds }
    }

    pub(crate) fn base(&self) -> &Base {
        &self.base
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        kind: Kind,
        idempotency: Option<&str>,
    ) -> Result<Value, String> {
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.creds.api_key))
            .map_err(|_| "the API key holds characters a header cannot carry".to_string())?;
        let mut headers = vec![
            (AUTHORIZATION, auth),
            (ACCEPT, HeaderValue::from_static("application/json")),
        ];
        if let Some(key) = idempotency.and_then(|k| HeaderValue::from_str(&format!("\"{k}\"")).ok())
        {
            headers.push((HeaderName::from_static("idempotency-key"), key));
        }
        let path = format!("/v1/accounts/{}{path}", self.creds.account_id);
        let req = Request {
            method,
            path: &path,
            headers,
            json: body.map(|b| Bytes::from(b.to_string())),
            kind,
        };
        match http::call(&self.base, &req, Policy::CHAT, |_| {}).await {
            Outcome::Done(r) => serde_json::from_slice(&r.body)
                .map_err(|_| "한국AI통신 sent an unreadable answer".into()),
            Outcome::Rejected(r) => {
                let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                let why = v
                    .get("error")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .or_else(|| v.get("code").and_then(Value::as_str))
                    .unwrap_or("no reason given");
                Err(format!("한국AI통신 refused it (HTTP {}): {why}", r.status))
            }
            Outcome::RateLimited(d) => {
                Err(format!("한국AI통신 is rate limiting for {} s", d.as_secs()))
            }
            Outcome::Uncertain(why) => Err(format!("한국AI통신 did not answer clearly: {why}")),
            Outcome::Failed(why) => Err(format!("한국AI통신 could not be reached: {why}")),
        }
    }

    /// Whether the account owns `number` (E.164); errors name a refused key or a missing plan.
    pub(crate) async fn owns(&self, number: &str) -> Result<bool, String> {
        let path = format!("/numbers/{}", domestic(number));
        match self.send(Method::GET, &path, None, Kind::Read, None).await {
            Ok(_) => Ok(true),
            Err(e) if e.contains("HTTP 404") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Takes the agent connection of `number` (E.164) and says hello; calls from it then reach
    /// Cataly. Refusals name the reason.
    async fn listen(&self, number: &str) -> Result<http::WebSocket, String> {
        let path = format!(
            "{}/v1/accounts/{}/agent/listen?number={}",
            self.base.path(),
            self.creds.account_id,
            domestic(number)
        );
        let mut ws = open(&self.base, &path, Some(&self.creds.api_key)).await?;
        let hello = json!({"event": "agent.hello",
            "sdk": {"name": "cataly", "version": env!("CARGO_PKG_VERSION"), "language": "rust"}});
        ws.send(Message::text(hello.to_string()))
            .await
            .map_err(|e| format!("한국AI통신 control connection: {e}"))?;
        Ok(ws)
    }

    /// Starts a call to `to` from the number whose agent connection Cataly holds; returns its
    /// ID. The idempotency key makes a repeat after an unclear answer return the first call.
    pub(crate) async fn create(
        &self,
        to: &str,
        from: &str,
        ring_s: u64,
        id: &str,
    ) -> Result<String, String> {
        let body = json!({
            "To": domestic(to),
            "From": domestic(from),
            "Timeout": ring_s,
            "Record": false,
        });
        let v = self
            .send(
                Method::POST,
                "/calls",
                Some(body),
                Kind::Idempotent,
                Some(id),
            )
            .await?;
        v.get("callId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.contains('/'))
            .map(str::to_string)
            .ok_or_else(|| "한국AI통신 started a call but sent no call ID".into())
    }

    pub(crate) async fn state(&self, call: &str) -> Result<CallState, String> {
        let v = self
            .send(
                Method::GET,
                &format!("/calls/{call}"),
                None,
                Kind::Read,
                None,
            )
            .await?;
        let status = match v.get("status").and_then(Value::as_str).unwrap_or_default() {
            "rejected" => "busy",
            other => other,
        };
        Ok(CallState {
            status: status.to_string(),
            duration_s: v.get("duration").and_then(Value::as_u64),
            ended_by: v.get("hangupSource").and_then(Value::as_str).map(|source| {
                let cause = v
                    .get("hangupCause")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                (source.to_string(), cause.to_string())
            }),
        })
    }

    pub(crate) async fn hang_up(&self, call: &str) -> Result<(), String> {
        self.send(
            Method::POST,
            &format!("/calls/{call}"),
            Some(json!({"Status": "completed"})),
            Kind::Idempotent,
            None,
        )
        .await
        .map(|_| ())
    }
}

/// Largest control or media message.
const FRAME_MAX: usize = 1024 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(10);

/// Opens a WebSocket on `base`'s host to `path` (with its query), with the key when given.
async fn open(base: &Base, path: &str, key: Option<&str>) -> Result<http::WebSocket, String> {
    let io = http::connect(base.is_tls(), base.host(), base.port()).await?;
    let scheme = if base.is_tls() { "wss" } else { "ws" };
    let url = format!("{scheme}://{}:{}{path}", base.host(), base.port());
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad 한국AI통신 URL: {e}"))?;
    if let Some(key) = key {
        let auth = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| "the API key holds characters a header cannot carry".to_string())?;
        request.headers_mut().insert(AUTHORIZATION, auth);
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX))
        .max_frame_size(Some(FRAME_MAX));
    let (ws, _) = tokio::time::timeout(
        HANDSHAKE,
        tokio_tungstenite::client_async_with_config(request, io, Some(config)),
    )
    .await
    .map_err(|_| "한국AI통신 handshake timed out".to_string())?
    .map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(r) => {
            let code = r
                .headers()
                .get("x-kat-error-code")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("no code");
            format!(
                "한국AI통신 refused the connection (HTTP {}, {code})",
                r.status().as_u16()
            )
        }
        other => format!("한국AI통신 handshake failed: {other}"),
    })?;
    Ok(ws)
}

/// Whether a media host is 한국AI통신's own (formerly `ClawOps`, and its media hosts
/// are on claw-ops.com), or the API's host.
fn own_host(host: &str, api: &Base) -> bool {
    host == api.host()
        || ["koreaaitel.com", "claw-ops.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Opens the media WebSocket at the URL the control connection named: on 한국AI통신's own hosts
/// (or the API's host, loopback in tests).
async fn media(api: &Base, url: &str) -> Result<http::WebSocket, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("wss://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("ws://") {
        (false, rest)
    } else {
        return Err("한국AI통신 named a media URL that is not a WebSocket".into());
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    if !own_host(host, api) {
        return Err(format!(
            "한국AI통신 named a media host outside its own: {host}"
        ));
    }
    let scheme = if tls { "https" } else { "http" };
    let base = Base::parse(&format!("{scheme}://{authority}"))?;
    open(&base, &format!("/{path}"), None).await
}

/// Why the control connection closed, from its close code.
fn closed(code: Option<u16>) -> String {
    match code {
        Some(4409) => "another program took this number's agent connection".into(),
        Some(4403) => "this number is no longer in the 한국AI통신 account".into(),
        Some(code) => format!("한국AI통신 closed the control connection ({code})"),
        None => "한국AI통신 closed the control connection".into(),
    }
}

/// The number's agent connection: every event fans out to the subscribers, and commands
/// (`call.accept`, `call.reject`) go out. It closes when the last handle is dropped; its end is
/// announced to subscribers as an `agent.closed` event with the reason.
#[derive(Clone)]
pub(crate) struct Agent {
    api: Base,
    events: broadcast::Sender<Value>,
    commands: mpsc::UnboundedSender<Value>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("open", &self.is_open())
            .finish()
    }
}

impl Agent {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub(crate) fn send(&self, command: Value) {
        let _ = self.commands.send(command);
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.commands.is_closed()
    }

    pub(crate) fn api(&self) -> &Base {
        &self.api
    }
}

impl KoreaAiTel {
    /// Takes the agent connection of `number` and keeps it until every handle is dropped.
    pub(crate) async fn agent(&self, number: &str) -> Result<Agent, String> {
        let ws = self.listen(number).await?;
        let (events, _) = broadcast::channel(64);
        let (commands, rx) = mpsc::unbounded_channel();
        tokio::spawn(pump(ws, events.clone(), rx));
        Ok(Agent {
            api: self.base.clone(),
            events,
            commands,
        })
    }
}

/// Moves events from the control socket to the subscribers and commands the other way.
async fn pump(
    mut ws: http::WebSocket,
    events: broadcast::Sender<Value>,
    mut commands: mpsc::UnboundedReceiver<Value>,
) {
    let why = loop {
        tokio::select! {
            msg = ws.next() => match msg {
                None => break closed(None),
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                    let _ = events.send(v);
                }
                Some(Ok(Message::Close(frame))) => break closed(frame.map(|f| u16::from(f.code))),
                Some(Ok(_)) => {}
                Some(Err(e)) => break format!("한국AI통신 control connection: {e}"),
            },
            command = commands.recv() => if let Some(v) = command {
                if let Err(e) = ws.send(Message::text(v.to_string())).await {
                    break format!("한국AI통신 control connection: {e}");
                }
            } else {
                let _ = ws.close(None).await;
                break "closed by Cataly".into();
            },
        }
    };
    let _ = events.send(json!({"event": "agent.closed", "reason": why}));
}

/// Watches the agent connection for one outbound call: when the owner answers, opens the media
/// stream and hands it over; when Cataly holds the connection only for this call, refuses calls
/// coming in meanwhile; reports a lost connection or a call that ended unanswered. Runs until the
/// call ends or the receiver is gone.
pub(crate) async fn relay(
    agent: Agent,
    mut events: broadcast::Receiver<Value>,
    call: String,
    arrivals: mpsc::Sender<Arrival>,
    refuse_incoming: bool,
) {
    let mut handed = false;
    let why = loop {
        let v = match events.recv().await {
            Ok(v) => v,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break closed(None),
        };
        let field = |k: &str| v.get(k).and_then(Value::as_str);
        let theirs = field("callId") == Some(call.as_str());
        match field("event").unwrap_or_default() {
            "call.outbound_ready" if theirs && !handed => {
                handed = true;
                let stream = match field("mediaUrl") {
                    Some(url) => media(agent.api(), url).await,
                    None => Err("한국AI통신 sent no media URL".into()),
                };
                if arrivals.send(stream).await.is_err() {
                    return;
                }
            }
            "call.failed" | "call.ended" if theirs => {
                let status = field("status")
                    .or_else(|| field("reason"))
                    .unwrap_or("failed");
                break format!("the call ended before it was answered ({status})");
            }
            "call.incoming" if refuse_incoming => {
                if let Some(id) = field("callId") {
                    agent.send(json!({"event": "call.reject", "callId": id, "reason": "busy"}));
                }
            }
            "agent.closed" => break field("reason").unwrap_or("closed").to_string(),
            _ => {}
        }
    };
    if !handed {
        let _ = arrivals.send(Err(why)).await;
    }
}

/// Opens an answered incoming call's media stream and hands it over.
pub(crate) async fn answer(api: Base, media_url: String, arrivals: mpsc::Sender<Arrival>) {
    let _ = arrivals.send(media(&api, &media_url).await).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn korean_numbers_are_written_domestically_and_keys_stay_hidden() {
        assert_eq!(domestic("+821000000100"), "01000000100");
        assert_eq!(domestic("+827000000111"), "07000000111");
        assert_eq!(domestic("+15555550100"), "+15555550100");
        let c = Credentials::new("AC1a2b3c4d", "kat_secret_value").unwrap();
        assert!(!format!("{c:?}").contains("kat_secret_value"));
        assert!(Credentials::new("a/b", "kat_secret_value").is_err());
        assert!(c.file_text().contains("api_key=kat_secret_value"));
        let api = Base::parse("https://api.koreaaitel.com").unwrap();
        for (host, own) in [
            ("api.claw-ops.com", true),
            ("media.koreaaitel.com", true),
            ("api.koreaaitel.com", true),
            ("claw-ops.com.example.com", false),
            ("evilkoreaaitel.com", false),
        ] {
            assert_eq!(own_host(host, &api), own, "{host}");
        }
    }
}
