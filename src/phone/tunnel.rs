//! How Twilio reaches the call's local listener: a `cloudflared` quick tunnel started for the call
//! and stopped after it, so nothing listens between calls. A new quick-tunnel name may not be in
//! this machine's resolver yet (and a first miss can stay cached), so readiness is checked by
//! resolving the name through public DNS over HTTPS and asking `/health` at that address; Twilio
//! resolves the name on its own side.

use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use hyper::Method;
use hyper::header::{ACCEPT, HeaderValue};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use crate::config::phone::TunnelKind;
use crate::relay::http::{self, Base, Kind, Outcome, Policy, Request};
use crate::sys::command::{self, Finished, Output, Spec};

/// How long `cloudflared` may take to print its address.
const URL_WAIT: Duration = Duration::from_secs(40);
/// How long the address may take to answer once printed.
const READY_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(250);
const LOG_CAP: u64 = 256 * 1024;

/// An open tunnel.
pub(crate) struct Tunnel {
    /// `https://…` (or `http://127.0.0.1:<port>` for loopback).
    pub(crate) base: String,
    stop: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<Finished>>,
}

impl Tunnel {
    /// The WebSocket form of `base` with `path`.
    pub(crate) fn ws_url(&self, path: &str) -> String {
        let base = self
            .base
            .strip_prefix("https://")
            .map(|h| format!("wss://{h}"))
            .or_else(|| {
                self.base
                    .strip_prefix("http://")
                    .map(|h| format!("ws://{h}"))
            })
            .unwrap_or_else(|| self.base.clone());
        format!("{base}{path}")
    }

    /// Stops `cloudflared` (TERM, then KILL after the grace) and waits for it.
    pub(crate) async fn close(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// The quick-tunnel address in `cloudflared`'s output.
fn address(log: &str) -> Option<String> {
    let re = regex::Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com").ok()?;
    re.find(log).map(|m| m.as_str().to_string())
}

/// Opens the tunnel to `127.0.0.1:<port>`; `life` bounds `cloudflared` itself.
pub(crate) async fn open(
    kind: TunnelKind,
    program: &str,
    port: u16,
    log: &Path,
    life: Duration,
) -> Result<Tunnel, String> {
    if kind == TunnelKind::Loopback {
        return Ok(Tunnel {
            base: format!("http://127.0.0.1:{port}"),
            stop: None,
            task: None,
        });
    }
    let argv = [
        program.to_string(),
        "tunnel".into(),
        "--no-autoupdate".into(),
        "--url".into(),
        format!("http://127.0.0.1:{port}"),
    ];
    let spec = Spec {
        argv: &argv,
        cwd: None,
        env: &[],
        timeout: life,
        kill_grace: Duration::from_secs(3),
        output_cap: LOG_CAP,
        output: Output::Files {
            stdout: log,
            stderr: None,
        },
    };
    let running = command::spawn(&spec).map_err(|e| {
        format!("{e}; install cloudflared (macOS: brew install cloudflared) or set [phone] cloudflared to its path")
    })?;
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(running.wait(Some(stopped)));
    let mut tunnel = Tunnel {
        base: String::new(),
        stop: Some(stop),
        task: Some(task),
    };
    match ready(&mut tunnel, log).await {
        Ok(()) => Ok(tunnel),
        Err(e) => {
            tunnel.close().await;
            Err(e)
        }
    }
}

async fn ready(tunnel: &mut Tunnel, log: &Path) -> Result<(), String> {
    let started = Instant::now();
    let base = loop {
        if let Some(found) = std::fs::read_to_string(log)
            .ok()
            .as_deref()
            .and_then(address)
        {
            break found;
        }
        if tunnel.task.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(format!(
                "cloudflared stopped before giving an address; see {}",
                log.display()
            ));
        }
        if started.elapsed() > URL_WAIT {
            return Err(format!(
                "cloudflared gave no address in {} s; see {}",
                URL_WAIT.as_secs(),
                log.display()
            ));
        }
        sleep(POLL).await;
    };
    let host = base.trim_start_matches("https://").to_string();
    let started = Instant::now();
    loop {
        for ip in resolve(&host).await {
            if http::status_at(ip, &host, "/health").await == Ok(200) {
                tunnel.base = base;
                return Ok(());
            }
        }
        if tunnel.task.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(format!("cloudflared stopped; see {}", log.display()));
        }
        if started.elapsed() > READY_WAIT {
            return Err(format!(
                "the tunnel did not answer within {} s",
                READY_WAIT.as_secs()
            ));
        }
        sleep(Duration::from_secs(1)).await;
    }
}

/// IPv4 addresses of `host` from public DNS over HTTPS (Cloudflare, then Google), else the system
/// resolver.
async fn resolve(host: &str) -> Vec<IpAddr> {
    for (server, path) in [
        ("https://1.1.1.1", "/dns-query"),
        ("https://8.8.8.8", "/resolve"),
    ] {
        let Ok(base) = Base::parse(server) else {
            continue;
        };
        let path = format!("{path}?name={host}&type=A");
        let req = Request {
            method: Method::GET,
            path: &path,
            headers: vec![(ACCEPT, HeaderValue::from_static("application/dns-json"))],
            json: None,
            kind: Kind::Read,
        };
        let policy = Policy {
            attempt: Duration::from_secs(5),
            attempts: 1,
            budget: Duration::ZERO,
        };
        if let Outcome::Done(r) = http::call(&base, &req, policy, |_| {}).await {
            let ips = answers(&serde_json::from_slice(&r.body).unwrap_or_default());
            if !ips.is_empty() {
                return ips;
            }
        }
    }
    tokio::net::lookup_host((host, 443))
        .await
        .map_or_else(|_| Vec::new(), |a| a.map(|s| s.ip()).collect())
}

/// The A records of a DNS JSON answer.
fn answers(v: &Value) -> Vec<IpAddr> {
    v["Answer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["type"] == 1)
        .filter_map(|a| a["data"].as_str()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_address_and_dns_answers_are_read() {
        let log = "INF +----+\nINF |  https://brave-owl-123.trycloudflare.com  |\nINF Registered";
        assert_eq!(
            address(log).as_deref(),
            Some("https://brave-owl-123.trycloudflare.com")
        );
        assert_eq!(address("INF starting"), None);
        let v = json!({"Answer": [{"type": 5, "data": "x."}, {"type": 1, "data": "192.0.2.7"}]});
        assert_eq!(answers(&v), vec!["192.0.2.7".parse::<IpAddr>().unwrap()]);
        let t = Tunnel {
            base: "https://a.example".into(),
            stop: None,
            task: None,
        };
        assert_eq!(t.ws_url("/stream/x"), "wss://a.example/stream/x");
    }

    #[tokio::test]
    async fn a_missing_cloudflared_is_named_with_the_fix() {
        let dir = crate::sys::fs::tests::scratch("phone-tunnel");
        let err = open(
            TunnelKind::Cloudflared,
            "/nonexistent/cloudflared",
            9,
            &dir.join("t.log"),
            Duration::from_secs(5),
        )
        .await
        .err()
        .unwrap();
        assert!(err.contains("brew install cloudflared"), "{err}");
    }
}
