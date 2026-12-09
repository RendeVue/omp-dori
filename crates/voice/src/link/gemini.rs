//! The Gemini Live transport: `wss://<api>/ws/…GenerativeService.BidiGenerateContent` with the key
//! in `x-goog-api-key`, a `setup` message first. Input audio goes out as base64 PCM in
//! `realtimeInput.audio`; output audio comes back in the parts of `serverContent.modelTurn` and
//! leaves the link as samples, while every other server message stays an event. Gemini sends its
//! JSON in text or binary frames; both are read.
//!
//! Gemini ends each connection after about ten minutes and announces it with `goAway`. The link
//! then waits for the next resumption checkpoint (`sessionResumptionUpdate`), so the move falls
//! between model turns, or for the old connection to end, whichever comes first. From then on (or
//! from a write the ending connection refuses) what the session sends is held back; a second
//! connection resumes the session from the newest handle, and once it is set up the held messages
//! go out on it in order, except a result for a call made after that checkpoint, which the resumed
//! session never made. What the old connection still sends is read to its end. The session above
//! sees one link. Without any handle (the server had none to give yet) the connection simply ends.
//! When the session ends the call, the link reads what the provider already sent before `Closed`.

use std::collections::{HashSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::{Endpoint, Link, LinkEvent, Out, RealtimeLink};
use crate::audio::samples;
use crate::host::{Io, VoiceHost};
use crate::text::short;

/// Path of the Gemini Live endpoint (API version `v1beta`).
pub const GEMINI_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
/// Handshake deadline after the connection is open; for a resumed connection, until its
/// `setupComplete`.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// One write may take this long.
const WRITE: Duration = Duration::from_secs(5);
/// Largest provider message.
const FRAME_MAX: usize = 16 * 1024 * 1024;
/// The input audio format: what the call sends every provider.
const INPUT_MIME: &str = "audio/pcm;rate=24000";
/// Messages held while a resumed connection is set up: more than the handshake deadline's worth
/// of paced input audio.
const HELD_MAX: usize = 1024;

type Socket = WebSocketStream<Box<dyn Io>>;
/// A resumed connection once set up, with any usage its `setupComplete` carried.
type Resuming = Pin<Box<dyn Future<Output = Result<(Socket, Option<Value>), String>> + Send>>;

/// The Gemini Live transport.
pub struct Gemini;

impl RealtimeLink for Gemini {
    async fn open<H: VoiceHost>(
        host: &Arc<H>,
        endpoint: &Endpoint,
        key: &str,
        setup: Value,
    ) -> Result<Link, String> {
        let ws = connect(host.as_ref(), endpoint, key, &setup).await?;
        let (mut link, out_rx, in_tx) = Link::new();
        let resume = Resume {
            host: Arc::clone(host),
            endpoint: endpoint.clone(),
            key: key.to_string(),
            setup,
        };
        link.task = tokio::spawn(run(ws, resume, out_rx, in_tx));
        Ok(link)
    }
}

/// What a resumed connection needs.
struct Resume<H> {
    host: Arc<H>,
    endpoint: Endpoint,
    key: String,
    setup: Value,
}

impl<H: VoiceHost> Resume<H> {
    /// Connects again with `handle` and returns the socket once the session is set up on it.
    fn start(&self, handle: &str) -> Resuming {
        let (host, endpoint, key) = (
            Arc::clone(&self.host),
            self.endpoint.clone(),
            self.key.clone(),
        );
        let mut setup = self.setup.clone();
        if let Some(fields) = setup.as_object_mut() {
            fields.insert("sessionResumption".into(), json!({"handle": handle}));
        }
        Box::pin(async move {
            timeout(HANDSHAKE, async {
                let mut ws = connect(host.as_ref(), &endpoint, &key, &setup).await?;
                loop {
                    let text = match ws.next().await {
                        Some(Ok(m)) => match text_of(m) {
                            Frame::Text(t) => t,
                            Frame::Close(why) => return Err(why),
                            Frame::Other => continue,
                            Frame::Malformed => return Err("malformed provider message".into()),
                        },
                        Some(Err(e)) => {
                            return Err(format!("socket error: {}", short(&e.to_string())));
                        }
                        None => return Err("the provider closed the socket".into()),
                    };
                    let v: Value = serde_json::from_str(&text)
                        .map_err(|_| "malformed provider message".to_string())?;
                    if v.get("setupComplete").is_some() {
                        return Ok((ws, v.get("usageMetadata").cloned()));
                    }
                }
            })
            .await
            .map_err(|_| "the resumed session was not set up within 10 s".to_string())?
        })
    }
}

/// Opens one connection and sends `setup`.
async fn connect<H: VoiceHost>(
    host: &H,
    endpoint: &Endpoint,
    key: &str,
    setup: &Value,
) -> Result<Socket, String> {
    let io = host
        .connect(endpoint.tls, &endpoint.host, endpoint.port)
        .await?;
    let scheme = if endpoint.tls { "wss" } else { "ws" };
    let url = format!(
        "{scheme}://{}:{}{GEMINI_PATH}",
        endpoint.host, endpoint.port
    );
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad realtime URL: {e}"))?;
    let key = HeaderValue::from_str(key)
        .map_err(|_| "the key holds characters a header cannot carry".to_string())?;
    request.headers_mut().insert("x-goog-api-key", key);
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX))
        .max_frame_size(Some(FRAME_MAX));
    let (mut ws, _) = timeout(
        HANDSHAKE,
        tokio_tungstenite::client_async_with_config(request, io, Some(config)),
    )
    .await
    .map_err(|_| "realtime handshake timed out".to_string())?
    .map_err(|e| format!("realtime handshake failed: {}", short(&e.to_string())))?;
    let first = json!({"setup": setup});
    timeout(WRITE, ws.send(Message::text(first.to_string())))
        .await
        .map_err(|_| "setup write timed out".to_string())?
        .map_err(|e| format!("setup write failed: {e}"))?;
    Ok(ws)
}

