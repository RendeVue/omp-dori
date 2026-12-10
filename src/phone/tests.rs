//! Whole calls against a fake carrier (Twilio or 한국AI통신: REST and the phone's media stream), a
//! fake GPT-Live session
//! and a fake Responses model, all on loopback: the owner's corrections, ending only on his word,
//! the idle rule, a dropped model socket, a hang-up and a hub stop. No real key or phone is used.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::bridge::{Lead, LeadAsk, Setup};
use super::call::{self, Plan};
use super::{Line, answer, koreaaitel, twilio, ulaw};
use crate::config::Language;
use crate::config::phone::TunnelKind;
use crate::relay::http::Base;

// Fake SIDs, split so secret scanners do not take them for real ones.
const ACCOUNT: &str = concat!("AC", "0123456789abcdef", "0123456789abcdef");
const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const CALL: &str = "CA0123456789abcdef0123456789abcdef";
const KAT_ACCOUNT: &str = "AC1a2b3c4d";
const KAT_KEY: &str = "kat-fake-0000";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Carrier {
    Twilio,
    KoreaAiTel,
}

/// One step of the fake model's script.
#[derive(Clone)]
enum Step {
    /// Cataly says this (transcript and voiced audio).
    Say(&'static str),
    /// The owner says this (input transcript).
    Hear(&'static str),
    Wait(u64),
    /// The model's socket drops.
    Drop,
    /// The fake phone hangs up.
    HangUp,
    /// The model stays silent until Cataly sends an instruction (it waits for the other side).
    AwaitInstruction,
    /// The model hands the turn to the client (client delegation) with this ID.
    Delegate(&'static str),
    /// The model waits (at most 10 s) for a commentary that holds this text.
    AwaitCommentary(&'static str),
}

#[derive(Default)]
struct Seen {
    hung_up: bool,
    /// Twilio's call state.
    status: String,
    /// Client events the model received, by type.
    model_events: Vec<String>,
    /// The content of each `session.commentary.append` the model received.
    commentary: Vec<String>,
    answer_reads: usize,
    /// Messages to the phone that carried a `streamSid`.
    with_stream_sid: usize,
    /// Audio frames Cataly sent to the phone, and their bytes (G.711 μ-law).
    media_out: usize,
    media_bytes: usize,
    /// 한국AI통신: the control connection is open; calls Cataly refused on it.
    control_open: bool,
    rejected: Vec<String>,
    /// 한국AI통신: calls Cataly placed.
    creates: usize,
    /// The owner's audio the fake phone plays (G.711 μ-law) once `play_at` comes, silence
    /// otherwise.
    play: std::collections::VecDeque<u8>,
    play_at: Option<tokio::time::Instant>,
}

/// How Cataly holds the 한국AI통신 number in a test call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kat {
    /// Its own agent connection for the one call it places.
    PerCall,
    /// The hub's resident connection, lent to the call it places.
    Resident,
    /// The owner called; the hub accepted the call.
    Incoming,
}

type Shared = Arc<Mutex<Seen>>;

fn voiced() -> String {
    let frame: Vec<u8> = (0..160)
        .map(|i| ulaw::encode(if i % 2 == 0 { 5000 } else { -5000 }))
        .collect();
    crate::sys::base64::encode(&frame)
}

/// Reads one request: head and body.
async fn request(conn: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = conn.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = conn.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    let first = head.lines().next()?.to_string();
    Some((first, head, body))
}

async fn respond(conn: &mut TcpStream, status: u16, body: &Value) {
    let body = body.to_string();
    let text = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = conn.write_all(text.as_bytes()).await;
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

async fn upgrade(mut conn: TcpStream, head: &str) -> WebSocketStream<TcpStream> {
    let accept = derive_accept_key(header(head, "sec-websocket-key").unwrap().as_bytes());
    let text = format!(
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
    );
    conn.write_all(text.as_bytes()).await.unwrap();
    WebSocketStream::from_raw_socket(conn, Role::Server, None).await
}

fn form_value(body: &str, key: &str) -> Option<String> {
    body.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| {
            let v = v.replace('+', " ");
            let mut out = Vec::new();
            let b = v.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        })
    })
}

/// Connects to the stream URL in the `TwiML` as Twilio does and runs the fake phone on it.
async fn twilio_phone(twiml: String, seen: Shared, hang: watch::Receiver<bool>) {
    let attr = |name: &str| {
        let tail = twiml.split(&format!("{name}=\"")).nth(1).unwrap();
        tail.split('"').next().unwrap().to_string()
    };
    let (url, token) = (attr("url"), attr("value"));
    let port: u16 = url
        .split(':')
        .nth(2)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (ws, _) = tokio_tungstenite::client_async(url, tcp).await.unwrap();
    let start = json!({"streamSid": "MZ1", "callSid": CALL, "customParameters": {"token": token}});
    phone(ws, start, seen, hang).await;
}

/// The fake phone on an open media stream: says `start`, sends the owner's audio, plays back
/// marks, and hangs up when told.
async fn phone<S>(
    mut ws: WebSocketStream<S>,
    start: Value,
    seen: Shared,
    mut hang: watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::text(json!({"event": "connected"}).to_string()))
        .await
        .unwrap();
    ws.send(Message::text(
        json!({"event": "start", "start": start}).to_string(),
    ))
    .await
    .unwrap();
    seen.lock().unwrap().status = "in-progress".into();
    let mut frames = tokio::time::interval(Duration::from_millis(20));
    let silence = crate::sys::base64::encode(&[0xff; 160]);
    loop {
        tokio::select! {
            _ = hang.changed() => {
                let _ = ws.send(Message::text(json!({"event": "stop"}).to_string())).await;
                let _ = ws.close(None).await;
                seen.lock().unwrap().status = "completed".into();
                return;
            }
            _ = frames.tick() => {
                let payload = {
                    let mut s = seen.lock().unwrap();
                    if s.play_at.is_some_and(|t| tokio::time::Instant::now() >= t) && !s.play.is_empty() {
                        let n = s.play.len().min(160);
                        let mut frame: Vec<u8> = s.play.drain(..n).collect();
                        frame.resize(160, 0xff);
                        crate::sys::base64::encode(&frame)
                    } else {
                        silence.clone()
                    }
                };
                let media = json!({"event": "media", "media": {"payload": payload}});
                if ws.send(Message::text(media.to_string())).await.is_err() {
                    return;
                }
            }
            msg = ws.next() => {
                let Some(Ok(Message::Text(t))) = msg else { return };
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v.get("streamSid").is_some() {
                    seen.lock().unwrap().with_stream_sid += 1;
                }
                if v["event"] == "media" {
                    let audio = crate::sys::base64::decode(v["media"]["payload"].as_str().unwrap()).unwrap();
                    let mut seen = seen.lock().unwrap();
                    seen.media_out += 1;
                    seen.media_bytes += audio.len();
                }
                if v["event"] == "mark" {
                    let back = json!({"event": "mark", "streamSid": "MZ1", "mark": v["mark"]});
                    let _ = ws.send(Message::text(back.to_string())).await;
                }
            }
        }
    }
}

