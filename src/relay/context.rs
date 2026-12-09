//! Optional extra lines on lead-bound requests, for every relay (DISC-IN-17, DISC-IN-18; DESIGN
//! 12.2 A15), both off by default under `[context]`:
//!
//! - **Channel facts** (DISC-IN req. 53-54): the room's ID, name, topic and the owner's note, plus the
//!   parent's for a thread or topic, or a DM marker. Each lookup is bounded at 5 s and cached for
//!   60 s (500 rooms at most); a failure becomes an error field and delivery proceeds.
//! - **Earlier conversation** (DISC-IN req. 55-58, DESIGN 12.2 C20): owner messages and lead replies
//!   are stored per space, masked and cut; an owner message that refers back in time gets up to four
//!   earlier rows of its space ranked by shared rare words.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::text::one_line;
use super::{AnyRelay, Facts, Inbound};
use crate::config::relays::ContextSettings;
use crate::store::relay::RecallRow;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_FOR: Duration = Duration::from_secs(60);
const CACHE_MAX: usize = 500;
/// Stored text is cut to this many characters (DISC-IN req. 56).
const STORED_MAX: usize = 2000;
/// Rows ranked per lookup (DISC-IN req. 57).
pub(crate) const RANKED_ROWS: u32 = 2000;
const SHOWN_ROWS: usize = 4;
const ROW_TEXT_MAX: usize = 700;
const LINE_MAX: usize = 3 * 1024;

/// Phrases that refer back in time (DISC-IN req. 57), matched lower-cased.
const BACK: [&str; 24] = [
    "last time",
    "you said",
    "we discussed",
    "we talked",
    "earlier",
    "yesterday",
    "previously",
    "remember when",
    "as i said",
    "the other day",
    "before,",
    "지난번",
    "저번",
    "어제",
    "아까",
    "전에",
    "말했",
    "前回",
    "この前",
    "昨日",
    "さっき",
    "以前",
    "言った",
    "先日",
];

/// Words that carry no topic.
const COMMON: [&str; 40] = [
    "the",
    "a",
    "an",
    "and",
    "or",
    "but",
    "to",
    "of",
    "in",
    "on",
    "at",
    "for",
    "with",
    "is",
    "are",
    "was",
    "were",
    "be",
    "it",
    "this",
    "that",
    "i",
    "you",
    "we",
    "me",
    "my",
    "your",
    "our",
    "do",
    "did",
    "can",
    "what",
    "about",
    "said",
    "last",
    "time",
    "earlier",
    "yesterday",
    "there",
    "they",
];

/// Korean particles stripped from the end of a word.
const PARTICLES: [&str; 18] = [
    "에서", "으로", "에게", "한테", "께서", "까지", "부터", "은", "는", "이", "가", "을", "를",
    "에", "의", "와", "과", "도",
];

/// One cached lookup: the room, when it was made, and its result.
type Cached = (String, Instant, Result<Facts, String>);

/// The facts cache of one relay.
#[derive(Default)]
pub(crate) struct Context {
    cache: Mutex<VecDeque<Cached>>,
}

impl Context {
    async fn lookup(&self, relay: &dyn AnyRelay, room: &str) -> Result<Facts, String> {
        {
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, _, facts)) = cache
                .iter()
                .find(|(r, at, _)| r == room && at.elapsed() < CACHE_FOR)
            {
                return facts.clone();
            }
        }
        let facts = tokio::time::timeout(LOOKUP_TIMEOUT, relay.facts(room))
            .await
            .unwrap_or_else(|_| Err("lookup timed out".into()));
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|(r, at, _)| r != room && at.elapsed() < CACHE_FOR);
        if cache.len() >= CACHE_MAX {
            cache.pop_front();
        }
        cache.push_back((room.to_string(), Instant::now(), facts.clone()));
        facts
    }

    /// The channel facts line (DISC-IN req. 53) of the relay named `relay_name`.
    pub(crate) async fn facts_line(
        &self,
        relay: &dyn AnyRelay,
        relay_name: &str,
        settings: &ContextSettings,
        inbound: &Inbound,
    ) -> String {
        let mut line = "[channel]".to_string();
        self.describe(relay, relay_name, settings, &inbound.room, &mut line)
            .await;
        if let Some(parent) = &inbound.parent {
            line.push_str("; in");
            self.describe(relay, relay_name, settings, parent, &mut line)
                .await;
        }
        line
    }

    async fn describe(
        &self,
        relay: &dyn AnyRelay,
        relay_name: &str,
        settings: &ContextSettings,
        room: &str,
        line: &mut String,
    ) {
        match self.lookup(relay, room).await {
            Ok(f) if f.dm => {
                let _ = write!(line, " DM {room}");
            }
            Ok(f) => {
                let _ = write!(line, " id {room}");
                if let Some(name) = f.name {
                    let _ = write!(line, ", name {}", one_line(&name, 100));
                }
                if let Some(topic) = f.topic {
                    let _ = write!(line, ", topic {}", one_line(&topic, 300));
                }
            }
            Err(e) => {
                let _ = write!(line, " id {room}, error {}", one_line(&e, 200));
            }
        }
        if let Some(note) = settings.notes.get(&format!("{relay_name}:{room}")) {
            let _ = write!(line, ", note {note}");
        }
    }
}