/// A frame as the link reads it.
enum Frame {
    /// A JSON text, from a text or a binary frame.
    Text(String),
    /// The provider closed the connection; why.
    Close(String),
    /// A binary frame that is not UTF-8.
    Malformed,
    /// Ping, pong and the like.
    Other,
}

fn text_of(m: Message) -> Frame {
    match m {
        Message::Text(t) => Frame::Text(t.as_str().to_string()),
        Message::Binary(b) => String::from_utf8(b.to_vec()).map_or(Frame::Malformed, Frame::Text),
        Message::Close(c) => Frame::Close(closed(c.as_ref())),
        _ => Frame::Other,
    }
}

/// Carries the session until it ends, moving to a resumed connection when the server asks.
#[allow(
    clippy::too_many_lines,
    reason = "one select loop: the handoff's states read best in one place"
)]
async fn run<H: VoiceHost>(
    mut ws: Socket,
    resume: Resume<H>,
    mut out_rx: mpsc::Receiver<Out>,
    in_tx: mpsc::Sender<LinkEvent>,
) {
    // The newest checkpoint the session can be resumed from.
    let mut handle: Option<String> = None;
    // Function calls made since that checkpoint: a session resumed from it never made them.
    let mut calls_after: HashSet<String> = HashSet::new();
    // The current connection announced its end.
    let mut leaving = false;
    // The current connection is still read; false once it ended during a handoff.
    let mut reading = true;
    // What the session sends goes into `held` for the resumed connection: from the moment the
    // move begins, or once the ending connection refused a write.
    let mut holding = false;
    let mut resuming: Option<Resuming> = None;
    let mut held: VecDeque<String> = VecDeque::new();
    let mut by_session = false;
    let reason = 'run: loop {
        tokio::select! {
            out = out_rx.recv() => {
                let msg = match out {
                    None | Some(Out::Close) => {
                        by_session = true;
                        break "closed by the session".to_string();
                    }
                    Some(Out::Event(v)) => v.to_string(),
                    Some(Out::Audio(pcm)) => json!({"realtimeInput": {"audio": {
                        "data": crate::b64::encode(&pcm), "mimeType": INPUT_MIME}}})
                    .to_string(),
                };
                if holding {
                    if held.len() >= HELD_MAX {
                        break "the resumed session took too long to set up".into();
                    }
                    held.push_back(msg);
                    continue;
                }
                match timeout(WRITE, ws.send(Message::text(msg.clone()))).await {
                    Ok(Ok(())) => {}
                    // The ending connection refused it: it waits for the resumed one, which starts
                    // at the next checkpoint or when this connection is gone.
                    Ok(Err(_)) | Err(_) if leaving => {
                        held.push_back(msg);
                        holding = true;
                    }
                    Ok(Err(e)) => break format!("write failed: {e}"),
                    Err(_) => break "write took over 5 s".into(),
                }
            }
            incoming = ws.next(), if reading => {
                let frame = match incoming {
                    Some(Ok(m)) => text_of(m),
                    Some(Err(e)) => Frame::Close(format!("socket error: {}", short(&e.to_string()))),
                    None => Frame::Close("the provider closed the socket".into()),
                };
                let text = match frame {
                    Frame::Text(t) => t,
                    Frame::Other => continue,
                    Frame::Malformed => {
                        if in_tx.send(LinkEvent::Malformed).await.is_err() {
                            break "session gone".into();
                        }
                        continue;
                    }
                    // The announced end: the session moves now, from the newest checkpoint.
                    Frame::Close(_) if leaving && (resuming.is_some() || handle.is_some()) => {
                        reading = false;
                        holding = true;
                        if resuming.is_none() {
                            resuming = handle.as_deref().map(|h| resume.start(h));
                        }
                        continue;
                    }
                    Frame::Close(why) => break why,
                };
                let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
                    if in_tx.send(LinkEvent::Malformed).await.is_err() {
                        break "session gone".into();
                    }
                    continue;
                };
                // Transport control stays here; usage riding along goes up with the rest.
                if let Some(u) = take(&mut v, "sessionResumptionUpdate")
                    && u.get("resumable").and_then(Value::as_bool) == Some(true)
                    && let Some(h) = u
                        .get("newHandle")
                        .and_then(Value::as_str)
                        .filter(|h| !h.is_empty())
                    && resuming.is_none()
                {
                    handle = Some(h.to_string());
                    calls_after.clear();
                    // The first checkpoint after the announcement is where the session moves.
                    if leaving {
                        holding = true;
                        resuming = Some(resume.start(h));
                    }
                }
                if take(&mut v, "goAway").is_some() {
                    leaving = true;
                }
                if v.as_object().is_some_and(serde_json::Map::is_empty) {
                    continue;
                }
                calls_after.extend(call_ids(&v, "/toolCall/functionCalls"));
                for event in decode(v) {
                    if in_tx.send(event).await.is_err() {
                        break 'run "session gone".into();
                    }
                }
            }
            fresh = async {
                match resuming.as_mut() {
                    Some(f) => f.await,
                    None => std::future::pending().await,
                }
            }, if resuming.is_some() => {
                resuming = None;
                let (new, usage) = match fresh {
                    Ok(set_up) => set_up,
                    Err(e) => break format!("the session could not be resumed: {e}"),
                };
                // What the old connection still sends (a last usage report) is read to its end.
                let mut old = std::mem::replace(&mut ws, new);
                let tx = in_tx.clone();
                tokio::spawn(async move { drain(&mut old, &tx).await });
                (leaving, reading, holding) = (false, true, false);
                if let Some(u) = usage
                    && in_tx
                        .send(LinkEvent::Event(json!({"usageMetadata": u})))
                        .await
                        .is_err()
                {
                    break "session gone".into();
                }
                while let Some(msg) = held.pop_front() {
                    // A result for a call made after the checkpoint would answer a call the
                    // resumed session never made: it stays back.
                    let orphan = serde_json::from_str::<Value>(&msg).is_ok_and(|m| {
                        call_ids(&m, "/toolResponse/functionResponses")
                            .iter()
                            .any(|id| calls_after.contains(id))
                    });
                    if orphan {
                        continue;
                    }
                    match timeout(WRITE, ws.send(Message::text(msg))).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => break 'run format!("write failed: {e}"),
                        Err(_) => break 'run "write took over 5 s".into(),
                    }
                }
                calls_after.clear();
            }
        }
    };
    if by_session {
        // The session ends the call: what the provider already sent (the last usage report and
        // transcript) is read before `Closed`.
        drain(&mut ws, &in_tx).await;
    }
    let _ = in_tx.send(LinkEvent::Closed(reason)).await;
    let _ = timeout(WRITE, ws.close(None)).await;
}