/// Fake Twilio REST: one call.
async fn twilio(seen: Shared, hang: watch::Sender<bool>) -> Base {
    let tcp = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let hang = Arc::new(hang);
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = tcp.accept().await.unwrap();
            let (seen, hang) = (Arc::clone(&seen), Arc::clone(&hang));
            tokio::spawn(async move {
                let Some((first, head, body)) = request(&mut conn).await else {
                    return;
                };
                let basic = crate::sys::base64::encode(format!("{ACCOUNT}:{TOKEN}").as_bytes());
                assert_eq!(
                    header(&head, "authorization"),
                    Some(format!("Basic {basic}"))
                );
                let prefix = format!("/2010-04-01/Accounts/{ACCOUNT}");
                if first.starts_with(&format!("POST {prefix}/Calls.json")) {
                    assert_eq!(form_value(&body, "To").as_deref(), Some("+15555550100"));
                    assert_eq!(form_value(&body, "TimeLimit").as_deref(), Some("1800"));
                    let twiml = form_value(&body, "Twiml").unwrap();
                    seen.lock().unwrap().status = "ringing".into();
                    tokio::spawn(twilio_phone(twiml, Arc::clone(&seen), hang.subscribe()));
                    respond(&mut conn, 201, &json!({"sid": CALL, "status": "queued"})).await;
                } else if first.starts_with(&format!("POST {prefix}/Calls/{CALL}.json")) {
                    assert_eq!(form_value(&body, "Status").as_deref(), Some("completed"));
                    seen.lock().unwrap().hung_up = true;
                    let _ = hang.send(true);
                    seen.lock().unwrap().status = "completed".into();
                    respond(&mut conn, 200, &json!({"sid": CALL, "status": "completed"})).await;
                } else if first.starts_with(&format!("GET {prefix}/Calls/{CALL}.json")) {
                    let status = seen.lock().unwrap().status.clone();
                    respond(
                        &mut conn,
                        200,
                        &json!({"sid": CALL, "status": status, "duration": "42"}),
                    )
                    .await;
                } else {
                    respond(&mut conn, 404, &json!({"message": "no"})).await;
                }
            });
        }
    });
    Base::parse(&format!("http://127.0.0.1:{port}")).unwrap()
}

