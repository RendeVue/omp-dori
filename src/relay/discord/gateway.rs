//! The Discord Gateway connection (DISC-IN req. 16-23; DISC-OUT req. 84): API v10 with JSON, HELLO
//! within 10 s, identify or resume, READY or RESUMED within 20 s of HELLO, a jittered heartbeat with
//! reconnect on a missed ACK, op 1, 7 and 9, the close-code table, bounded frames (1 MiB) and writes
//! (3 s), the resume URL check, and reconnect backoff (1 s doubling to 30 s, reset after 60 s of a
//! good connection, no identify sooner than 6 s after the last). One connection carries messages,
//! thread changes, button presses and presence. Dispatches go to a [`Handler`], which persists an
//! owner message before the next frame is read; heartbeats never wait for delivery work.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::relay::http::{self, Io};
use crate::sys::backoff::Backoff;

/// Largest incoming frame (DISC-IN req. 17).
const FRAME_MAX: usize = 1024 * 1024;
const CONNECT: Duration = Duration::from_secs(10);
const HELLO: Duration = Duration::from_secs(10);
const HANDSHAKE: Duration = Duration::from_secs(20);
const WRITE: Duration = Duration::from_secs(3);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A connection up this long resets the backoff (DISC-IN req. 21).
const STABLE: Duration = Duration::from_secs(60);
/// No identify sooner than this after the previous one.
const IDENTIFY_GAP: Duration = Duration::from_secs(6);
/// Close 4008 (rate limited) waits at least this long.
const RATE_LIMITED: Duration = Duration::from_secs(60);

type Socket = WebSocketStream<Box<dyn Io>>;

/// Intents: guild messages, direct messages, message content, and guilds when threads are followed;
/// voice adds guilds and voice states (VOICE req. 51).
pub(crate) fn intents(follow_threads: bool, voice: bool) -> u64 {
    (1 << 9) | (1 << 12) | (1 << 15) | u64::from(follow_threads || voice) | (u64::from(voice) << 7)
}

/// Frames other parts of the hub send on the connection (voice's op 4), sent only once READY or
/// RESUMED arrived; one connection holds the receiver at a time.
pub(crate) type Ops = std::sync::Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Value>>>;

/// A WebSocket URL: `wss://host[:port][/path]`, or `ws://` for a loopback host only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WsUrl {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

impl WsUrl {
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        let (tls, rest) = if let Some(rest) = url.strip_prefix("wss://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("ws://") {
            (false, rest)
        } else {
            return Err("the Gateway URL must start with wss://".into());
        };
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        if rest.contains('@') || rest.chars().any(char::is_whitespace) {
            return Err("the Gateway URL must not carry credentials".into());
        }
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| "bad Gateway port".to_string())?,
            ),
            None => (authority, if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err("the Gateway URL has no host".into());
        }
        let url = Self {
            tls,
            host: host.to_ascii_lowercase(),
            port,
            path: path.trim_end_matches('/').to_string(),
        };
        if !tls && !url.loopback() {
            return Err("ws:// is allowed only for a loopback host".into());
        }
        Ok(url)
    }

    fn loopback(&self) -> bool {
        self.host == "localhost"
            || self
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    /// Discord's own Gateway host.
    fn discord(&self) -> bool {
        self.tls && (self.host == "discord.gg" || self.host.ends_with(".discord.gg"))
    }

    fn text(&self) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        format!(
            "{scheme}://{}:{}{}/?v=10&encoding=json",
            self.host, self.port, self.path
        )
    }
}

/// Whether a resume URL from READY may be used (DISC-IN req. 19). With a loopback test Gateway only
/// loopback resume URLs are, so the real Gateway is never contacted (DISC-OUT req. 10).
pub(crate) fn resume_url(first: &WsUrl, offered: &str) -> Option<WsUrl> {
    let url = WsUrl::parse(offered).ok()?;
    if first.loopback() {
        url.loopback().then_some(url)
    } else {
        url.discord().then_some(url)
    }
}

/// Close codes that stop intake, with their meaning (DISC-IN req. 20).
pub(crate) fn fatal_close(code: u16) -> Option<&'static str> {
    Some(match code {
        4004 => "the bot token was refused (4004 authentication failed)",
        4010 => "invalid shard (4010)",
        4011 => "sharding required (4011)",
        4012 => "invalid API version (4012)",
        4013 => "invalid intents (4013)",
        4014 => "disallowed intents: enable Message Content Intent in the Developer Portal (4014)",
        _ => return None,
    })
}

