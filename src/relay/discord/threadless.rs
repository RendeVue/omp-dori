//! Requests the Gateway alone proves no thread was started from (DISC-OUT req. 25).

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::Snowflake;

/// IDs kept on each side. Past it the oldest go, and with them every claim about them.
const KEPT: usize = 1024;

/// Discord's message flag `HAS_THREAD`.
const HAS_THREAD: u64 = 1 << 5;

/// What the Gateway has shown of the requests that arrived live and of threads.
///
/// A thread started from a message takes the message's ID, and the Gateway reports each thread of
/// a channel the bot sees as it is made. So for a request that arrived live, on a session that has
/// lost no event since, no thread event with its ID means no thread: the read of the source
/// message before the first part would find none, and is left out. Anything short of that is not
/// claimed here, and the answer reads the message as before.
#[derive(Default)]
pub(crate) struct Threadless(Mutex<Seen>);

#[derive(Default)]
struct Seen {
    /// The session is up and has lost no event since the oldest of `requests` arrived.
    whole: bool,
    /// A heartbeat is out without its ACK: the connection may be dead already.
    unanswered: bool,
    /// Requests that arrived live.
    requests: BTreeSet<Snowflake>,
    /// IDs a thread event named.
    threads: BTreeSet<Snowflake>,
    /// Nothing is claimed about IDs up to this one: thread events naming them may be forgotten.
    forgotten: Option<Snowflake>,
}

impl Threadless {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An owner message arrived live, as its own `MESSAGE_CREATE`.
    pub(crate) fn request(&self, id: Snowflake) {
        let mut seen = self.seen();
        if seen.forgotten.is_some_and(|forgotten| id <= forgotten) {
            return;
        }
        seen.requests.insert(id);
        if seen.requests.len() > KEPT {
            seen.requests.pop_first();
        }
    }

    /// One dispatch. A thread event names its thread. A list of threads (the bot gained a channel,
    /// a guild came back) may hold some made while the bot saw nothing of them: every request is
    /// forgotten.
    pub(crate) fn dispatch(&self, kind: &str, data: &Value) {
        match kind {
            "THREAD_LIST_SYNC" | "GUILD_CREATE" => self.seen().requests.clear(),
            "MESSAGE_UPDATE" if has_thread(data) => self.thread(data),
            kind if kind.starts_with("THREAD_") => self.thread(data),
            _ => {}
        }
    }

    /// The thread (or the message a thread started from) `data` names by its `id`.
    fn thread(&self, data: &Value) {
        let mut seen = self.seen();
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse);
        let Some(id) = id else {
            // Some thread changed and which one is not readable: none is claimed threadless.
            seen.requests.clear();
            return;
        };
        seen.threads.insert(id);
        if seen.threads.len() > KEPT
            && let Some(oldest) = seen.threads.pop_first()
        {
            seen.forgotten = seen.forgotten.max(Some(oldest));
            seen.requests.retain(|request| *request > oldest);
        }
    }

    /// READY (`resumed` false: a new session, and what happened before it was not shown) or
    /// RESUMED (the session went on: every event missed meanwhile was replayed first).
    pub(crate) fn established(&self, resumed: bool) {
        let mut seen = self.seen();
        if !resumed {
            seen.requests.clear();
        }
        seen.whole = true;
        seen.unanswered = false;
    }

    /// The connection went down: events may be missing until it is established again.
    pub(crate) fn down(&self) {
        self.seen().whole = false;
    }

    /// A heartbeat went out (`answered` false) or its ACK came in.
    pub(crate) fn pulse(&self, answered: bool) {
        self.seen().unanswered = !answered;
    }

    /// Whether no thread was started from the request `id`, proven by what the Gateway showed.
    pub(crate) fn none_started(&self, id: Snowflake) -> bool {
        let seen = self.seen();
        seen.whole && !seen.unanswered && seen.requests.contains(&id) && !seen.threads.contains(&id)
    }
}