/// Fake 한국AI통신: the number's control WebSocket, the REST calls (JSON, bearer key) and the
/// media WebSocket, all on one port. On `POST /calls` the owner "answers": the control connection
/// names a media URL, and a call to another number comes in meanwhile (Cataly must refuse it).
#[allow(clippy::too_many_lines)]
async fn koreaaitel_api(seen: Shared, hang: watch::Sender<bool>) -> (Base, u16) {
    let tcp = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let hang = Arc::new(hang);
    let control: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>> = Arc::default();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = tcp.accept().await.unwrap();
            let (seen, hang, control) =
                (Arc::clone(&seen), Arc::clone(&hang), Arc::clone(&control));
            tokio::spawn(async move {
                let Some((first, head, body)) = request(&mut conn).await else {
                    return;
                };
                let prefix = format!("/v1/accounts/{KAT_ACCOUNT}");
                if first.starts_with("GET /media/one-time-7f3a ") {
                    assert_eq!(
                        header(&head, "authorization"),
                        None,
                        "the media URL is its own key"
                    );
                    let ws = upgrade(conn, &head).await;
                    let start = json!({"streamId": "MZ1", "callId": CALL, "accountId": KAT_ACCOUNT,
                        "tracks": ["inbound"], "customParameters": {},
                        "mediaFormat": {"encoding": "audio/x-mulaw", "sampleRate": 8000, "channels": 1}});
                    phone(ws, start, Arc::clone(&seen), hang.subscribe()).await;
                    return;
                }
                assert_eq!(
                    header(&head, "authorization"),
                    Some(format!("Bearer {KAT_KEY}"))
                );
                if first.starts_with(&format!("GET {prefix}/agent/listen?number=07000000111 ")) {
                    let ws = upgrade(conn, &head).await;
                    let (mut tx, mut rx) = ws.split();
                    let hello: Value = match rx.next().await {
                        Some(Ok(Message::Text(t))) => serde_json::from_str(t.as_str()).unwrap(),
                        other => panic!("no hello: {other:?}"),
                    };
                    assert_eq!(hello["event"], "agent.hello");
                    let (out, mut outbox) = tokio::sync::mpsc::unbounded_channel::<Value>();
                    *control.lock().unwrap() = Some(out);
                    seen.lock().unwrap().control_open = true;
                    let reader_seen = Arc::clone(&seen);
                    tokio::spawn(async move {
                        while let Some(Ok(Message::Text(t))) = rx.next().await {
                            let v: Value = serde_json::from_str(t.as_str()).unwrap();
                            if v["event"] == "call.reject" {
                                reader_seen
                                    .lock()
                                    .unwrap()
                                    .rejected
                                    .push(v["callId"].as_str().unwrap().to_string());
                            }
                        }
                        reader_seen.lock().unwrap().control_open = false;
                    });
                    while let Some(v) = outbox.recv().await {
                        if tx.send(Message::text(v.to_string())).await.is_err() {
                            return;
                        }
                    }
                    return;
                }
                let v: Value = serde_json::from_str(&body).unwrap_or_default();
                let send = |v: Value| {
                    if let Some(out) = control.lock().unwrap().as_ref() {
                        let _ = out.send(v);
                    }
                };
                if first.starts_with(&format!("POST {prefix}/calls ")) {
                    assert!(
                        seen.lock().unwrap().control_open,
                        "the control connection comes first"
                    );
                    assert_eq!(
                        v["To"], "01000000100",
                        "Korean numbers are sent domestically"
                    );
                    assert_eq!(v["From"], "07000000111");
                    assert_eq!(v.get("Url"), None, "the call goes to the agent connection");
                    assert_eq!(
                        (v["Record"].clone(), v["Timeout"].clone()),
                        (json!(false), json!(30))
                    );
                    assert!(
                        header(&head, "idempotency-key").is_some(),
                        "a repeat cannot place a second call"
                    );
                    {
                        let mut s = seen.lock().unwrap();
                        s.status = "ringing".into();
                        s.creates += 1;
                    }
                    respond(&mut conn, 201, &json!({"callId": CALL, "status": "queued"})).await;
                    send(
                        json!({"event": "call.incoming", "callId": "CAother", "from": "01000000199"}),
                    );
                    send(json!({"event": "call.outbound_ready", "callId": CALL,
                        "mediaUrl": format!("ws://127.0.0.1:{port}/media/one-time-7f3a")}));
                } else if first.starts_with(&format!("POST {prefix}/calls/{CALL} ")) {
                    assert_eq!(v["Status"], "completed");
                    seen.lock().unwrap().hung_up = true;
                    let _ = hang.send(true);
                    seen.lock().unwrap().status = "completed".into();
                    send(
                        json!({"event": "call.ended", "callId": CALL, "status": "completed", "duration": 42}),
                    );
                    respond(
                        &mut conn,
                        200,
                        &json!({"callId": CALL, "status": "completed"}),
                    )
                    .await;
                } else if first.starts_with(&format!("GET {prefix}/calls/{CALL} ")) {
                    let status = seen.lock().unwrap().status.clone();
                    respond(
                        &mut conn,
                        200,
                        &json!({"callId": CALL, "status": status, "duration": 42}),
                    )
                    .await;
                } else {
                    respond(
                        &mut conn,
                        404,
                        &json!({"error": "not found", "code": "not_found"}),
                    )
                    .await;
                }
            });
        }
    });
    (
        Base::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
        port,
    )
}

/// The fake answer model: the last menu word the owner said.
fn read_answer(input: &str) -> Value {
    let owner: Vec<&str> = input.lines().filter(|l| l.starts_with("Owner:")).collect();
    let last = owner
        .iter()
        .rev()
        .find_map(|l| ["중식", "양식", "한식"].into_iter().find(|w| l.contains(w)));
    let choice = match last {
        Some("한식") => "1",
        Some("양식") => "2",
        _ => "",
    };
    let text = json!({"answer": last.unwrap_or(""), "choice": choice,
        "summary": format!("{} owner lines", owner.len())})
    .to_string();
    json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": text}]}]})
}

