//! Reads the owner's answer out of the conversation with a Responses model: the last thing he
//! decided, corrections applied, or nothing while he has not answered. It runs again shortly after
//! each change of the conversation, so the live record always holds the current answer, and once
//! more at the end.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper::Method;
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::record::{Answer, Record};
use crate::relay::http::{self, Base, Kind, Outcome, Policy, Request};

/// How long the conversation must stay unchanged before the answer is read again.
const SETTLE: Duration = Duration::from_millis(1500);
/// One answer request.
const POLICY: Policy = Policy {
    attempt: Duration::from_secs(25),
    attempts: 1,
    budget: Duration::ZERO,
};

/// The answer model and what the call asked.
#[derive(Debug, Clone)]
pub(crate) struct Reader {
    pub(crate) base: Base,
    pub(crate) key: String,
    pub(crate) model: String,
    /// What the transcript calls the owner.
    pub(crate) owner: String,
    /// The call went to someone other than the owner, on his request.
    pub(crate) other: bool,
    /// The owner called Cataly.
    pub(crate) inbound: bool,
}

const INSTRUCTIONS_INBOUND: &str = "You read a phone call the owner placed to Cataly, his AI \
assistant. The transcript comes from phone audio, so words may be misheard: judge from context. \
answer is what he asked Cataly to do or to pass on, in one or two sentences, with the last \
version when he corrected himself, or an empty string when he asked nothing. choice is an empty \
string. summary says what was said. Write answer and summary in the language he spoke.";

const INSTRUCTIONS_OTHER: &str = "You read a phone call that Cataly, an AI assistant, placed to \
another person at its owner's request; the question is the owner's instructions for the call. The \
transcript comes from phone audio, so words may be misheard: judge from context. answer is what \
the person said in reply to the call's purpose, in one sentence, or an empty string when they gave \
none. choice is an empty string. summary says in two or three sentences how the call went, how the \
person reacted and how it ended; say plainly if they were upset, alarmed or confused. Write answer \
and summary in the language of the call.";

const INSTRUCTIONS: &str = "You read a phone call between Cataly, an assistant, and its owner, \
and report the owner's answer to the question Cataly called about. The transcript comes from \
phone audio, so words may be misheard: judge from context. If the owner changed his mind or \
corrected Cataly, the last decision is the answer, and the summary says how it changed. If he has \
not answered yet (only questions or clarifications so far), answer and choice are empty strings: \
never guess. choice is the number of the option he chose, or an empty string when he chose none of \
them. Write answer and summary in the language the owner spoke.";

impl Reader {
    /// One reading of the whole conversation so far.
    pub(crate) async fn read(
        &self,
        question: &str,
        options: &[String],
        conversation: &str,
    ) -> Result<Answer, String> {
        let options = if options.is_empty() {
            "none".to_string()
        } else {
            options.join(" | ")
        };
        let body = json!({
            "model": self.model,
            "instructions": if self.inbound {
                INSTRUCTIONS_INBOUND
            } else if self.other {
                INSTRUCTIONS_OTHER
            } else {
                INSTRUCTIONS
            },
            "input": format!("Question: {question}\nOptions: {options}\nTranscript:\n{conversation}"),
            "store": false,
            "max_output_tokens": 600,
            "text": {"format": {
                "type": "json_schema",
                "name": "phone_answer",
                "strict": true,
                "schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["answer", "choice", "summary"],
                    "properties": {
                        "answer": {"type": "string", "description": "the owner's answer in one sentence, or empty"},
                        "choice": {"type": "string", "description": "the chosen option's number, or empty"},
                        "summary": {"type": "string", "description": "what was said, corrections included"}
                    }
                }
            }},
        });
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.key))
            .map_err(|_| "the OpenAI key holds characters a header cannot carry".to_string())?;
        let req = Request {
            method: Method::POST,
            path: "/v1/responses",
            headers: vec![(AUTHORIZATION, auth)],
            json: Some(Bytes::from(body.to_string())),
            kind: Kind::Once,
        };
        let response = match http::call(&self.base, &req, POLICY, |_| {}).await {
            Outcome::Done(r) => r,
            Outcome::Rejected(r) => {
                return Err(format!("the answer model refused (HTTP {})", r.status));
            }
            Outcome::RateLimited(_) => return Err("the answer model is rate limited".into()),
            Outcome::Uncertain(why) | Outcome::Failed(why) => {
                return Err(format!("the answer model failed: {why}"));
            }
        };
        let v: Value =
            serde_json::from_slice(&response.body).map_err(|_| "unreadable answer".to_string())?;
        parse(&output_text(&v))
    }
}