/// How one connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    /// Resume when a session is known (socket error, missed ACK, op 7, other closes).
    Resume(String),
    /// Forget the session and identify again.
    Identify(String),
    /// Op 9: wait a random 1 to 5 s, then resume (`true`) or identify.
    Invalid(bool),
    /// Close 4008: wait at least 60 s.
    RateLimited,
    /// Stop intake.
    Fatal(String),
    /// The hub is stopping.
    Shutdown,
}

/// The classification of a close frame (DISC-IN req. 20).
pub(crate) fn close_end(code: u16) -> End {
    if let Some(meaning) = fatal_close(code) {
        return End::Fatal(meaning.into());
    }
    match code {
        4008 => End::RateLimited,
        1000 | 1001 | 4003 | 4005 | 4007 | 4009 => End::Identify(format!("closed with {code}")),
        _ => End::Resume(format!("closed with {code}")),
    }
}

/// What the connection reports to its owner.
pub(crate) trait Handler: Send + Sync + 'static {
    /// READY (`resumed` false) or RESUMED: a catch-up read is owed now (DISC-IN req. 23).
    fn established(&self, resumed: bool) -> impl Future<Output = ()> + Send;
    /// One dispatch after READY or during a resume replay; `read_at` is when its frame was read.
    fn dispatch(
        &self,
        kind: &str,
        data: Value,
        read_at: std::time::Instant,
    ) -> impl Future<Output = ()> + Send;
    /// The connection went down (`Some` reason) or came up (`None`).
    fn link(&self, down: Option<&str>);
    /// A heartbeat went out (`answered` false) or its ACK came in: between the two the connection
    /// may be dead without the socket showing it.
    fn pulse(&self, _answered: bool) {}
}

/// The known session for a resume.
#[derive(Debug, Clone)]
struct Session {
    url: WsUrl,
    id: String,
    seq: u64,
}

#[derive(Deserialize)]
struct Frame {
    op: u8,
    s: Option<u64>,
    t: Option<String>,
    #[serde(default)]
    d: Value,
}

/// The Gateway client of one bot.
pub(crate) struct Gateway {
    pub(crate) url: WsUrl,
    pub(crate) token: String,
    pub(crate) intents: u64,
    pub(crate) ops: Option<Ops>,
    /// The presence to show as it changes (`[discord] presence = "auto"`); `None` shows
    /// [`presence`] always.
    pub(crate) presence: Option<watch::Receiver<Value>>,
    /// The least time between two presences one connection shows ([`PRESENCE_GAP`]).
    pub(crate) presence_gap: Duration,
}

/// Discord takes few presence updates: a connection shows at most one per this long, the newest.
pub(crate) const PRESENCE_GAP: Duration = Duration::from_secs(15);

impl Gateway {
    /// Runs until a fatal close or shutdown; returns the fatal reason (`None` on shutdown).
    pub(crate) async fn run<H: Handler>(
        &self,
        handler: &H,
        mut shutdown: watch::Receiver<bool>,
    ) -> Option<String> {
        let mut session: Option<Session> = None;
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        let mut last_identify: Option<Instant> = None;
        loop {
            if *shutdown.borrow() {
                return None;
            }
            if session.is_none()
                && let Some(at) = last_identify
            {
                sleep_until(at + IDENTIFY_GAP).await;
            }
            if session.is_none() {
                last_identify = Some(Instant::now());
            }
            let started = Instant::now();
            let end = tokio::select! {
                end = self.connect(handler, &mut session) => end,
                _ = shutdown.changed() => End::Shutdown,
            };
            let why = format!("{end:?}");
            handler.link(Some(&why));
            backoff.reset_after(started.elapsed(), STABLE);
            let mut wait = backoff.next_delay();
            match end {
                End::Shutdown => return None,
                End::Fatal(reason) => return Some(reason),
                End::Resume(reason) => {
                    crate::log::info("Gateway reconnecting", &[("reason", &reason)]);
                }
                End::Identify(reason) => {
                    crate::log::info("Gateway identifying again", &[("reason", &reason)]);
                    session = None;
                }
                End::Invalid(resumable) => {
                    if !resumable {
                        session = None;
                    }
                    wait = Duration::from_secs_f64(1.0 + 4.0 * crate::sys::random_fraction());
                }
                End::RateLimited => wait = wait.max(RATE_LIMITED),
            }
            tokio::select! {
                () = sleep(wait) => {}
                _ = shutdown.changed() => return None,
            }
        }
    }