/// Fake GPT-Live and Responses on one port.
async fn openai(seen: Shared, script: Vec<Step>, hang: watch::Sender<bool>) -> Base {
    let tcp = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let hang = Arc::new(hang);
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = tcp.accept().await.unwrap();
            let (seen, script, hang) = (Arc::clone(&seen), script.clone(), Arc::clone(&hang));
            tokio::spawn(async move {
                let Some((first, head, body)) = request(&mut conn).await else {
                    return;
                };
                assert_eq!(
                    header(&head, "authorization").as_deref(),
                    Some("Bearer sk-test")
                );
                if first.starts_with("POST /v1/responses") {
                    seen.lock().unwrap().answer_reads += 1;
                    let v: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(v["store"], false);
                    respond(&mut conn, 200, &read_answer(v["input"].as_str().unwrap())).await;
                    return;
                }
                assert!(first.starts_with("GET /v1/live/sessions"), "{first}");
                let ws = upgrade(conn, &head).await;
                live(ws, seen, script, hang).await;
            });
        }
    });
    Base::parse(&format!("http://127.0.0.1:{port}")).unwrap()
}

async fn live(
    ws: WebSocketStream<TcpStream>,
    seen: Shared,
    script: Vec<Step>,
    hang: Arc<watch::Sender<bool>>,
) {
    let (mut tx, mut rx) = ws.split();
    let start: Value = match rx.next().await {
        Some(Ok(Message::Text(t))) => serde_json::from_str(t.as_str()).unwrap(),
        _ => return,
    };
    assert_eq!(start["type"], "session.start");
    assert_eq!(start["session"]["audio"]["format"]["type"], "audio/pcmu");
    let reader_seen = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some(Ok(Message::Text(t))) = rx.next().await {
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            let kind = v["type"].as_str().unwrap_or_default().to_string();
            if kind == "session.commentary.append" {
                let content = v["content"].as_str().unwrap_or_default().to_string();
                reader_seen.lock().unwrap().commentary.push(content);
            }
            if kind != "session.input_audio.append" {
                reader_seen.lock().unwrap().model_events.push(kind);
            }
        }
    });
    let send = |v: Value| Message::text(v.to_string());
    tx.send(send(
        json!({"type": "session.started", "session": {"id": "s1"}}),
    ))
    .await
    .unwrap();
    let mut ms = 0u64;
    for step in script {
        match step {
            Step::Say(text) => {
                tx.send(send(json!({"type": "session.output_transcript.delta", "delta": text, "start_ms": ms})))
                    .await
                    .unwrap();
                for _ in 0..5 {
                    tx.send(send(
                        json!({"type": "session.output_audio.delta", "delta": voiced()}),
                    ))
                    .await
                    .unwrap();
                }
            }
            Step::Hear(text) => {
                tx.send(send(json!({"type": "session.input_transcript.delta", "delta": text, "start_ms": ms})))
                    .await
                    .unwrap();
            }
            Step::Wait(t) => tokio::time::sleep(Duration::from_millis(t)).await,
            Step::Drop => {
                let _ = tx.close().await;
                return;
            }
            Step::HangUp => {
                let _ = hang.send(true);
            }
            Step::Delegate(id) => {
                tx.send(send(
                    json!({"type": "session.delegation.created", "offset_ms": ms,
                    "delegation": {"id": id, "type": "delegation", "target": "client"}}),
                ))
                .await
                .unwrap();
            }
            Step::AwaitCommentary(text) => {
                let until = tokio::time::Instant::now() + Duration::from_secs(10);
                while !seen
                    .lock()
                    .unwrap()
                    .commentary
                    .iter()
                    .any(|c| c.contains(text))
                    && tokio::time::Instant::now() < until
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            Step::AwaitInstruction => {
                while !seen
                    .lock()
                    .unwrap()
                    .model_events
                    .iter()
                    .any(|e| e == "session.instructions.append")
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
        ms += 1000;
    }
    // Keep the session open until the bridge closes it.
    let _ = tokio::time::timeout(Duration::from_secs(60), std::future::pending::<()>()).await;
}

struct Run {
    outcome: call::Outcome,
    seen: Shared,
    _dir: crate::sys::fs::tests::Scratch,
}

async fn place(script: Vec<Step>, idle: Duration, cancel_after: Option<Duration>) -> Run {
    place_with(
        Carrier::Twilio,
        Kat::PerCall,
        script,
        idle,
        cancel_after,
        None,
    )
    .await
}

async fn place_with(
    carrier: Carrier,
    kat: Kat,
    script: Vec<Step>,
    idle: Duration,
    cancel_after: Option<Duration>,
    other: Option<&str>,
) -> Run {
    place_full(
        carrier,
        kat,
        script,
        idle,
        cancel_after,
        other,
        Extra::default(),
    )
    .await
}

/// What only some test calls set: the lead link, and a real GPT-Live in place of the fake one.
#[derive(Default)]
struct Extra {
    lead: Option<Lead>,
    /// The `OpenAI` API base and key.
    live: Option<(Base, String)>,
    /// The owner's audio and how long after the answer it plays.
    play: Option<(Vec<u8>, Duration)>,
}

#[allow(clippy::too_many_lines)]
async fn place_full(
    carrier: Carrier,
    kat: Kat,
    script: Vec<Step>,
    idle: Duration,
    cancel_after: Option<Duration>,
    other: Option<&str>,
    extra: Extra,
) -> Run {
    let dir = crate::sys::fs::tests::scratch("phone-call");
    let seen: Shared = Arc::default();
    if let Some((audio, after)) = extra.play {
        let mut s = seen.lock().unwrap();
        s.play = audio.into();
        s.play_at = Some(tokio::time::Instant::now() + after);
    }
    let (hang, _) = watch::channel(false);
    let mut media_port = 0;
    let (line, to, from) = if carrier == Carrier::Twilio {
        let base = twilio(Arc::clone(&seen), hang.clone()).await;
        let creds = twilio::Credentials::new(ACCOUNT, Some(TOKEN), None).unwrap();
        (
            Line::Twilio(twilio::Twilio::new(base, creds)),
            "+15555550100",
            "+15555550111",
        )
    } else {
        let (base, port) = koreaaitel_api(Arc::clone(&seen), hang.clone()).await;
        media_port = port;
        let creds = koreaaitel::Credentials::new(KAT_ACCOUNT, KAT_KEY).unwrap();
        (
            Line::KoreaAiTel(koreaaitel::KoreaAiTel::new(base, creds)),
            "+821000000100",
            "+827000000111",
        )
    };
    let (api_base, key) = match extra.live {
        Some(real) => {
            // The fake phone's hang-up stays unsent while the real model talks.
            std::mem::forget(hang);
            real
        }
        None => (
            openai(Arc::clone(&seen), script, hang).await,
            "sk-test".to_string(),
        ),
    };
    let plan = Plan {
        id: "test-call".into(),
        dir: dir.to_path_buf(),
        line,
        to: to.into(),
        from: from.into(),
        tunnel: TunnelKind::Loopback,
        cloudflared: "cloudflared".into(),
        max_call: Duration::from_mins(30),
        ring: Duration::from_secs(30),
        talk: Setup {
            api_base: api_base.clone(),
            key: key.clone(),
            model: "gpt-live-1.1".into(),
            voice: "marin".into(),
            language: Language::Korean,
            owner: "주인님".into(),
            question: "오늘 저녁 메뉴".into(),
            options: vec!["1 한식".into(), "2 양식".into()],
            token: String::new(),
            idle_ask: idle,
            idle_end: idle,
            other: other.map(str::to_string),
            inbound: kat == Kat::Incoming,
            lead: extra.lead,
            brief: None,
        },
        reader: answer::Reader {
            base: api_base,
            key,
            model: "gpt-6-luna".into(),
            owner: "Owner".into(),
            other: other.is_some(),
            inbound: kat == Kat::Incoming,
        },
        why: "test".into(),
        agent: None,
        incoming: None,
    };
    let mut plan = plan;
    let mut resident = None;
    match kat {
        Kat::PerCall => {}
        Kat::Resident => {
            let Line::KoreaAiTel(k) = &plan.line else {
                unreachable!()
            };
            let agent = k.agent(&plan.from).await.unwrap();
            plan.agent = Some(agent.clone());
            resident = Some(agent);
        }
        Kat::Incoming => {
            seen.lock().unwrap().status = "in-progress".into();
            plan.incoming = Some(call::Incoming {
                call: CALL.into(),
                media_url: format!("ws://127.0.0.1:{media_port}/media/one-time-7f3a"),
            });
        }
    }
    let (stop, cancel) = watch::channel(false);
    if let Some(after) = cancel_after {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = stop.send(true);
        });
    } else {
        std::mem::forget(stop);
    }
    let outcome = tokio::time::timeout(Duration::from_secs(90), call::run(plan, cancel))
        .await
        .expect("the call ends");
    if let Some(agent) = resident {
        assert!(
            seen.lock().unwrap().control_open,
            "the resident connection outlives the call"
        );
        drop(agent);
    }
    Run {
        outcome,
        seen,
        _dir: dir,
    }
}

