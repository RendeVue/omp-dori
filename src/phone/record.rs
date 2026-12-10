//! One call's record, kept as the call goes so a call that ends any way leaves it behind:
//!
//! - `<stem>.jsonl`: every speech fragment, answer change and event, appended as it arrives;
//! - `<stem>.live.json`: the conversation so far and the current answer, replaced atomically on
//!   every change (`final: true` once the call is over);
//! - `<stem>.json`: the call's result, written once at the end.
//!
//! All files are owner-only, in `<state>/phone/`.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::sys::fs::{create_atomic, open_append_private, write_atomic};

/// Who spoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Who {
    Owner,
    Cataly,
}

/// One turn of the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Line {
    pub(crate) who: Who,
    pub(crate) text: String,
}

/// The owner's answer as read from the conversation so far, corrections applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Answer {
    #[serde(rename = "answer")]
    pub(crate) text: Option<String>,
    pub(crate) choice: Option<String>,
    pub(crate) summary: Option<String>,
}

/// One transcript piece with its place on the session's timeline.
#[derive(Debug, Clone)]
struct Fragment {
    who: Who,
    text: String,
    ms: u64,
}

/// The record's files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Files {
    pub(crate) journal: PathBuf,
    pub(crate) live: PathBuf,
    pub(crate) result: PathBuf,
    pub(crate) tunnel_log: PathBuf,
}

impl Files {
    pub(crate) fn new(dir: &Path, stem: &str) -> Self {
        Self {
            journal: dir.join(format!("{stem}.jsonl")),
            live: dir.join(format!("{stem}.live.json")),
            result: dir.join(format!("{stem}.json")),
            tunnel_log: dir.join(format!("{stem}.tunnel.log")),
        }
    }
}

/// The call's state, shared by the media bridge, the answer updater and the call's runner.
pub(crate) struct Record {
    pub(crate) id: String,
    pub(crate) files: Files,
    /// Unverified callers can leave a bounded message, never a persisted conversation.
    pub(crate) intake: Option<String>,
    journal: Option<File>,
    started: Instant,
    started_at: String,
    question: String,
    options: Vec<String>,
    fragments: Vec<Fragment>,
    transcript: Vec<Line>,
    pub(crate) answer: Answer,
    answer_at: Option<String>,
    pub(crate) status: String,
    pub(crate) call_sid: Option<String>,
    pub(crate) closed: bool,
    changed: watch::Sender<u64>,
    /// The first file error, kept for the result; the call goes on without the file.
    pub(crate) file_error: Option<String>,
}

fn now_text() -> String {
    jiff::Timestamp::now().to_string()
}

impl Record {
    /// Creates the journal; `dir` must exist and be owner-only.
    pub(crate) fn create(
        dir: &Path,
        id: &str,
        question: &str,
        options: &[String],
    ) -> Result<Self, String> {
        let files = Files::new(dir, id);
        let journal = open_append_private(&files.journal)
            .map_err(|e| format!("call record {}: {e}", files.journal.display()))?;
        let mut record = Self::new(files, id, question, options, Some(journal));
        record.write_live();
        Ok(record)
    }

    pub(crate) fn intake(dir: &Path, id: &str, question: &str) -> Self {
        Self::new(Files::new(dir, id), id, question, &[], None)
    }

    fn new(
        files: Files,
        id: &str,
        question: &str,
        options: &[String],
        journal: Option<File>,
    ) -> Self {
        Self {
            id: id.to_string(),
            files,
            intake: journal.is_none().then(String::new),
            journal,
            started: Instant::now(),
            started_at: now_text(),
            question: question.to_string(),
            options: options.to_vec(),
            fragments: Vec::new(),
            transcript: Vec::new(),
            answer: Answer::default(),
            answer_at: None,
            status: "starting".into(),
            call_sid: None,
            closed: false,
            changed: watch::channel(0).0,
            file_error: None,
        }
    }

    /// Changes of the conversation, for the answer updater.
    pub(crate) fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn journal(&mut self, mut entry: Value) {
        if let Value::Object(map) = &mut entry {
            map.insert("at".into(), json!(now_text()));
        }
        let failed = match self.journal.as_mut() {
            Some(file) => writeln!(file, "{entry}").err(),
            None => None,
        };
        if let Some(e) = failed {
            self.file_error.get_or_insert(format!("call journal: {e}"));
            self.journal = None;
        }
    }

