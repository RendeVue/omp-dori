//! Client delegation (GPT-Live `delegation: {type: "client"}`): when the speech model announces a
//! delegation, voice runs the backend model itself through the Responses API, one request per
//! step: the transcript so far first, then the function calls and their results, until the model
//! answers in text. The session drives the steps (its tool queue and status-read rules apply) and
//! returns the answer to GPT-Live as commentary for that delegation.
//!
//! Each request is one POST to `<api_base>/v1/responses`, never repeated: a refused or uncertain
//! request ends the delegation with a spoken failure.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::host::{Posted, VoiceHost};
use crate::ledger::Spend;
use crate::link::Endpoint;
use crate::settings::{Provider, Settings};
use crate::text;
use crate::tools;

/// Deadline of one backend request: within the session's stall rule.
const STEP: Duration = Duration::from_secs(90);
/// Transcript characters the first request carries, newest kept.
const TRANSCRIPT_MAX: usize = 6000;

/// A finished backend request.
#[derive(Debug)]
pub(crate) struct StepDone {
    /// The session that sent it: one that finishes after its session ended belongs to no other.
    pub(crate) session: u64,
    pub(crate) delegation: String,
    /// The Responses answer, or why there is none.
    pub(crate) result: Result<Value, String>,
    /// What the answer cost (its tokens and web searches), recorded whether or not its session
    /// still runs; `None` for a usage report with cached and written tokens above input.
    pub(crate) spend: Option<f64>,
}

/// The first request's input: the transcript, newest last, framed as data.
pub(crate) fn first_input(said: &[(bool, String)]) -> Vec<Value> {
    let mut lines: Vec<String> = said
        .iter()
        .map(|(owner, t)| {
            let who = if *owner { "Owner" } else { "Assistant" };
            format!("{who}: {}", t.trim())
        })
        .collect();
    // Keep the newest lines within the budget; a newest line longer than the budget keeps its end.
    let mut total = 0;
    let mut keep = lines.len();
    for (i, l) in lines.iter().enumerate().rev() {
        total += l.chars().count() + 1;
        if total > TRANSCRIPT_MAX {
            break;
        }
        keep = i;
    }
    if keep == lines.len()
        && let Some(last) = lines.last_mut()
    {
        let skip = last.chars().count().saturating_sub(TRANSCRIPT_MAX);
        *last = last.chars().skip(skip).collect();
        keep -= 1;
    }
    let transcript = lines.split_off(keep).join("\n");
    vec![json!({"role": "user", "content": text::client_delegation(&transcript)})]
}

/// One Responses request of the delegation.
pub(crate) fn request(backend_model: &str, reasoning_effort: &str, input: &[Value]) -> Value {
    json!({
        "model": backend_model,
        "instructions": text::backend_instructions(),
        "input": input,
        "tools": tools::definitions(),
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "reasoning": {"effort": reasoning_effort},
        "store": false,
    })
}

/// Sends one request.
pub(crate) async fn step<H: VoiceHost>(
    host: &Arc<H>,
    settings: &Settings,
    key: &str,
    session: u64,
    delegation: String,
    body: Value,
) -> StepDone {
    let result = match Endpoint::parse(&settings.api_base) {
        Err(e) => Err(e),
        Ok(endpoint) => {
            let (header, value) = settings.provider.auth(key);
            match host
                .post_json(
                    &endpoint.url("/v1/responses"),
                    (header, &value),
                    body.to_string().into_bytes(),
                    STEP,
                )
                .await
            {
                Posted::Done(bytes) => serde_json::from_slice::<Value>(&bytes)
                    .map_err(|_| "unreadable backend answer".to_string()),
                Posted::Rejected(status, _) => Err(format!("the backend refused it ({status})")),
                Posted::Uncertain(e) | Posted::Failed(e) => {
                    Err(format!("the backend call failed: {}", text::short(&e)))
                }
            }
        }
    };
    let spend = match &result {
        Ok(answer) => cost(settings, answer),
        Err(_) => Some(0.0),
    };
    StepDone {
        session,
        delegation,
        result,
        spend,
    }
}