/// The space a message belongs to: its listed parent, else its room (DISC-IN req. 55).
pub(crate) fn space(inbound: &Inbound) -> &str {
    inbound.parent.as_deref().unwrap_or(&inbound.room)
}

/// Text as stored: masked first, then cut (DISC-IN req. 56).
pub(crate) fn stored(text: &str) -> String {
    crate::sys::secrets::mask_all(text)
        .chars()
        .take(STORED_MAX)
        .collect()
}

/// Whether an owner message refers back in time (DISC-IN req. 57).
pub(crate) fn refers_back(text: &str) -> bool {
    let lower = text.to_lowercase();
    BACK.iter().any(|p| lower.contains(p))
}

fn cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}')
}

/// Topic words: lower-cased words without common ones, Korean particles stripped, Han and kana
/// runs split into character pairs.
pub(crate) fn tokens(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for word in text
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || cjk(c)))
        .filter(|w| !w.is_empty())
    {
        let chars: Vec<char> = word.chars().collect();
        if chars.iter().any(|c| cjk(*c)) {
            if chars.len() == 1 {
                out.insert(word.to_string());
            }
            for pair in chars.windows(2) {
                out.insert(pair.iter().collect());
            }
            continue;
        }
        let mut w = word;
        if let Some(stripped) = PARTICLES
            .iter()
            .find_map(|p| w.strip_suffix(p).filter(|s| s.chars().count() >= 1))
        {
            w = stripped;
        }
        if w.chars().count() >= 2 && !COMMON.contains(&w) {
            out.insert(w.to_string());
        }
    }
    out
}

/// The rows to show for `query`: rows sharing rare words, best first, ties to the newer; the
/// message itself excluded; at most four (DISC-IN req. 57-58). `rows` are newest first.
pub(crate) fn rank<'a>(query: &str, exclude: &str, rows: &'a [RecallRow]) -> Vec<&'a RecallRow> {
    let wanted = tokens(query);
    if wanted.is_empty() {
        return Vec::new();
    }
    let row_tokens: Vec<HashSet<String>> = rows.iter().map(|r| tokens(&r.text)).collect();
    let mut df: HashMap<&str, usize> = HashMap::new();
    for set in &row_tokens {
        for t in set {
            if wanted.contains(t) {
                *df.entry(t.as_str()).or_default() += 1;
            }
        }
    }
    let mut scored: Vec<(f64, usize)> = row_tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| rows.get(*i).is_some_and(|r| r.message != exclude))
        .filter_map(|(i, set)| {
            let score: f64 = set
                .iter()
                .filter_map(|t| df.get(t.as_str()))
                .map(|n| 1.0 / f64::from(u32::try_from(*n).unwrap_or(u32::MAX)))
                .sum();
            (score > 0.0).then_some((score, i))
        })
        .collect();
    // Newest rows come first in `rows`, so the lower index wins a tie.
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(SHOWN_ROWS)
        .filter_map(|(_, i)| rows.get(i))
        .collect()
}