/// The output text of a Responses answer.
fn output_text(v: &Value) -> String {
    v["output"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|o| o["content"].as_array().into_iter().flatten())
        .filter(|c| c["type"] == "output_text")
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect()
}

fn parse(text: &str) -> Result<Answer, String> {
    let v: Value = serde_json::from_str(text.trim())
        .map_err(|_| "the answer was not the JSON asked for".to_string())?;
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Ok(Answer {
        text: field("answer"),
        choice: field("choice").map(|c| c.trim_end_matches(['.', '번']).to_string()),
        summary: field("summary"),
    })
}

fn snapshot(record: &Mutex<Record>, owner: &str) -> Option<(String, Vec<String>, String)> {
    let r = record.lock().unwrap_or_else(PoisonError::into_inner);
    r.owner_spoke().then(|| {
        (
            r.question().to_string(),
            r.options().to_vec(),
            r.conversation(owner),
        )
    })
}

/// The answer kept current while the call runs.
pub(crate) struct Live {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Live {
    pub(crate) fn start(reader: Arc<Reader>, record: Arc<Mutex<Record>>) -> Self {
        let (stop, mut stopped) = watch::channel(false);
        let mut changes = record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .watch();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    r = changes.changed() => if r.is_err() { break },
                    _ = stopped.changed() => break,
                }
                // Wait until the conversation settles; a change meanwhile restarts the wait.
                loop {
                    tokio::select! {
                        () = tokio::time::sleep(SETTLE) => break,
                        r = changes.changed() => if r.is_err() { return },
                        _ = stopped.changed() => return,
                    }
                }
                changes.mark_unchanged();
                let Some((question, options, conversation)) = snapshot(&record, &reader.owner)
                else {
                    continue;
                };
                let read = tokio::select! {
                    read = reader.read(&question, &options, &conversation) => read,
                    _ = stopped.changed() => return,
                };
                match read {
                    Ok(answer) => {
                        record
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .set_answer(answer);
                    }
                    Err(e) => crate::log::warn("phone answer not read", &[("error", &e)]),
                }
            }
        });
        Self { stop, task }
    }

    /// Stops the updater and waits for it, so no reading lands after the final one.
    pub(crate) async fn finish(self, reader: &Reader, record: &Mutex<Record>) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
        if let Some((question, options, conversation)) = snapshot(record, &reader.owner) {
            match reader.read(&question, &options, &conversation).await {
                Ok(answer) => {
                    record
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set_answer(answer);
                }
                Err(e) => crate::log::warn("phone final answer not read", &[("error", &e)]),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_json_is_read_and_empty_fields_are_none() {
        let a = parse(r#"{"answer":"dinner at 8","choice":"2번","summary":"chose 1, then 2"}"#)
            .unwrap();
        assert_eq!(a.choice.as_deref(), Some("2"));
        let none = parse(r#"{"answer":"","choice":" ","summary":"asked back"}"#).unwrap();
        assert_eq!((none.text, none.choice), (None, None));
        assert!(parse("not json").is_err());
        let v = json!({"output": [{"type": "reasoning"}, {"type": "message",
            "content": [{"type": "output_text", "text": "{\"answer\""}, {"type": "output_text", "text": ":\"x\"}"}]}]});
        assert_eq!(output_text(&v), "{\"answer\":\"x\"}");
    }
}