    /// One transcript piece. `ms`: its start on the session timeline, else now.
    pub(crate) fn fragment(&mut self, who: Who, text: &str, ms: Option<u64>) {
        if text.is_empty() {
            return;
        }
        let ms = ms.unwrap_or_else(|| {
            u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        self.journal(json!({"who": who, "text": text, "ms": ms}));
        self.fragments.push(Fragment {
            who,
            text: text.to_string(),
            ms,
        });
        self.rebuild();
        self.write_live();
        self.changed.send_modify(|v| *v += 1);
    }

    /// Merges the fragments into turns: both sides' pieces arrive interleaved, so they are put in
    /// timeline order and consecutive pieces of one speaker joined.
    fn rebuild(&mut self) {
        let mut sorted: Vec<&Fragment> = self.fragments.iter().collect();
        sorted.sort_by_key(|f| f.ms);
        let mut turns: Vec<Line> = Vec::new();
        for f in sorted {
            match turns.last_mut() {
                Some(last) if last.who == f.who => last.text.push_str(&f.text),
                _ => turns.push(Line {
                    who: f.who,
                    text: f.text.clone(),
                }),
            }
        }
        self.transcript = turns
            .into_iter()
            .map(|l| Line {
                who: l.who,
                text: l.text.trim().to_string(),
            })
            .filter(|l| !l.text.is_empty())
            .collect();
    }

    pub(crate) fn transcript(&self) -> &[Line] {
        &self.transcript
    }

    /// Whether the owner said anything yet.
    pub(crate) fn owner_spoke(&self) -> bool {
        self.transcript.iter().any(|l| l.who == Who::Owner)
    }

    /// The conversation as plain lines for the answer model.
    pub(crate) fn conversation(&self, owner: &str) -> String {
        self.transcript
            .iter()
            .map(|l| match l.who {
                Who::Owner => format!("{owner}: {}", l.text),
                Who::Cataly => format!("Cataly: {}", l.text),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// An event worth keeping (the owner asked to end, the idle question, an error).
    pub(crate) fn event(&mut self, text: &str) {
        self.journal(json!({"who": "event", "text": text}));
    }

    pub(crate) fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.status = status.to_string();
            self.journal(json!({"who": "status", "text": status}));
            self.write_live();
        }
    }

    /// A newer reading of the answer; an empty one never replaces a known answer.
    pub(crate) fn set_answer(&mut self, answer: Answer) -> bool {
        if answer.text.is_none() && self.answer.text.is_some() {
            return false;
        }
        if answer == self.answer {
            return false;
        }
        self.journal(
            json!({"who": "answer", "answer": answer.text, "choice": answer.choice,
            "summary": answer.summary}),
        );
        self.answer = answer;
        self.answer_at = Some(now_text());
        self.write_live();
        true
    }

    fn live_value(&self) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "final": self.closed,
            "updated_at": now_text(),
            "started_at": self.started_at,
            "call_sid": self.call_sid,
            "question": self.question,
            "options": self.options,
            "answer": self.answer.text,
            "choice": self.answer.choice,
            "summary": self.answer.summary,
            "answer_at": self.answer_at,
            "transcript": self.transcript,
        })
    }

    /// Replaces `live.json` as a whole, so a reader always sees one complete version.
    pub(crate) fn write_live(&mut self) {
        if self.intake.is_some() {
            return;
        }
        let bytes = match serde_json::to_vec_pretty(&self.live_value()) {
            Ok(b) => b,
            Err(e) => {
                self.file_error.get_or_insert(format!("live record: {e}"));
                return;
            }
        };
        let written = if self.files.live.exists() {
            write_atomic(&self.files.live, &bytes)
        } else {
            create_atomic(&self.files.live, &bytes)
        };
        if let Err(e) = written {
            self.file_error.get_or_insert(format!("live record: {e}"));
        }
    }

    /// Closes the record: the last journal line, the final live file and the result file.
    pub(crate) fn close(&mut self, result: &Value) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.journal(json!({"who": "final", "answer": self.answer.text,
            "choice": self.answer.choice, "summary": self.answer.summary}));
        self.write_live();
        match serde_json::to_vec_pretty(result) {
            Ok(bytes) => {
                if let Err(e) = create_atomic(&self.files.result, &bytes) {
                    self.file_error.get_or_insert(format!("call result: {e}"));
                }
            }
            Err(e) => {
                self.file_error.get_or_insert(format!("call result: {e}"));
            }
        }
        self.journal = None;
    }

    pub(crate) fn started_at(&self) -> &str {
        &self.started_at
    }

    pub(crate) fn question(&self) -> &str {
        &self.question
    }

    pub(crate) fn options(&self) -> &[String] {
        &self.options
    }
}

/// Removes call records older than `days` (all of them for 0, except `keep`).
pub(crate) fn prune(dir: &Path, days: u32, keep: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let limit = std::time::Duration::from_secs(u64::from(days) * 86_400);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_record = [".jsonl", ".live.json", ".json", ".tunnel.log"]
            .iter()
            .any(|s| name.ends_with(s))
            && name != super::PENDING_FILE;
        if !is_record || keep.is_some_and(|k| name.starts_with(k)) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= limit);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_fragments_become_turns_and_every_change_is_on_disk() {
        let dir = crate::sys::fs::tests::scratch("phone-record");
        let mut r = Record::create(&dir, "c1", "Dinner?", &["1 rice".into()]).unwrap();
        r.fragment(Who::Cataly, "Hello, ", Some(0));
        r.fragment(Who::Owner, "Rice", Some(900));
        r.fragment(Who::Cataly, "Master.", Some(400));
        r.fragment(Who::Owner, " please", Some(1200));
        assert_eq!(
            r.transcript(),
            [
                Line {
                    who: Who::Cataly,
                    text: "Hello, Master.".into()
                },
                Line {
                    who: Who::Owner,
                    text: "Rice please".into()
                },
            ]
        );
        let live: Value = serde_json::from_slice(&std::fs::read(&r.files.live).unwrap()).unwrap();
        assert_eq!(live["transcript"][1]["text"], "Rice please");
        assert_eq!(live["final"], false);
        assert!(r.set_answer(Answer {
            text: Some("rice".into()),
            choice: Some("1".into()),
            summary: None
        }));
        assert!(
            !r.set_answer(Answer::default()),
            "an empty reading keeps the known answer"
        );
        r.close(&json!({"ok": true}));
        let journal = std::fs::read_to_string(&r.files.journal).unwrap();
        assert_eq!(journal.lines().count(), 6, "{journal}");
        assert!(journal.lines().last().unwrap().contains("\"final\""));
        let live: Value = serde_json::from_slice(&std::fs::read(&r.files.live).unwrap()).unwrap();
        assert_eq!(
            (live["final"].clone(), live["choice"].clone()),
            (json!(true), json!("1"))
        );
    }
}