/// What one answer cost: its tokens at the backend prices, and each completed web search.
fn cost(settings: &Settings, answer: &Value) -> Option<f64> {
    let tokens = match (
        answer.get("usage").filter(|u| !u.is_null()),
        &settings.provider,
    ) {
        (Some(usage), Provider::OpenAi { backend_prices, .. }) => {
            Spend::from_usage(usage).cost(backend_prices).ok()?
        }
        _ => 0.0,
    };
    #[allow(clippy::cast_precision_loss, reason = "a handful of searches")]
    let searches = searches(answer) as f64 * settings.search_price;
    Some(tokens + searches)
}

/// A function call of an answer: call ID, name, arguments.
pub(crate) type FunctionCall = (String, String, String);

/// The function calls of an answer, and the items that carry them into the next request (without
/// item IDs, which `store: false` does not keep).
pub(crate) fn calls(answer: &Value) -> (Vec<FunctionCall>, Vec<Value>) {
    let mut calls = Vec::new();
    let mut items = Vec::new();
    for item in output(answer).filter(|i| i["type"] == "function_call") {
        let (Some(id), Some(name)) = (
            item["call_id"].as_str().filter(|id| !id.is_empty()),
            item["name"].as_str(),
        ) else {
            continue;
        };
        let args = item["arguments"].as_str().unwrap_or("{}");
        calls.push((id.to_string(), name.to_string(), args.to_string()));
        items.push(json!({"type": "function_call", "call_id": id, "name": name,
            "arguments": args}));
    }
    (calls, items)
}

/// Web searches the answer completed.
pub(crate) fn searches(answer: &Value) -> usize {
    output(answer)
        .filter(|i| i["type"] == "web_search_call" && i["status"] == "completed")
        .count()
}

/// The answer's text.
pub(crate) fn answer_text(answer: &Value) -> String {
    output(answer)
        .flat_map(|o| o["content"].as_array().into_iter().flatten())
        .filter(|c| c["type"] == "output_text")
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn output(answer: &Value) -> impl Iterator<Item = &Value> {
    answer
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The result item for one call.
pub(crate) fn call_output(call_id: &str, output: &str) -> Value {
    json!({"type": "function_call_output", "call_id": call_id, "output": output})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_and_carried_on() {
        let answer = json!({"output": [
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "web_search_call", "id": "ws_1", "status": "completed"},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "pass_to_cataly",
                "arguments": "{\"request\":\"x\",\"high_risk\":false}"},
            {"type": "message", "content": [{"type": "output_text", "text": "Done."}]},
        ]});
        let (calls, items) = calls(&answer);
        assert_eq!(
            calls,
            [(
                "call_1".to_string(),
                "pass_to_cataly".to_string(),
                "{\"request\":\"x\",\"high_risk\":false}".to_string()
            )]
        );
        assert_eq!(
            items,
            [
                json!({"type": "function_call", "call_id": "call_1", "name": "pass_to_cataly",
                "arguments": "{\"request\":\"x\",\"high_risk\":false}"})
            ]
        );
        assert_eq!(searches(&answer), 1);
        assert_eq!(answer_text(&answer), "Done.");
    }

    #[test]
    fn the_transcript_keeps_the_newest_lines() {
        let said: Vec<(bool, String)> = (0..400)
            .map(|i| (i % 2 == 0, format!("line {i} {}", "x".repeat(40))))
            .collect();
        let input = first_input(&said);
        let content = input[0]["content"].as_str().unwrap();
        assert!(content.contains("line 399"));
        assert!(!content.contains("line 0 "));
        assert!(content.len() < TRANSCRIPT_MAX + 1000);
    }

    #[test]
    fn a_newest_turn_over_the_budget_keeps_its_end() {
        let long = format!("{} check the build", "x".repeat(TRANSCRIPT_MAX * 2));
        let input = first_input(&[(false, "earlier".into()), (true, long)]);
        let content = input[0]["content"].as_str().unwrap();
        assert!(content.ends_with("check the build"), "{}", &content[..80]);
        assert!(!content.contains("earlier"));
        assert!(content.len() < TRANSCRIPT_MAX + 1000);
    }

    #[test]
    fn calls_without_an_id_are_not_calls() {
        let answer = json!({"output": [
            {"type": "function_call", "call_id": "", "name": "read_status", "arguments": "{}"},
        ]});
        assert_eq!(calls(&answer), (vec![], vec![]));
    }
}
