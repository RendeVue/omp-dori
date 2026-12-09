//! `cataly chat ...` (COORD-01, COORD-13, COORD-18; HOST-14, HOST-17, HOST-18).

use std::time::Duration;

use serde::Deserialize as _;
use serde_json::{Value, json};

use super::client::Client;
use super::{CALL_TIMEOUT, Failure, exit, out, show};
use crate::cli::args::Parsed;
use crate::proto::method;

/// A start binds within 30 s and a stop ends within 22 s (DESIGN 9.4); both with margin.
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(75);
/// A Slack upload: ticket and completion calls plus the 60 s transfer.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(150);

pub(super) fn text(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "-".into(),
        Some(other) => other.to_string(),
    }
}

/// A session's todo progress and context use, as OMP last reported them (`todos 2/5 (Write the
/// parser), context 41%`); `None` when OMP reported neither.
pub(super) fn progress_text(progress: &Value) -> Option<String> {
    let todos = progress.get("todos").filter(|t| t.is_object()).map(|t| {
        let current = t
            .get("current")
            .and_then(Value::as_str)
            .map_or_else(String::new, |c| {
                format!(" ({})", c.replace(char::is_control, " "))
            });
        format!("todos {}/{}{current}", text(t, "done"), text(t, "total"))
    });
    let context = progress
        .get("context_percent")
        .and_then(Value::as_u64)
        .map(|p| format!("context {p}%"));
    match (todos, context) {
        (Some(todos), Some(context)) => Some(format!("{todos}, {context}")),
        (todos, context) => todos.or(context),
    }
}

pub(super) fn print_view(v: &Value) {
    let held = v.get("phase").and_then(Value::as_str) == Some("held");
    let reason = v
        .get("reason")
        .and_then(Value::as_str)
        .map_or_else(String::new, |r| {
            // A hold says why in plain words, as its notice does; the raw reason is in `--json`.
            let r = if held {
                crate::host::lead::notice::Cause::of(r)
                    .text(crate::config::Language::English)
                    .0
            } else {
                r
            };
            format!(" ({r})")
        });
    match v.get("asleep").filter(|a| a.is_object()) {
        Some(a) => out::line(&format!(
            "Cataly   asleep since {}, session {}; it wakes when a message needs it",
            a.get("since_ms")
                .and_then(Value::as_i64)
                .map_or_else(|| "-".into(), crate::jobs::instant_text),
            text(a, "session_id")
        )),
        None => out::line(&format!("Cataly   {}{reason}", text(v, "phase"))),
    }
    if let Some(s) = v.get("session").filter(|s| s.is_object()) {
        // On a fallback the configured model leads, then the fallback and its cause.
        let fallback = s
            .get("fallback")
            .filter(|f| f.is_object())
            .map(|f| (f, f.get("limit") == Some(&Value::Bool(true))));
        let model = match fallback {
            Some((f, limit)) => {
                let reason = text(f, "reason");
                let cause = if limit {
                    "usage or rate limit"
                } else {
                    crate::host::fallback_cause(&reason)
                };
                format!(
                    "{} (on fallback: {}, {cause})",
                    text(s, "requested_model"),
                    text(f, "model")
                )
            }
            None => text(s, "model"),
        };
        out::line(&format!(
            "session  {} {} on {model}, status {}",
            text(s, "session_id"),
            text(s, "session_file"),
            text(s, "status")
        ));
        if let Some((f, limit)) = fallback {
            let back = if limit {
                "OMP controls the return under your retry settings"
            } else {
                "back at its next turn"
            };
            out::line(&format!("fallback {}; {back}", text(f, "reason")));
        }
        if let Some(q) = s.get("quota_blocked").and_then(Value::as_str) {
            out::line(&format!("quota    blocked: {q}"));
        }
        if s.get("background_pending") == Some(&Value::Bool(true)) {
            out::line(
                "background  a job the interrupted turn started still runs; stop, update, \
                 sleep and close wait for OMP to settle",
            );
        }
        let dialogs = s
            .get("dialogs")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if dialogs > 0 {
            out::line(&format!("dialogs  {dialogs} pending"));
        }
        if let Some(progress) = s.get("progress").and_then(progress_text) {
            out::line(&format!("progress {progress}"));
        }
    }
    if let Some(reports) = v.get("tools").and_then(Value::as_array) {
        for report in reports {
            if let Ok(report) = crate::proto::ToolCapabilities::deserialize(report) {
                print_tools(&report);
            }
        }
    }
    out::line(&format!(
        "inbox    {} waiting, {} notes for the next wake, {} sent, {} in doubt",
        text(v, "waiting"),
        text(v, "notes"),
        text(v, "sent"),
        text(v, "in_doubt")
    ));
    print_startup(v);
}