/// The lookup line (DISC-IN req. 58): at most 3 KiB, in time order. `picked` is in relevance
/// order; the lowest-ranked rows go first when the line is too long.
pub(crate) fn recall_line(mut picked: &[&RecallRow]) -> Option<String> {
    while let Some((_, rest)) = picked.split_last() {
        let mut ordered = picked.to_vec();
        ordered.sort_by_key(|r| r.at_ms);
        let mut line = "[earlier]".to_string();
        for r in ordered {
            let when = jiff::Timestamp::from_millisecond(r.at_ms)
                .map_or_default(|t| t.strftime("%Y-%m-%dT%H:%MZ").to_string());
            let text = one_line(&r.text.replace("```", "").replace("~~~", ""), ROW_TEXT_MAX);
            let _ = write!(line, " | {when} {} in {}: {text}", r.who, r.conversation);
        }
        if line.len() <= LINE_MAX {
            return Some(line);
        }
        picked = rest;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(at_ms: i64, who: &str, message: &str, text: &str) -> RecallRow {
        RecallRow {
            at_ms,
            who: who.into(),
            conversation: "c1".into(),
            message: message.into(),
            text: text.into(),
        }
    }

    #[test]
    fn phrases_tokens_and_masking() {
        assert!(refers_back("What did you say LAST TIME about the deploy?"));
        assert!(refers_back("어제 말한 배포는?") && refers_back("前回の件"));
        assert!(!refers_back("deploy the build"));
        let t = tokens("The deploy of 서버를 前回の件");
        assert!(t.contains("deploy") && t.contains("서버") && t.contains("前回"));
        assert!(!t.contains("the"));
        let token = format!("xoxb-{}", "1234567890abcdef");
        let s = stored(&format!("password = hunter2 and the key {token}"));
        assert!(!s.contains("hunter2") && !s.contains(&token), "{s}");
        assert_eq!(stored(&"x".repeat(3000)).chars().count(), 2000);
    }

    #[test]
    fn ranking_prefers_rare_shared_words_then_newer() {
        let rows = vec![
            row(5, "owner", "m5", "the staging deploy failed again"),
            row(4, "lead", "m4", "staging is fine"),
            row(3, "owner", "m3", "lunch plans"),
            row(2, "lead", "m2", "the canary deploy rolled back"),
            row(1, "owner", "m1", "you said the canary deploy rolled back"),
        ];
        let picked = rank("what did you say about the canary last time", "m1", &rows);
        let ids: Vec<_> = picked.iter().map(|r| r.message.as_str()).collect();
        assert_eq!(ids, vec!["m2"], "the message itself is excluded");
        let picked = rank("staging deploy earlier", "x", &rows);
        let ids: Vec<_> = picked.iter().map(|r| r.message.as_str()).collect();
        assert_eq!(ids, vec!["m5", "m4", "m2", "m1"]);
        let line = recall_line(&picked).unwrap();
        assert_eq!(
            line,
            concat!(
                "[earlier] | 1970-01-01T00:00Z owner in c1: you said the canary deploy rolled back",
                " | 1970-01-01T00:00Z lead in c1: the canary deploy rolled back",
                " | 1970-01-01T00:00Z lead in c1: staging is fine",
                " | 1970-01-01T00:00Z owner in c1: the staging deploy failed again",
            )
        );
        let long: Vec<RecallRow> = (0..4)
            .map(|i| row(i, "lead", "m", &format!("deploy {}", "w ".repeat(400))))
            .collect();
        let refs: Vec<&RecallRow> = long.iter().collect();
        let line = recall_line(&refs).unwrap();
        assert!(line.len() <= LINE_MAX, "{}", line.len());
    }

    #[test]
    fn recall_line_keeps_rare_words_when_rows_exceed_byte_budget() {
        let padding = "가나다라마바사".repeat(100);
        let common = format!("deploy staging {padding}");
        let rare = format!("canary {padding}");
        let rows = vec![
            row(4, "lead", "m4", &common),
            row(3, "lead", "m3", &common),
            row(2, "owner", "m2", &common),
            row(1, "owner", "m1", &rare),
        ];

        let picked = rank("지난번 canary deploy staging", "x", &rows);
        let line = recall_line(&picked).unwrap();
        assert!(line.len() <= LINE_MAX, "{}", line.len());
        assert!(line.contains("canary") && !line.contains("deploy staging"));
    }

    #[test]
    fn recall_line_strips_fences_before_collapsing_whitespace() {
        let earlier = row(1, "lead", "m1", " a```b``` \u{2003} ~~~c~~~ \n");
        let line = recall_line(&[&earlier]).unwrap();
        assert!(line.ends_with(": ab c"), "{line}");
    }
}