    async fn open(url: &WsUrl) -> Result<Socket, String> {
        http::websocket(url.tls, &url.host, url.port, &url.text(), FRAME_MAX).await
    }

    fn identify(&self, presence: &Value) -> Value {
        json!({"op": 2, "d": {
            "token": self.token,
            "intents": self.intents,
            "properties": {"os": std::env::consts::OS, "browser": "cataly", "device": "cataly"},
            "presence": presence,
        }})
    }

    /// Reads HELLO and sends identify (showing the newest `presence`, read once HELLO came, and
    /// kept in `shown`) or resume; the heartbeat interval, or how the connection ended.
    async fn greet(
        &self,
        ws: &mut Socket,
        session: Option<&Session>,
        presence: Option<&mut watch::Receiver<Value>>,
        shown: &mut Value,
    ) -> Result<Duration, End> {
        let interval = match timeout(HELLO, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                match serde_json::from_str::<Frame>(text.as_str()) {
                    Ok(f) if f.op == 10 => f.d.get("heartbeat_interval").and_then(Value::as_u64),
                    _ => None,
                }
            }
            Ok(Some(Ok(Message::Close(Some(close))))) => {
                return Err(close_end(u16::from(close.code)));
            }
            Err(_) => return Err(End::Resume("no HELLO within 10 s".into())),
            _ => None,
        };
        let Some(interval) = interval.filter(|ms| (100..=120_000).contains(ms)) else {
            return Err(End::Resume("bad HELLO".into()));
        };
        let hello = if let Some(s) = session {
            json!({"op": 6, "d": {"token": self.token, "session_id": s.id, "seq": s.seq}})
        } else {
            *shown = newest(presence);
            self.identify(shown)
        };
        send(ws, &hello).await.map_err(End::Resume)?;
        Ok(Duration::from_millis(interval))
    }

    /// The session READY names, with its resume URL checked (DISC-IN req. 19).
    fn ready(&self, frame: &Frame) -> Result<Session, End> {
        let id = frame
            .d
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| End::Identify("READY without a session".into()))?;
        let offered = frame
            .d
            .get("resume_gateway_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = resume_url(&self.url, offered)
            .ok_or_else(|| End::Identify("refused resume URL".into()))?;
        Ok(Session {
            url,
            id: id.to_string(),
            seq: frame.s.unwrap_or(0),
        })
    }

    /// One connection: returns how it ended.
    #[allow(clippy::too_many_lines)]
    async fn connect<H: Handler>(&self, handler: &H, session: &mut Option<Session>) -> End {
        let url = session.as_ref().map_or(&self.url, |s| &s.url);
        let mut ws = match timeout(CONNECT, Self::open(url)).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => return End::Resume(e),
            Err(_) => return End::Resume("connect timed out".into()),
        };
        // Each presence shown is the newest, read from this connection's receiver so a change is
        // never lost between reading it and marking it seen; a change within the gap after the
        // last one shown waits for the gap's end, and then the newest goes.
        // A presence equal to the one shown last is not sent again.
        let mut presence = self.presence.clone();
        let mut owed = false;
        let mut shown_value = Value::Null;
        let interval = match self
            .greet(
                &mut ws,
                session.as_ref(),
                presence.as_mut(),
                &mut shown_value,
            )
            .await
        {
            Ok(interval) => interval,
            Err(end) => return end,
        };
        // The gap counts from the identify just sent (a resume shows its presence at RESUMED).
        let mut shown = Instant::now();
        let resuming = session.is_some();
        let mut next_beat = Instant::now() + interval.mul_f64(crate::sys::random_fraction());
        let mut awaiting_ack = false;
        let handshake = Instant::now() + HANDSHAKE;
        let mut ready = false;
        // Another connection still holding the receiver means it has not wound down yet; this one
        // then sends nothing on its behalf.
        let mut ops = self
            .ops
            .as_ref()
            .and_then(|o| std::sync::Arc::clone(o).try_lock_owned().ok());
        loop {
            tokio::select! {
                () = sleep_until(handshake), if !ready => {
                    return End::Resume("no READY or RESUMED within 20 s".into());
                }
                changed = presence_changed(presence.as_mut()), if ready && !owed => {
                    if !changed {
                        presence = None;
                        continue;
                    }
                    if shown.elapsed() < self.presence_gap {
                        owed = true;
                        continue;
                    }
                    let now = newest(presence.as_mut());
                    if now != shown_value {
                        if let Err(e) = send(&mut ws, &json!({"op": 3, "d": now})).await {
                            return End::Resume(e);
                        }
                        shown_value = now;
                        shown = Instant::now();
                    }
                }
                () = sleep_until(shown + self.presence_gap), if ready && owed => {
                    owed = false;
                    let now = newest(presence.as_mut());
                    if now != shown_value {
                        if let Err(e) = send(&mut ws, &json!({"op": 3, "d": now})).await {
                            return End::Resume(e);
                        }
                        shown_value = now;
                        shown = Instant::now();
                    }
                }
                op = next_op(ops.as_deref_mut()), if ready => {
                    let Some(op) = op else {
                        ops = None;
                        continue;
                    };
                    if let Err(e) = send(&mut ws, &op).await {
                        return End::Resume(e);
                    }
                }
                () = sleep_until(next_beat) => {
                    if awaiting_ack {
                        return End::Resume("heartbeat ACK missed".into());
                    }
                    let seq = session.as_ref().map(|s| s.seq);
                    if let Err(e) = send(&mut ws, &json!({"op": 1, "d": seq})).await {
                        return End::Resume(e);
                    }
                    awaiting_ack = true;
                    handler.pulse(false);
                    next_beat = Instant::now() + interval;
                }
                incoming = ws.next() => {
                    let read_at = std::time::Instant::now();
                    let text = match incoming {
                        None => return End::Resume("the Gateway closed the socket".into()),
                        Some(Err(e)) => return End::Resume(format!("socket error: {e}")),
                        Some(Ok(Message::Close(Some(close)))) => return close_end(u16::from(close.code)),
                        Some(Ok(Message::Close(None))) => return End::Resume("closed".into()),
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(_)) => continue,
                    };
                    let Ok(frame) = serde_json::from_str::<Frame>(text.as_str()) else {
                        return End::Resume("unreadable frame".into());
                    };
                    match frame.op {
                        0 => {
                            if let (Some(s), Some(seq)) = (session.as_mut(), frame.s) {
                                s.seq = s.seq.max(seq);
                            }
                            match frame.t.as_deref() {
                                Some("READY") => {
                                    match self.ready(&frame) {
                                        Ok(s) => *session = Some(s),
                                        Err(end) => {
                                            *session = None;
                                            return end;
                                        }
                                    }
                                    ready = true;
                                    handler.link(None);
                                    handler.established(false).await;
                                }
                                Some("RESUMED") => {
                                    ready = true;
                                    handler.link(None);
                                    // Presence is sent again after a resume (DISC-OUT req. 84), the
                                    // newest; a change owed till now goes with it.
                                    owed = false;
                                    shown_value = newest(presence.as_mut());
                                    if let Err(e) = send(&mut ws, &json!({"op": 3, "d": shown_value})).await {
                                        return End::Resume(e);
                                    }
                                    shown = Instant::now();
                                    handler.established(true).await;
                                }
                                Some(kind) if ready || resuming => {
                                    handler.dispatch(kind, frame.d, read_at).await;
                                }
                                _ => {}
                            }
                        }
                        1 => {
                            let seq = session.as_ref().map(|s| s.seq);
                            if let Err(e) = send(&mut ws, &json!({"op": 1, "d": seq})).await {
                                return End::Resume(e);
                            }
                            awaiting_ack = true;
                            handler.pulse(false);
                        }
                        7 => return End::Resume("reconnect requested (op 7)".into()),
                        9 => return End::Invalid(frame.d == Value::Bool(true)),
                        11 => {
                            awaiting_ack = false;
                            handler.pulse(true);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn presence() -> Value {
    json!({"status": "online", "since": null, "activities": [], "afk": false})
}

/// The presence that shows Cataly's state (`[discord] presence = "auto"`): online while it runs,
/// idle while it starts, recovers or sleeps, do not disturb while it is held, stopped or failed,
/// with its state in the panel's words as the custom status.
pub(crate) fn presence_of(
    state: crate::jobs::ops::render::LeadState,
    lang: crate::config::Language,
) -> Value {
    use crate::jobs::ops::render::LeadState;
    let status = match state {
        LeadState::Working | LeadState::Idle | LeadState::Blocked | LeadState::Off => "online",
        LeadState::Starting | LeadState::Recovering | LeadState::Asleep => "idle",
        LeadState::Error | LeadState::Stopped | LeadState::Held => "dnd",
    };
    let activities = if state == LeadState::Off {
        json!([])
    } else {
        json!([{"type": 4, "name": "Custom Status", "state": format!("Cataly: {}", state.word(lang))}])
    };
    json!({"status": status, "since": null, "activities": activities, "afk": false})
}

/// The newest presence to show, marked seen; [`presence`] without a followed one.
fn newest(followed: Option<&mut watch::Receiver<Value>>) -> Value {
    followed.map_or_else(presence, |p| p.borrow_and_update().clone())
}

/// Waits for the followed presence to change: `true` then, `false` once its sender is gone, never
/// without one. It reads nothing: [`newest`] does, when the change is shown.
async fn presence_changed(followed: Option<&mut watch::Receiver<Value>>) -> bool {
    match followed {
        Some(p) => p.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// The next queued op, or never when there is no queue.
async fn next_op(ops: Option<&mut tokio::sync::mpsc::Receiver<Value>>) -> Option<Value> {
    match ops {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn send(ws: &mut Socket, value: &Value) -> Result<(), String> {
    match timeout(WRITE, ws.send(Message::text(value.to_string()))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("write failed: {e}")),
        Err(_) => Err("write took over 3 s".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn urls_and_close_codes() {
        let real = WsUrl::parse("wss://gateway.discord.gg").unwrap();
        assert!(resume_url(&real, "wss://gateway-us-east1-b.discord.gg").is_some());
        assert!(resume_url(&real, "wss://evil.example").is_none());
        assert!(resume_url(&real, "wss://user@gateway.discord.gg").is_none());
        assert!(resume_url(&real, "ws://gateway.discord.gg").is_none());
        assert!(WsUrl::parse("ws://example.com").is_err());
        let fake = WsUrl::parse("ws://127.0.0.1:9").unwrap();
        assert!(resume_url(&fake, "wss://gateway.discord.gg").is_none());
        assert!(resume_url(&fake, "ws://127.0.0.1:10").is_some());
        assert_eq!(fake.text(), "ws://127.0.0.1:9/?v=10&encoding=json");
        assert!(matches!(close_end(4004), End::Fatal(_)));
        assert!(matches!(close_end(4014), End::Fatal(m) if m.contains("Message Content")));
        assert_eq!(close_end(4008), End::RateLimited);
        assert!(matches!(close_end(4009), End::Identify(_)));
        assert!(matches!(close_end(4000), End::Resume(_)));
        assert_eq!(intents(true, false), (1 << 9) | (1 << 12) | (1 << 15) | 1);
        assert_eq!(
            intents(false, true),
            (1 << 9) | (1 << 12) | (1 << 15) | (1 << 7) | 1
        );
    }

    /// What the fake server does after HELLO on each connection.
    #[derive(Clone, Copy)]
    enum Script {
        /// READY with a loopback resume URL, then op 7.
        ReadyThenReconnect,
        /// Expects a resume; RESUMED, then op 9 false.
        ResumedThenInvalid,
        /// Expects an identify; READY, never ACKs heartbeats.
        ReadyNoAck,
        /// Expects a resume; closes with 4004.
        Close4004,
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl Handler for Arc<Seen> {
        async fn established(&self, resumed: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("established resumed={resumed}"));
        }
        async fn dispatch(&self, kind: &str, _data: Value, _read_at: std::time::Instant) {
            self.0.lock().unwrap().push(kind.to_string());
        }
        fn link(&self, _down: Option<&str>) {}
    }

    async fn fake(scripts: Vec<Script>, ops: Arc<Mutex<Vec<u64>>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for script in scripts {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.send(Message::text(
                    json!({"op": 10, "d": {"heartbeat_interval": 300}}).to_string(),
                ))
                .await
                .unwrap();
                let first: Value = loop {
                    let Some(Ok(Message::Text(t))) = ws.next().await else {
                        return;
                    };
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if v["op"] != 1 {
                        break v;
                    }
                };
                ops.lock().unwrap().push(first["op"].as_u64().unwrap());
                let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "s1",
                    "resume_gateway_url": format!("ws://127.0.0.1:{port}")}});
                match script {
                    Script::ReadyThenReconnect => {
                        ws.send(Message::text(ready.to_string())).await.unwrap();
                        ws.send(Message::text(
                            json!({"op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": {}}).to_string(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::text(json!({"op": 7, "d": null}).to_string()))
                            .await
                            .unwrap();
                    }
                    Script::ResumedThenInvalid => {
                        ws.send(Message::text(
                            json!({"op": 0, "s": 3, "t": "RESUMED", "d": {}}).to_string(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::text(json!({"op": 9, "d": false}).to_string()))
                            .await
                            .unwrap();
                    }
                    Script::ReadyNoAck => {
                        ws.send(Message::text(ready.to_string())).await.unwrap();
                    }
                    Script::Close4004 => {
                        let close = tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: 4004.into(),
                            reason: "bad".into(),
                        };
                        let _ = ws.send(Message::Close(Some(close))).await;
                    }
                }
                // Keep reading (heartbeats, presence) until the client goes.
                while let Some(Ok(_)) = ws.next().await {}
            }
        });
        port
    }

    /// Check 5 (part): op 7 resumes, op 9 false identifies again after 1-5 s, a missed ACK resumes,
    /// close 4004 stops with its meaning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_rules() {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let scripts = vec![
            Script::ReadyThenReconnect,
            Script::ResumedThenInvalid,
            Script::ReadyNoAck,
            Script::Close4004,
        ];
        let port = fake(scripts, Arc::clone(&ops)).await;
        let gateway = Gateway {
            url: WsUrl::parse(&format!("ws://127.0.0.1:{port}")).unwrap(),
            token: "t".into(),
            intents: intents(true, false),
            ops: None,
            presence: None,
            presence_gap: PRESENCE_GAP,
        };
        let seen = Arc::new(Seen::default());
        let (_tx, rx) = watch::channel(false);
        let started = Instant::now();
        let fatal = timeout(Duration::from_secs(40), gateway.run(&seen, rx))
            .await
            .unwrap();
        assert!(fatal.unwrap().contains("4004"));
        // identify, resume (after op 7), identify (op 9 false), resume (after the missed ACK).
        assert_eq!(*ops.lock().unwrap(), vec![2, 6, 2, 6]);
        let seen = seen.0.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "established resumed=false",
                "MESSAGE_CREATE",
                "established resumed=true",
                "established resumed=false",
            ]
        );
        // The second identify waited at least 6 s after the first.
        assert!(started.elapsed() >= IDENTIFY_GAP);
    }

    /// A followed presence goes out with identify as it is then, and later changes as op 3, at
    /// most one per gap: two changes within the gap after identify go as one, the newest, once
    /// the gap has passed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_presence_follows_its_changes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::text(
                json!({"op": 10, "d": {"heartbeat_interval": 30_000}}).to_string(),
            ))
            .await
            .unwrap();
            let mut frames: Vec<(Value, Instant)> = Vec::new();
            let mut ready_tx = Some(ready_tx);
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                let at = Instant::now();
                if v["op"] == 2 {
                    let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "s1",
                        "resume_gateway_url": format!("ws://127.0.0.1:{port}")}});
                    ws.send(Message::text(ready.to_string())).await.unwrap();
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(());
                    }
                }
                let presence = v["op"] == 3;
                frames.push((v, at));
                if presence {
                    break;
                }
            }
            frames
        });
        let gap = Duration::from_millis(600);
        let (tx, rx) = watch::channel(presence_of(
            crate::jobs::ops::render::LeadState::Idle,
            crate::config::Language::English,
        ));
        let gateway = Gateway {
            url: WsUrl::parse(&format!("ws://127.0.0.1:{port}")).unwrap(),
            token: "t".into(),
            intents: intents(true, false),
            ops: None,
            presence: Some(rx),
            presence_gap: gap,
        };
        let seen = Arc::new(Seen::default());
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = tokio::spawn(async move { gateway.run(&seen, stop_rx).await });
        timeout(Duration::from_secs(10), ready_rx)
            .await
            .unwrap()
            .unwrap();
        // READY has to reach the client before a change can go out as op 3.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let state = |s| presence_of(s, crate::config::Language::English);
        tx.send_replace(state(crate::jobs::ops::render::LeadState::Working));
        tx.send_replace(state(crate::jobs::ops::render::LeadState::Held));
        let frames = timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        let _ = stop_tx.send(true);
        let _ = client.await;
        let (identify, identified) = &frames[0];
        assert_eq!(identify["op"], 2);
        assert_eq!(identify["d"]["presence"]["status"], "online");
        assert_eq!(
            identify["d"]["presence"]["activities"][0]["state"],
            "Cataly: idle"
        );
        let (change, changed) = frames.last().unwrap();
        assert_eq!(change["op"], 3);
        assert_eq!(change["d"]["status"], "dnd", "only the newest goes");
        assert_eq!(change["d"]["activities"][0]["state"], "Cataly: held");
        assert!(
            changed.duration_since(*identified) >= gap.saturating_sub(Duration::from_millis(50)),
            "the change waited for the gap"
        );
    }
}