/// The model check, the startup evidence and, while held, what the owner was told.
fn print_startup(v: &Value) {
    if let Some(check) = v.get("model_check").and_then(Value::as_str) {
        out::line(&format!("model    check: {check}; it keeps working"));
    }
    for line in v
        .get("startup")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        out::line(line);
    }
    if let Some(notice) = v.get("notice").and_then(Value::as_str) {
        out::line("");
        for line in notice.lines() {
            out::line(line);
        }
    }
}

/// The same session inventory line in both `status` and `chat status`.
pub(super) fn print_tools(report: &crate::proto::ToolCapabilities) {
    let names = report.nonstock.join(", ");
    let names = if names.is_empty() { "none" } else { &names };
    out::line(&format!("tools    {}: non-stock {names}", report.session));
}

fn simple(hub: &mut Client, name: &str, params: Value, as_json: bool) -> Result<(), Failure> {
    let reply = hub.call(name, params, CALL_TIMEOUT)?;
    show(reply, as_json, |v: Value| match v {
        Value::String(s) => out::line(&s),
        Value::Object(m) if m.is_empty() => out::line("done"),
        other => out::line(&other.to_string()),
    })
}

pub(super) fn print_relay(relay: &str, v: &Value) {
    let h = v.get("health").cloned().unwrap_or(Value::Null);
    let reason = h
        .get("reason")
        .and_then(Value::as_str)
        .map_or_else(String::new, |r| format!(" ({r})"));
    out::line(&format!(
        "{relay:<8} {}{reason}, {}",
        text(&h, "state"),
        if v.get("healthy") == Some(&Value::Bool(true)) {
            "healthy"
        } else {
            "not healthy"
        }
    ));
    out::line(&format!(
        "bot      {} for owner {}, buttons {}",
        text(&h, "bot"),
        text(&h, "owner"),
        if h.get("buttons") == Some(&Value::Bool(true)) {
            "on"
        } else {
            "off"
        }
    ));
    let c = v.get("counts").cloned().unwrap_or(Value::Null);
    out::line(&format!(
        "rooms    {} watched, {} followed threads, {} held",
        text(&c, "rooms"),
        text(&h, "followed_threads"),
        text(&c, "held")
    ));
    out::line(&format!(
        "queue    {} waiting, {} answers to post, {} owed replies open",
        text(&c, "queued"),
        text(&c, "answers_waiting"),
        text(&c, "owed_open")
    ));
    for held in v
        .get("held")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out::line(&format!(
            "held     room {}: {}",
            text(held, "room"),
            text(held, "reason")
        ));
    }
    if let Some(lag) = v.get("receive_lag").filter(|l| !l.is_null()) {
        let ms = |k: &str| lag.get(k).and_then(Value::as_u64).unwrap_or(0) / 1000;
        out::line(&format!(
            "lag      p50 {} ms, p90 {} ms, p99 {} ms, max {} ms ({} readings)",
            ms("p50_us"),
            ms("p90_us"),
            ms("p99_us"),
            ms("max_us"),
            text(lag, "count")
        ));
    }
    if let Some(e) = h.get("last_error").and_then(Value::as_str) {
        out::line(&format!("last     {e}"));
    }
}

/// `discord`, `telegram` and `slack` verbs; `None` for anything else.
pub(super) fn relay_verbs(
    p: &Parsed,
    hub: &mut Client,
    as_json: bool,
) -> Option<Result<(), Failure>> {
    let [relay, verb] = p.spec.path else {
        return None;
    };
    let reset = match *relay {
        "discord" => method::DISCORD_RESET,
        "telegram" => method::TELEGRAM_RESET,
        "slack" => method::SLACK_RESET,
        _ => return None,
    };
    let result = match *verb {
        "reset" => simple(hub, reset, json!({}), as_json),
        "upload" if *relay == "slack" => {
            let file = p.args.get(1).map(|f| {
                let path = std::path::Path::new(f);
                std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
            });
            hub.call(
                method::SLACK_UPLOAD,
                json!({
                    "channel": p.args.first(),
                    "file": file.map(|f| f.display().to_string()),
                    "thread": p.value("--thread"),
                }),
                UPLOAD_TIMEOUT,
            )
            .map_err(Failure::from)
            .and_then(|v| {
                show(v, as_json, |v: Value| {
                    out::line(&format!("uploaded {}", text(&v, "file")));
                })
            })
        }
        _ => return None,
    };
    Some(result)
}

