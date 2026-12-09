//! The call's local listener on `127.0.0.1` at a free port: `GET /health` for the tunnel check,
//! and one WebSocket upgrade at `/stream/<token>` for Twilio's media stream. Anything else is
//! refused; a second stream for the same call is refused too.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

/// The longest request head read.
const HEAD_MAX: usize = 8 * 1024;
/// How long a client may take to send its request head.
const HEAD_WAIT: Duration = Duration::from_secs(10);
/// Largest media-stream message (Twilio sends 20 ms frames).
const FRAME_MAX: usize = 1024 * 1024;

/// A call's media-stream WebSocket: accepted from Twilio, or opened to 한국AI통신.
pub(crate) type Stream = crate::relay::http::WebSocket;

/// The media stream arriving, or why it never will.
pub(crate) type Arrival = Result<Stream, String>;

/// The running listener.
pub(crate) struct Listener {
    pub(crate) port: u16,
    pub(crate) streams: mpsc::Receiver<Arrival>,
    task: JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Binds a free loopback port and serves until dropped.
pub(crate) async fn bind(token: String) -> Result<Listener, String> {
    let tcp = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("no local port for the call: {e}"))?;
    let port = tcp
        .local_addr()
        .map_err(|e| format!("no local port for the call: {e}"))?
        .port();
    let (tx, streams) = mpsc::channel(1);
    let claimed = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(async move {
        let token = Arc::new(token);
        loop {
            let Ok((conn, _)) = tcp.accept().await else {
                continue;
            };
            let (tx, token, claimed) = (tx.clone(), Arc::clone(&token), Arc::clone(&claimed));
            tokio::spawn(async move {
                if let Some(ws) = serve(conn, &token, &claimed).await {
                    let _ = tx.try_send(Ok(ws));
                }
            });
        }
    });
    Ok(Listener {
        port,
        streams,
        task,
    })
}

/// Reads up to the end of the request head.
async fn head(conn: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = conn.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return String::from_utf8(buf).ok();
        }
        if buf.len() > HEAD_MAX {
            return None;
        }
    }
}

async fn reply(conn: &mut TcpStream, status: &str, body: &str) {
    let text = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = conn.write_all(text.as_bytes()).await;
    let _ = conn.shutdown().await;
}

async fn serve(mut conn: TcpStream, token: &str, claimed: &AtomicBool) -> Option<Stream> {
    let stream_path = format!("/stream/{token}");
    let head = timeout(HEAD_WAIT, head(&mut conn)).await.ok().flatten()?;
    let mut lines = head.split("\r\n");
    let request = lines.next()?;
    let mut parts = request.split(' ');
    let (method, path) = (parts.next()?, parts.next()?);
    let header = |name: &str| {
        head.split("\r\n").skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };
    if method == "GET" && path == "/health" {
        reply(&mut conn, "200 OK", "ok").await;
        return None;
    }
    let upgrade = header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    if method != "GET" || path != stream_path.as_str() || !upgrade {
        reply(&mut conn, "404 Not Found", "").await;
        return None;
    }
    if claimed.swap(true, Ordering::AcqRel) {
        reply(&mut conn, "409 Conflict", "").await;
        return None;
    }
    let key = header("sec-websocket-key")?;
    let accept = derive_accept_key(key.as_bytes());
    let text = format!(
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
    );
    conn.write_all(text.as_bytes()).await.ok()?;
    let _ = conn.set_nodelay(true);
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX))
        .max_frame_size(Some(FRAME_MAX));
    let io: Box<dyn crate::relay::http::Io> = Box::new(conn);
    Some(WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn health_answers_and_only_the_token_path_upgrades() {
        let mut l = bind("tok".into()).await.unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", l.port)).await.unwrap();
        c.write_all(b"GET /health HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).await.unwrap();
        assert!(
            out.starts_with("HTTP/1.1 200") && out.ends_with("ok"),
            "{out}"
        );
        let l_port = l.port;
        let open = |path: &'static str| async move {
            let tcp = TcpStream::connect(("127.0.0.1", l_port)).await.unwrap();
            tokio_tungstenite::client_async(format!("ws://127.0.0.1:{l_port}{path}"), tcp).await
        };
        assert!(open("/stream/nope").await.is_err());
        let (mut ws, _) = open("/stream/tok").await.unwrap();
        assert!(open("/stream/tok").await.is_err(), "one stream per call");
        let mut server = l.streams.recv().await.unwrap().unwrap();
        ws.send(Message::text("{\"event\":\"connected\"}"))
            .await
            .unwrap();
        let got = server.next().await.unwrap().unwrap();
        assert_eq!(
            got.into_text().unwrap().as_str(),
            "{\"event\":\"connected\"}"
        );
    }
}
