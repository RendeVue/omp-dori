//! Twilio's REST API, the few calls a phone call needs: the account, the caller number, starting a
//! call with inline `TwiML`, reading its state and ending it. Every request uses the hub's one HTTP
//! client and policy (`relay::http`); errors never carry the credentials.

use std::fmt::Write as _;
use std::path::Path;

use hyper::Method;
use hyper::body::Bytes;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::Value;

use crate::relay::http::{self, Base, Kind, Outcome, Policy, Request};

const API: &str = "/2010-04-01";

/// Twilio credentials: the account and either its auth token or an API key and secret.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) account_sid: String,
    /// The Basic auth user: the account SID, or an API key SID (`SK…`).
    user: String,
    secret: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("account_sid", &self.account_sid)
            .finish_non_exhaustive()
    }
}

/// `AC` or `SK` and 32 hex digits.
pub(crate) fn sid(text: &str, prefix: &str) -> bool {
    text.len() == 34
        && text.starts_with(prefix)
        && text.bytes().skip(2).all(|b| b.is_ascii_hexdigit())
}

impl Credentials {
    /// From the account SID and either an auth token, or an API key SID with its secret.
    pub(crate) fn new(
        account_sid: &str,
        auth_token: Option<&str>,
        api_key: Option<(&str, &str)>,
    ) -> Result<Self, String> {
        if !sid(account_sid, "AC") {
            return Err("account_sid: expected AC and 32 hex digits".into());
        }
        let (user, secret) = match (auth_token, api_key) {
            (_, Some((key, secret))) if sid(key, "SK") && !secret.trim().is_empty() => {
                (key.to_string(), secret.trim().to_string())
            }
            (_, Some(_)) => {
                return Err("api_key: expected SK and 32 hex digits, and its secret".into());
            }
            (Some(token), None)
                if token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                (account_sid.to_string(), token.to_string())
            }
            (Some(_), None) => return Err("auth_token: expected 32 hex digits".into()),
            (None, None) => return Err("auth_token is missing".into()),
        };
        Ok(Self {
            account_sid: account_sid.to_string(),
            user,
            secret,
        })
    }

    /// Reads the owner-only file of `key=value` lines: `account_sid` with `auth_token`, or
    /// `account_sid` with `api_key` and `api_secret`.
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        let text = crate::relay::intake::read_secret(path)?;
        let value = |key: &str| {
            text.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == key).then(|| v.trim())
            })
        };
        let account =
            value("account_sid").ok_or(format!("{}: no account_sid line", path.display()))?;
        let api = value("api_key").zip(value("api_secret"));
        Self::new(account, value("auth_token"), api).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The file's text.
    pub(crate) fn file_text(&self) -> String {
        if self.user == self.account_sid {
            format!(
                "account_sid={}\nauth_token={}\n",
                self.account_sid, self.secret
            )
        } else {
            format!(
                "account_sid={}\napi_key={}\napi_secret={}\n",
                self.account_sid, self.user, self.secret
            )
        }
    }

    fn header(&self) -> Result<HeaderValue, String> {
        let basic = crate::sys::base64::encode(format!("{}:{}", self.user, self.secret).as_bytes());
        HeaderValue::from_str(&format!("Basic {basic}"))
            .map_err(|_| "the Twilio credentials hold characters a header cannot carry".into())
    }
}

/// `application/x-www-form-urlencoded`.
pub(crate) fn form(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(char::from(b));
                }
                b' ' => out.push('+'),
                _ => {
                    let _ = write!(out, "%{b:02X}");
                }
            }
        }
        out
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// What the account check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    /// `active`, `suspended` or `closed`.
    pub(crate) status: String,
    /// `Trial` or `Full`.
    pub(crate) kind: String,
}

/// A call's state as Twilio reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallState {
    pub(crate) status: String,
    pub(crate) duration_s: Option<u64>,
    /// 한국AI통신: which side ended the call (`caller`, `callee`, `carrier`, `app`, `system`) and
    /// why (`normal_clearing`, …).
    pub(crate) ended_by: Option<(String, String)>,
}

impl CallState {
    /// Whether the call is over.
    pub(crate) fn ended(&self) -> bool {
        matches!(
            self.status.as_str(),
            "completed" | "busy" | "no-answer" | "failed" | "canceled"
        )
    }
}

/// One Twilio account.
#[derive(Debug, Clone)]
pub(crate) struct Twilio {
    base: Base,
    creds: Credentials,
}