fn file(run: &Run, key: &str) -> String {
    std::fs::read_to_string(run.outcome.value["files"][key].as_str().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_wins_and_the_call_ends_only_when_the_owner_says_so() {
    let run = place(
        vec![
            Step::Say("주인님, Cataly입니다. 저녁은 한식과 양식 중 어떤 걸로 할까요?"),
            Step::Wait(300),
            Step::Hear("양식"),
            Step::Say("양식으로 확인할게요. 맞으세요?"),
            Step::Wait(300),
            Step::Hear("아니 중식으로 바꿀게"),
            Step::Say("중식으로 기록했습니다. 더 하실 말씀 있으세요?"),
            // Silence well under the idle rule: Cataly does not hang up on its own.
            Step::Wait(2500),
            Step::Hear("이제 끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        Duration::from_mins(2),
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "owner-ended", "{v:#}");
    assert_eq!(v["answer"], "중식", "{v:#}");
    assert_eq!(
        v["choice"],
        Value::Null,
        "an answer outside the options has no choice"
    );
    assert_eq!(v["status"], "completed");
    assert!(
        run.seen.lock().unwrap().hung_up,
        "Cataly hung up after the goodbye"
    );
    let journal = file(&run, "journal");
    assert!(journal.contains("the owner asked to end the call"));
    assert!(
        journal
            .lines()
            .last()
            .unwrap()
            .contains("\"who\":\"final\"")
    );
    let live: Value = serde_json::from_str(&file(&run, "live")).unwrap();
    assert_eq!(
        (live["final"].clone(), live["answer"].clone()),
        (json!(true), json!("중식"))
    );
    let turns = v["transcript"].as_array().unwrap();
    assert_eq!(turns[1], json!({"who": "owner", "text": "양식"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn silence_asks_once_then_ends_the_call() {
    let run = place(
        vec![Step::Say("주인님, Cataly입니다."), Step::Hear("한식")],
        Duration::from_secs(1),
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "idle-timeout", "{v:#}");
    assert_eq!(v["choice"], "1");
    let seen = run.seen.lock().unwrap();
    assert_eq!(
        seen.model_events
            .iter()
            .filter(|e| *e == "session.instructions.append")
            .count(),
        2,
        "the opening, then the hang-up question once: {:?}",
        seen.model_events
    );
    assert!(seen.hung_up);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_model_socket_still_leaves_the_record_and_hangs_up() {
    let run = place(
        vec![
            Step::Say("주인님, Cataly입니다."),
            Step::Hear("양식으로"),
            Step::Wait(300),
            Step::Drop,
        ],
        Duration::from_mins(2),
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "model-closed", "{v:#}");
    assert_eq!(
        v["answer"], "양식",
        "the answer heard before the drop is kept"
    );
    assert!(run.seen.lock().unwrap().hung_up);
    let result: Value = serde_json::from_str(&file(&run, "result")).unwrap();
    assert_eq!(result["answer"], "양식");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_hanging_up_ends_it_without_a_second_hang_up() {
    let run = place(
        vec![
            Step::Say("주인님, Cataly입니다."),
            Step::Hear("한식"),
            Step::Wait(200),
            Step::HangUp,
        ],
        Duration::from_mins(2),
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "stream-stop", "{v:#}");
    assert_eq!(v["choice"], "1");
    assert!(
        !run.seen.lock().unwrap().hung_up,
        "the call was already over"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_stop_hangs_up_and_writes_the_result() {
    let run = place(
        vec![Step::Say("주인님, Cataly입니다.")],
        Duration::from_mins(2),
        Some(Duration::from_secs(2)),
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "cancelled", "{v:#}");
    assert_eq!(v["answer"], Value::Null, "nothing was answered");
    assert!(run.seen.lock().unwrap().hung_up);
    assert!(std::path::Path::new(v["files"]["result"].as_str().unwrap()).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_koreaaitel_call_takes_the_number_answers_on_its_media_url_and_lets_go() {
    let run = place_with(
        Carrier::KoreaAiTel,
        Kat::PerCall,
        vec![
            Step::Say("주인님, Cataly입니다. 저녁은 한식과 양식 중 어떤 걸로 할까요?"),
            Step::Wait(300),
            Step::Hear("한식"),
            Step::Say("한식으로 기록했습니다. 더 하실 말씀 있으세요?"),
            Step::Wait(300),
            Step::Hear("이제 끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        Duration::from_mins(2),
        None,
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "owner-ended", "{v:#}");
    assert_eq!(v["answer"], "한식", "{v:#}");
    assert_eq!(v["status"], "completed");
    let seen = run.seen.lock().unwrap();
    assert!(seen.hung_up, "Cataly hung up through the 한국AI통신 API");
    assert_eq!(
        seen.with_stream_sid, 0,
        "한국AI통신 messages carry no streamSid"
    );
    assert_eq!(
        seen.rejected,
        ["CAother"],
        "a call coming in meanwhile is refused"
    );
    assert!(
        !seen.control_open,
        "the control connection closes with the call"
    );
    assert!(
        seen.media_out >= 5 && seen.media_bytes >= 5 * 160,
        "Cataly's voice reaches the phone as μ-law media: {} frames, {} bytes",
        seen.media_out,
        seen.media_bytes
    );
}

fn menu_call() -> Vec<Step> {
    vec![
        Step::Say("주인님, Cataly입니다. 저녁은 한식과 양식 중 어떤 걸로 할까요?"),
        Step::Wait(300),
        Step::Hear("한식"),
        Step::Say("한식으로 기록했습니다. 더 하실 말씀 있으세요?"),
        Step::Wait(300),
        Step::Hear("이제 끊어"),
        Step::Wait(200),
        Step::Say("네, 주인님. 끊겠습니다."),
    ]
}

#[tokio::test]
async fn a_call_placed_on_the_hubs_resident_connection_leaves_it_open() {
    let run = place_with(
        Carrier::KoreaAiTel,
        Kat::Resident,
        menu_call(),
        Duration::from_mins(2),
        None,
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "owner-ended", "{v:#}");
    assert_eq!(v["answer"], "한식", "{v:#}");
    let seen = run.seen.lock().unwrap();
    assert!(seen.hung_up);
    assert!(
        seen.rejected.is_empty(),
        "calls coming in are the hub's to answer, not the call's"
    );
    assert!(seen.media_out >= 5, "{} frames", seen.media_out);
}

#[tokio::test]
async fn an_incoming_call_from_the_owner_is_answered_on_its_media_url() {
    let run = place_with(
        Carrier::KoreaAiTel,
        Kat::Incoming,
        vec![
            Step::Say("네, 주인님. Cataly입니다."),
            Step::Wait(300),
            Step::Hear("내일 저녁은 한식으로 예약해 줘"),
            Step::Say(
                "내일 저녁 한식 예약, 통화 끝나고 리드에게 전달하겠습니다. 더 하실 말씀 있으세요?",
            ),
            Step::Wait(300),
            Step::Hear("끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        Duration::from_mins(2),
        None,
        None,
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "owner-ended", "{v:#}");
    assert_eq!(v["answer"], "한식", "{v:#}");
    assert_eq!(v["call_sid"], CALL, "{v:#}");
    let seen = run.seen.lock().unwrap();
    assert_eq!(seen.creates, 0, "an incoming call places no call");
    assert!(seen.hung_up, "Cataly hangs up when he says so");
    assert!(seen.media_out >= 5, "{} frames", seen.media_out);
}

/// The questions the fake lead got: the owner's words and the conversation.
type Questions = Arc<Mutex<Vec<(String, String)>>>;

/// The lead as the hub stands for it in a call: each question is kept, then answered with
/// `reply`, or held unanswered when it is `None`.
fn fake_lead(reply: Option<&'static str>, wait: Duration) -> (Lead, Questions) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<LeadAsk>();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let keep = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(ask) = rx.recv().await {
            keep.lock().unwrap().push((ask.question, ask.context));
            match reply {
                Some(r) => {
                    let _ = ask.reply.send(r.into());
                }
                None => held.push(ask.reply),
            }
        }
    });
    (Lead { ask: tx, wait }, asked)
}

/// The owner calls and asks for status: the lead gets his words with the conversation, and its
/// reply is handed to the model to say, after one "checking" line.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_on_the_owners_call_reaches_the_lead_and_its_reply_is_said() {
    let (lead, asked) = fake_lead(
        Some("빌드는 끝났고 배포는 주인님 승인을 기다립니다."),
        Duration::from_secs(60),
    );
    let run = place_full(
        Carrier::KoreaAiTel,
        Kat::Incoming,
        vec![
            Step::Say("네, 주인님. Cataly입니다."),
            Step::Wait(300),
            Step::Hear("현황 보고해 줘"),
            Step::Delegate("item_q1"),
            Step::Say("잠시만요, 리드에게 확인하고 있습니다."),
            Step::AwaitCommentary("리드의 답:"),
            Step::Say("빌드는 끝났고 배포는 승인을 기다립니다."),
            Step::Wait(300),
            Step::Hear("끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        Duration::from_mins(2),
        None,
        None,
        Extra {
            lead: Some(lead),
            ..Extra::default()
        },
    )
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "owner-ended", "{v:#}");
    {
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].0, "현황 보고해 줘");
        assert!(
            asked[0].1.contains("주인님: 현황 보고해 줘") && asked[0].1.contains("Cataly: 네"),
            "{}",
            asked[0].1
        );
    }
    let seen = run.seen.lock().unwrap();
    assert_eq!(
        seen.commentary,
        [
            "잠시만요, 리드에게 확인하고 있습니다.",
            "리드의 답: 빌드는 끝났고 배포는 주인님 승인을 기다립니다.",
        ]
    );
    let journal = file(&run, "journal");
    assert!(
        journal.contains("asked the lead: 현황 보고해 줘") && journal.contains("the lead answered"),
        "{journal}"
    );
}

/// No reply within the wait: the owner hears once that it comes in the channel, and the idle
/// rule does not count the wait as silence. A lead that cannot be asked is said at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_that_does_not_answer_in_time_or_cannot_be_asked_is_said_so() {
    let (lead, asked) = fake_lead(None, Duration::from_secs(1));
    let run = place_full(
        Carrier::KoreaAiTel,
        Kat::Incoming,
        vec![
            Step::Say("네, 주인님. Cataly입니다."),
            Step::Hear("리드가 뭐래"),
            Step::Delegate("item_q1"),
            Step::AwaitCommentary("리드의 답이 아직 없습니다"),
            Step::Hear("끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        // Shorter than the wait: only the wait keeps the idle question away.
        Duration::from_millis(900),
        None,
        None,
        Extra {
            lead: Some(lead),
            ..Extra::default()
        },
    )
    .await;
    assert_eq!(run.outcome.value["ended_by"], "owner-ended");
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(
        run.seen.lock().unwrap().commentary,
        [
            "잠시만요, 리드에게 확인하고 있습니다.",
            "리드의 답이 아직 없습니다. 통화를 마치면 리드가 채널로 알려 드릴 겁니다.",
        ]
    );
    assert!(file(&run, "journal").contains("no reply from the lead in time"));

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<LeadAsk>();
    drop(rx);
    let gone = Lead {
        ask: tx,
        wait: Duration::from_secs(60),
    };
    let run = place_full(
        Carrier::KoreaAiTel,
        Kat::Incoming,
        vec![
            Step::Say("네, 주인님. Cataly입니다."),
            Step::Hear("리드가 뭐래"),
            Step::Delegate("item_q1"),
            Step::AwaitCommentary("닿지 않습니다"),
            Step::Hear("끊어"),
            Step::Wait(200),
            Step::Say("네, 주인님. 끊겠습니다."),
        ],
        Duration::from_mins(2),
        None,
        None,
        Extra {
            lead: Some(gone),
            ..Extra::default()
        },
    )
    .await;
    assert_eq!(run.outcome.value["ended_by"], "owner-ended");
    assert_eq!(
        run.seen
            .lock()
            .unwrap()
            .commentary
            .last()
            .map(String::as_str),
        Some("지금은 리드에게 바로 닿지 않습니다. 통화를 마친 뒤 리드에게 전달하겠습니다.")
    );
}

/// Owner-gated, never in CI: the same question spoken to the real GPT-Live (fake carrier, fake
/// lead), to see the model delegate and say the lead's reply. About 35 s of GPT-Live.
/// Run: `CATALY_PHONE_LIVE_KEY=<file with the OpenAI key> CATALY_PHONE_LIVE_AUDIO=<the question,
/// raw μ-law 8 kHz> cargo test --lib phone::tests::live_ -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "owner-gated: real GPT-Live"]
async fn live_question_reaches_the_lead_and_its_reply_is_said() {
    let key = std::fs::read_to_string(std::env::var("CATALY_PHONE_LIVE_KEY").unwrap()).unwrap();
    let audio = std::fs::read(std::env::var("CATALY_PHONE_LIVE_AUDIO").unwrap()).unwrap();
    let (lead, asked) = fake_lead(
        Some("J10 전화 목소리는 빌드와 테스트가 끝났고, 배포는 주인님 승인을 기다리고 있습니다."),
        Duration::from_secs(60),
    );
    let run = place_full(
        Carrier::KoreaAiTel,
        Kat::Incoming,
        Vec::new(),
        Duration::from_mins(2),
        Some(Duration::from_secs(35)),
        None,
        Extra {
            lead: Some(lead),
            live: Some((
                Base::parse("https://api.openai.com").unwrap(),
                key.trim().to_string(),
            )),
            play: Some((audio, Duration::from_secs(5))),
        },
    )
    .await;
    let journal = file(&run, "journal");
    println!("{:#}\n{journal}", run.outcome.value["transcript"]);
    let asked = asked.lock().unwrap();
    println!("asked: {asked:?}");
    assert_eq!(asked.len(), 1, "one question reaches the lead");
    assert!(journal.contains("the lead answered"), "{journal}");
    let said = run.outcome.value["transcript"].to_string();
    assert!(
        !said.contains("전달하겠습니다"),
        "an answer read out is not promised to be passed on: {said}"
    );
}

/// A call to someone else: Cataly's own goodbye ends it, and no record holds the full number.
async fn other_call(script: Vec<Step>) -> Run {
    place_with(
        Carrier::KoreaAiTel,
        Kat::PerCall,
        script,
        Duration::from_mins(2),
        None,
        Some("식당에 오늘 저녁 7시 두 명 예약이 되는지 물어봐 주세요."),
    )
    .await
}

fn no_full_number(run: &Run) {
    for key in ["journal", "live", "result"] {
        let text = file(run, key);
        assert!(
            !text.contains("00000100"),
            "{key} keeps only the last digits: {text}"
        );
    }
    assert_eq!(run.outcome.value["callee"], "…0100");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_someone_else_ends_on_catalys_goodbye_and_masks_the_number() {
    let run = other_call(vec![
        Step::Say("안녕하세요, 주인님님의 AI 비서 Cataly입니다. 오늘 저녁 7시 두 명 예약 되나요?"),
        Step::Wait(300),
        Step::Hear("네 7시 가능해요"),
        Step::Say("감사합니다. 이만 끊겠습니다."),
    ])
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "cataly-ended", "{v:#}");
    assert!(run.seen.lock().unwrap().hung_up);
    no_full_number(&run);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_someone_else_ends_when_they_say_goodbye() {
    let run = other_call(vec![
        Step::Say("안녕하세요, 주인님님의 AI 비서 Cataly입니다. 예약 문의드려요."),
        Step::Wait(300),
        Step::Hear("바빠서 이만 끊을게요"),
        Step::Wait(200),
        Step::Say("네, 실례했습니다."),
    ])
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "callee-ended", "{v:#}");
    no_full_number(&run);
}

#[tokio::test(flavor = "multi_thread")]
async fn cataly_speaks_at_once_when_someone_else_answers_in_silence() {
    let run = other_call(vec![
        Step::AwaitInstruction,
        Step::Say("안녕하세요, 주인님님의 AI 비서 Cataly입니다. 오늘 저녁 7시 두 명 예약 되나요?"),
        Step::Wait(300),
        Step::Hear("네 7시 가능해요"),
        Step::Say("감사합니다. 이만 끊겠습니다."),
    ])
    .await;
    let v = &run.outcome.value;
    assert_eq!(v["ended_by"], "cataly-ended", "{v:#}");
    let journal = file(&run, "journal");
    assert!(
        !journal.contains("no opening words yet") && !journal.contains("idle"),
        "the opening is asked for on the answer, not after a wait: {journal}"
    );
    // The first words follow the answer at once (the session started while it rang).
    let at = |line: &str| {
        let v: Value = serde_json::from_str(line).unwrap();
        v["at"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap()
    };
    let answered = journal
        .lines()
        .find(|l| l.contains("in-progress"))
        .map(at)
        .unwrap();
    let first = journal
        .lines()
        .find(|l| l.contains(r#""who":"cataly""#))
        .map(at)
        .unwrap();
    assert!(
        first.duration_since(answered).as_secs_f64() < 2.0,
        "{answered} -> {first}"
    );
    let seen = run.seen.lock().unwrap();
    assert_eq!(
        seen.model_events
            .iter()
            .filter(|e| *e == "session.instructions.append")
            .count(),
        1,
        "asked once"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_opening_that_comes_on_its_own_is_not_asked_for_again() {
    let run = other_call(vec![
        Step::Say("안녕하세요, 주인님님의 AI 비서 Cataly입니다. 예약 문의드려요."),
        Step::Wait(3500),
        Step::Hear("네 가능해요"),
        Step::Say("감사합니다. 이만 끊겠습니다."),
    ])
    .await;
    assert!(!file(&run, "journal").contains("no opening words yet"));
}