/// Closes `ws` and passes on what the provider still sends until it closes too, for at most 5 s.
/// Transport control is dropped; a malformed message no longer matters to an ending connection.
async fn drain(ws: &mut Socket, in_tx: &mpsc::Sender<LinkEvent>) {
    let _ = timeout(WRITE, async {
        let _ = ws.close(None).await;
        while let Some(Ok(m)) = ws.next().await {
            let text = match text_of(m) {
                Frame::Text(t) => t,
                Frame::Close(_) => return,
                Frame::Malformed | Frame::Other => continue,
            };
            let Ok(mut v) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            take(&mut v, "sessionResumptionUpdate");
            take(&mut v, "goAway");
            if v.as_object().is_some_and(serde_json::Map::is_empty) {
                continue;
            }
            for event in decode(v) {
                if !matches!(event, LinkEvent::Malformed) && in_tx.send(event).await.is_err() {
                    return;
                }
            }
        }
    })
    .await;
}

/// The `id`s of the function calls or responses at `pointer`.
fn call_ids(v: &Value, pointer: &str) -> Vec<String> {
    v.pointer(pointer)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Removes `key` from a server message and returns its value.
fn take(v: &mut Value, key: &str) -> Option<Value> {
    v.as_object_mut().and_then(|o| o.remove(key))
}

/// One server message as link events: each output audio part becomes samples, and what else the
/// message holds stays one event (without the audio). A message that is not a JSON object is a
/// provider failure.
fn decode(mut v: Value) -> Vec<LinkEvent> {
    if !v.is_object() {
        return vec![LinkEvent::Malformed];
    }
    let mut out = Vec::new();
    let parts = v
        .pointer_mut("/serverContent/modelTurn")
        .map(Value::take)
        .and_then(|turn| turn.get("parts").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    for part in &parts {
        let Some(data) = part.get("inlineData") else {
            continue;
        };
        if !data["mimeType"]
            .as_str()
            .is_some_and(|m| m.starts_with("audio/pcm"))
        {
            continue;
        }
        match data["data"].as_str().and_then(crate::b64::decode) {
            Some(bytes) => out.push(LinkEvent::Audio(samples(&bytes))),
            None => return vec![LinkEvent::Malformed],
        }
    }
    if let Some(content) = v.get_mut("serverContent").and_then(Value::as_object_mut) {
        content.remove("modelTurn");
        if content.is_empty() {
            v.as_object_mut().map(|o| o.remove("serverContent"));
        }
    }
    if v.as_object().is_some_and(|o| !o.is_empty()) {
        out.push(LinkEvent::Event(v));
    }
    out
}

/// Why the provider closed the socket: Gemini names a refused setup, key or quota in the close
/// frame's reason.
fn closed(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
    match frame {
        None => "closed by the provider".into(),
        Some(c) if c.reason.is_empty() => {
            format!("closed by the provider ({})", u16::from(c.code))
        }
        Some(c) => format!(
            "closed by the provider ({}: {})",
            u16::from(c.code),
            short(&c.reason)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_parts_become_samples_and_the_rest_an_event() {
        let audio = crate::b64::encode(&[1, 0, 2, 0]);
        let v = json!({"serverContent": {"modelTurn": {"parts": [
            {"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": audio}},
            {"text": "thinking"}]},
            "outputTranscription": {"text": "hi"}}});
        let events = decode(v);
        assert!(
            matches!(&events[..], [LinkEvent::Audio(s), LinkEvent::Event(e)]
            if *s == vec![1, 2] && e == &json!({"serverContent": {"outputTranscription": {"text": "hi"}}}))
        );
        let only_audio = json!({"serverContent": {"modelTurn": {"parts": [
            {"inlineData": {"mimeType": "audio/pcm", "data": audio}}]}}});
        assert!(matches!(&decode(only_audio)[..], [LinkEvent::Audio(_)]));
        let bad = json!({"serverContent": {"modelTurn": {"parts": [
            {"inlineData": {"mimeType": "audio/pcm", "data": "!"}}]}}});
        assert!(matches!(&decode(bad)[..], [LinkEvent::Malformed]));
        assert!(matches!(&decode(json!([1]))[..], [LinkEvent::Malformed]));
        let usage = json!({"usageMetadata": {"totalTokenCount": 3}});
        assert!(matches!(&decode(usage.clone())[..], [LinkEvent::Event(e)] if *e == usage));
    }

    #[test]
    fn binary_frames_carry_json_too() {
        let json = r#"{"setupComplete":{}}"#;
        assert!(matches!(text_of(Message::binary(json.as_bytes().to_vec())),
            Frame::Text(t) if t == json));
        assert!(matches!(text_of(Message::text(json)), Frame::Text(t) if t == json));
        assert!(matches!(
            text_of(Message::binary(vec![0xff, 0xfe])),
            Frame::Malformed
        ));
    }
}