/// Whether a message update shows a thread started from the message.
fn has_thread(data: &Value) -> bool {
    data.get("thread").is_some_and(|thread| !thread.is_null())
        || data
            .get("flags")
            .and_then(Value::as_u64)
            .is_some_and(|flags| flags & HAS_THREAD != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(n: u64) -> Snowflake {
        Snowflake::parse(&n.to_string()).unwrap()
    }

    /// A session that is up, with the request `n` arrived live on it.
    fn live(n: u64) -> Threadless {
        let seen = Threadless::default();
        seen.established(false);
        seen.request(id(n));
        seen
    }

    #[test]
    fn a_live_request_no_thread_event_named_has_no_thread() {
        let seen = live(10);
        assert!(seen.none_started(id(10)));
        // Other threads, and events that are not about threads, change nothing for it.
        seen.dispatch("THREAD_CREATE", &json!({"id": "11", "parent_id": "1"}));
        seen.dispatch("MESSAGE_UPDATE", &json!({"id": "10", "content": "edited"}));
        seen.dispatch("MESSAGE_CREATE", &json!({"id": "12"}));
        assert!(seen.none_started(id(10)));
        // A request that did not arrive live (history, an earlier run) is never claimed.
        assert!(!seen.none_started(id(9)));
    }

    #[test]
    fn a_thread_event_with_the_requests_id_ends_the_claim_whichever_came_first() {
        for kind in [
            "THREAD_CREATE",
            "THREAD_UPDATE",
            "THREAD_DELETE",
            "THREAD_MEMBERS_UPDATE",
        ] {
            let seen = live(10);
            seen.dispatch(kind, &json!({"id": "10"}));
            assert!(!seen.none_started(id(10)), "{kind} after the request");
            let seen = Threadless::default();
            seen.established(false);
            seen.dispatch(kind, &json!({"id": "10"}));
            seen.request(id(10));
            assert!(!seen.none_started(id(10)), "{kind} before the request");
        }
        // The source message's own update shows the thread too, by its field or its flag.
        for update in [
            json!({"id": "10", "thread": {"id": "10"}}),
            json!({"id": "10", "flags": 32}),
        ] {
            let seen = live(10);
            seen.dispatch("MESSAGE_UPDATE", &update);
            assert!(!seen.none_started(id(10)), "{update}");
        }
        // A thread event that names no thread could be about any request.
        let seen = live(10);
        seen.dispatch("THREAD_UPDATE", &json!({}));
        assert!(!seen.none_started(id(10)));
    }

    #[test]
    fn only_a_session_that_lost_nothing_keeps_the_claim() {
        // Before the first READY nothing is claimed.
        let seen = Threadless::default();
        seen.request(id(10));
        assert!(!seen.none_started(id(10)));
        // Down: not claimed. Resumed: the missed events were replayed, so it holds again, unless
        // one of them named the request.
        let seen = live(10);
        seen.request(id(20));
        seen.down();
        assert!(!seen.none_started(id(10)));
        seen.dispatch("THREAD_CREATE", &json!({"id": "20"}));
        seen.established(true);
        assert!(seen.none_started(id(10)));
        assert!(!seen.none_started(id(20)));
        // A new session did not see what happened before it: every request is forgotten.
        seen.down();
        seen.established(false);
        assert!(!seen.none_started(id(10)));
        seen.request(id(30));
        assert!(seen.none_started(id(30)));
        // So does a list of threads the bot may have missed.
        for kind in ["THREAD_LIST_SYNC", "GUILD_CREATE"] {
            let seen = live(10);
            seen.dispatch(kind, &json!({"id": "1", "threads": []}));
            assert!(!seen.none_started(id(10)), "{kind}");
        }
    }

    #[test]
    fn an_unanswered_heartbeat_holds_the_claim_back() {
        let seen = live(10);
        seen.pulse(false);
        assert!(!seen.none_started(id(10)));
        seen.pulse(true);
        assert!(seen.none_started(id(10)));
        // A connection that ended with its heartbeat unanswered starts clean once established.
        seen.pulse(false);
        seen.down();
        seen.established(true);
        assert!(seen.none_started(id(10)));
    }

    #[test]
    fn forgotten_ids_are_never_claimed() {
        let kept = u64::try_from(KEPT).unwrap();
        // More thread IDs than are kept: the oldest, 101, is dropped. A thread event named it and
        // that is no longer known, so it is never claimed, even arriving later; nor is anything
        // older. A newer request is claimed as usual.
        let seen = live(100);
        for n in 1..=kept + 1 {
            seen.dispatch("THREAD_CREATE", &json!({"id": (100 + n).to_string()}));
        }
        seen.request(id(101));
        assert!(!seen.none_started(id(101)));
        assert!(!seen.none_started(id(100)));
        seen.request(id(9000));
        assert!(seen.none_started(id(9000)));
        // More requests than are kept: the oldest is read again, the newest still claimed.
        let seen = Threadless::default();
        seen.established(false);
        for n in 0..=kept {
            seen.request(id(5000 + n));
        }
        assert!(!seen.none_started(id(5000)));
        assert!(seen.none_started(id(5000 + kept)));
    }
}