/// `chat` verbs; `None` for anything else.
pub(super) fn verbs(p: &Parsed, hub: &mut Client, as_json: bool) -> Option<Result<(), Failure>> {
    let arg = |n: usize| p.args.get(n).cloned().unwrap_or_default();
    let result = match p.spec.path {
        ["chat", verb @ ("start" | "stop")] => {
            let (m, params) = if *verb == "start" {
                (method::LEAD_START, json!({ "fresh": p.flag("--fresh") }))
            } else {
                (method::LEAD_STOP, json!({ "force": p.flag("--force") }))
            };
            hub.call(m, params, LIFECYCLE_TIMEOUT)
                .map_err(Failure::from)
                .and_then(|v| show(v, as_json, |v: Value| print_view(&v)))
        }
        ["chat", "send"] => send(p, hub, as_json),
        ["chat", "inbox"] => hub
            .call(method::LEAD_INBOX, json!({}), CALL_TIMEOUT)
            .map_err(Failure::from)
            .and_then(|v| {
                show(v, as_json, |v: Value| {
                    let rows = v.as_array().cloned().unwrap_or_default();
                    if rows.is_empty() {
                        out::line("Cataly's inbox is empty");
                    }
                    for r in &rows {
                        let at = r
                            .get("queued_ms")
                            .and_then(Value::as_i64)
                            .map_or_else(String::new, crate::jobs::instant_text);
                        let mut state = text(r, "state");
                        if state == "pending" && r.get("wakes") == Some(&Value::Bool(false)) {
                            state = "note".into();
                        }
                        out::line(&format!(
                            "{:>3}  {state:<9} {:<12} {at}  {}",
                            text(r, "index"),
                            text(r, "sender"),
                            text(r, "preview")
                        ));
                    }
                })
            }),
        ["chat", "interrupt"] => simple(hub, method::LEAD_INTERRUPT, json!({}), as_json),
        ["chat", "model"] => simple(hub, method::LEAD_MODEL, json!({ "model": arg(0) }), as_json),
        ["chat", "accept-model"] => simple(hub, method::LEAD_ACCEPT_MODEL, json!({}), as_json),
        ["chat", "answer"] => match serde_json::from_str::<Value>(&arg(1)) {
            Ok(answer) => simple(
                hub,
                method::LEAD_ANSWER,
                json!({ "dialog": arg(0), "answer": answer }),
                as_json,
            ),
            Err(e) => Err(Failure::Usage(format!("the answer is not JSON: {e}"))),
        },
        ["chat", "events"] => {
            let after = p.value("--after").map_or(Ok(0), str::parse::<u64>);
            match after {
                Ok(after) => hub
                    .call(method::LEAD_EVENTS, json!({ "after": after }), CALL_TIMEOUT)
                    .map_err(Failure::from)
                    .and_then(|v| {
                        show(v, as_json, |v: Value| {
                            if v.get("missed") == Some(&Value::Bool(true)) {
                                out::line("(older events were missed)");
                            }
                            for e in v
                                .get("events")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                out::line(&format!(
                                    "{:>5}  {}",
                                    e.get(0).map_or_else(String::new, Value::to_string),
                                    e.get(1).map_or_else(String::new, Value::to_string)
                                ));
                            }
                        })
                    }),
                Err(_) => Err(Failure::Usage("--after takes a sequence number".into())),
            }
        }
        _ => return None,
    };
    Some(result)
}

/// Send results: delivered or waiting exit 0; in doubt exits 5 (COORD req. 25).
fn send(p: &Parsed, hub: &mut Client, as_json: bool) -> Result<(), Failure> {
    let params = json!({
        "text": p.args.first(),
        "request_id": p.value("--request-id"),
        "quiet": p.flag("--quiet"),
    });
    let receipt = hub.call(method::LEAD_SEND, params, CALL_TIMEOUT)?;
    let state = text(&receipt, "state");
    if as_json {
        out::json(&receipt);
    } else {
        let line = match state.as_str() {
            "sent" => "sent to Cataly; the transcript entry is not confirmed yet".to_string(),
            "delivered" => "delivered to Cataly".into(),
            "waiting" => "waiting in Cataly's inbox; it goes out when Cataly can read".into(),
            "duplicate" => "an identical message is pending or was delivered".into(),
            other => other.to_string(),
        };
        out::line(&line);
    }
    match state.as_str() {
        "in_doubt" => Err(Failure::Status(
            exit::IN_DOUBT,
            "delivery is uncertain; it will not be sent again, and later messages can continue"
                .into(),
        )),
        "failed" => Err(Failure::Refused(
            "the message could not be delivered".into(),
        )),
        _ => Ok(()),
    }
}