impl Twilio {
    pub(crate) fn new(base: Base, creds: Credentials) -> Self {
        Self { base, creds }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        kind: Kind,
    ) -> Result<Value, String> {
        let mut headers = vec![
            (AUTHORIZATION, self.creds.header()?),
            (ACCEPT, HeaderValue::from_static("application/json")),
        ];
        if body.is_some() {
            headers.push((
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            ));
        }
        let path = format!("{API}/Accounts/{}{path}", self.creds.account_sid);
        let req = Request {
            method,
            path: &path,
            headers,
            json: body.map(Bytes::from),
            kind,
        };
        match http::call(&self.base, &req, Policy::CHAT, |_| {}).await {
            Outcome::Done(r) => serde_json::from_slice(&r.body)
                .map_err(|_| "Twilio sent an unreadable answer".into()),
            Outcome::Rejected(r) => {
                let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                let message = v
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason given");
                Err(format!("Twilio refused it (HTTP {}): {message}", r.status))
            }
            Outcome::RateLimited(d) => {
                Err(format!("Twilio is rate limiting for {} s", d.as_secs()))
            }
            Outcome::Uncertain(why) => Err(format!("Twilio did not answer clearly: {why}")),
            Outcome::Failed(why) => Err(format!("Twilio could not be reached: {why}")),
        }
    }

    /// The account's status and type (`Trial` blocks media streams).
    pub(crate) async fn account(&self) -> Result<Account, String> {
        let v = self.send(Method::GET, ".json", None, Kind::Read).await?;
        Ok(Account {
            status: v
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            kind: v
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }

    /// Whether the account owns `number` and it can place voice calls.
    pub(crate) async fn owns(&self, number: &str) -> Result<Option<bool>, String> {
        let path = format!(
            "/IncomingPhoneNumbers.json?{}",
            form(&[("PhoneNumber", number)])
        );
        let v = self.send(Method::GET, &path, None, Kind::Read).await?;
        Ok(v.get("incoming_phone_numbers")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .map(|n| {
                n.pointer("/capabilities/voice")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            }))
    }

    /// Starts a call that runs `twiml`; returns its SID. Never repeated after an uncertain answer.
    pub(crate) async fn create(
        &self,
        to: &str,
        from: &str,
        twiml: &str,
        time_limit_s: u64,
        ring_s: u64,
    ) -> Result<String, String> {
        let (limit, ring) = (time_limit_s.to_string(), ring_s.to_string());
        let body = form(&[
            ("To", to),
            ("From", from),
            ("Twiml", twiml),
            ("TimeLimit", &limit),
            ("Timeout", &ring),
        ]);
        let v = self
            .send(Method::POST, "/Calls.json", Some(body), Kind::Once)
            .await?;
        v.get("sid")
            .and_then(Value::as_str)
            .filter(|s| sid(s, "CA"))
            .map(str::to_string)
            .ok_or_else(|| "Twilio started a call but sent no call SID".into())
    }

    pub(crate) async fn state(&self, call: &str) -> Result<CallState, String> {
        let v = self
            .send(
                Method::GET,
                &format!("/Calls/{call}.json"),
                None,
                Kind::Read,
            )
            .await?;
        Ok(CallState {
            status: v
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            duration_s: v
                .get("duration")
                .and_then(Value::as_str)
                .and_then(|d| d.parse().ok())
                .or_else(|| v.get("duration").and_then(Value::as_u64)),
            ended_by: None,
        })
    }

    /// Ends the call (an absolute change, safe to repeat).
    pub(crate) async fn hang_up(&self, call: &str) -> Result<(), String> {
        let body = form(&[("Status", "completed")]);
        self.send(
            Method::POST,
            &format!("/Calls/{call}.json"),
            Some(body),
            Kind::Idempotent,
        )
        .await
        .map(|_| ())
    }
}

/// The inline `TwiML` that connects the answered call to the media stream at `url`.
pub(crate) fn stream_twiml(url: &str, token: &str) -> String {
    let xml = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Connect><Stream url=\"{}\">\
         <Parameter name=\"token\" value=\"{}\"/></Stream></Connect></Response>",
        xml(url),
        xml(token)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // A fake SID, split so secret scanners do not take it for a real one.
    const SID: &str = concat!("AC", "0123456789abcdef", "0123456789abcdef");

    #[test]
    fn credentials_check_their_shape_and_never_print_the_secret() {
        let c = Credentials::new(SID, Some("fedcba9876543210fedcba9876543210"), None).unwrap();
        assert!(!format!("{c:?}").contains("fedcba9876543210"));
        assert!(!format!("{c:?}").contains("auth"));
        assert!(Credentials::new("AC12", Some("x"), None).is_err());
        assert!(Credentials::new(SID, Some("short"), None).is_err());
        assert!(Credentials::new(SID, None, None).is_err());
        // A fake key SID, built at run time so secret scanners do not flag a literal.
        let key_sid = format!("SK{}", "0".repeat(32));
        let api = Credentials::new(SID, None, Some((&key_sid, "secret"))).unwrap();
        assert!(api.file_text().contains("api_key=SK"));
    }

    #[test]
    fn forms_encode_plus_signs_and_markup() {
        assert_eq!(form(&[("To", "+15555550100")]), "To=%2B15555550100");
        assert_eq!(
            form(&[("Twiml", "<a b=\"c\">")]),
            "Twiml=%3Ca+b%3D%22c%22%3E"
        );
    }

    #[test]
    fn twiml_escapes_its_values() {
        let t = stream_twiml("wss://x.example/stream/a&b", "t\"k");
        assert!(t.contains("url=\"wss://x.example/stream/a&amp;b\""));
        assert!(t.contains("value=\"t&quot;k\""));
    }
}
