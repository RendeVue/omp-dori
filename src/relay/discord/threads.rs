//! Lane threads on Discord (DISC-OUT-11 to 13, DISC-IN-22, OJ-28, EVR-14; DESIGN 12.2 C17): report
//! posts with deterministic nonces, the lane's status as a tag of its post in the work-session
//! forum (read fresh each time, never from a saved copy; a thread is never archived), and thread
//! creation from an owner message after its source is proven: a post in that forum, else a thread
//! on the message. Thread discovery for intake stays in `intake` (DISC-IN req. 8-10).

use std::sync::{Arc, Mutex, PoisonError};

use hyper::Method;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{ChannelRef, Rest, Sent, Snowflake, Upload};
use crate::config::Config;
use crate::lanes::attach::File;
use crate::lanes::{BoxFut, NewThread, Posted, ThreadStatus, Threads};
use crate::relay::http::Kind;

/// The status words earlier versions put in front of a lane thread's title; the next status change
/// takes them off.
const OLD_WORDS: [&str; 3] = ["[working] ", "[waiting] ", "[done] "];

/// Builds the Discord client from the config in force.
pub(crate) type MakeRest = Arc<dyn Fn(&Config) -> Result<Arc<Rest>, String> + Send + Sync>;

pub(crate) struct DiscordThreads {
    config: watch::Receiver<Arc<Config>>,
    rest: MakeRest,
    found: Mutex<Option<Found>>,
}

/// The work-session forum found for one server and list of watched channels.
struct Found {
    guild: Snowflake,
    channels: Vec<Snowflake>,
    forum: Option<Snowflake>,
}

fn id(text: &str) -> Result<Snowflake, String> {
    Snowflake::parse(text).ok_or_else(|| format!("'{text}' is not a Discord ID"))
}

/// The title without the status words earlier versions put in front; `None` when nothing would
/// be left.
fn untitled(current: &str) -> Option<&str> {
    let mut base = current;
    while let Some(rest) = OLD_WORDS.iter().find_map(|w| base.strip_prefix(w)) {
        base = rest;
    }
    (!base.trim().is_empty()).then_some(base)
}

/// The forum's tags that stand for a lane status, as (tag ID, status), by their names in either
/// language.
fn status_tags(forum: &Value) -> Vec<(String, ThreadStatus)> {
    forum
        .get("available_tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let status = ThreadStatus::named(t.get("name")?.as_str()?)?;
            Some((t.get("id")?.as_str()?.to_string(), status))
        })
        .collect()
}

/// A channel's permission overwrites as (target, type, allow, deny), in a fixed order: two
/// channels of one server with the same list show their posts to the same people.
fn overwrites(channel: &Value) -> Vec<[String; 4]> {
    let text = |o: &Value, k: &str| match o.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    let mut list: Vec<[String; 4]> = channel
        .get("permission_overwrites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|o| {
            [
                text(o, "id"),
                text(o, "type"),
                text(o, "allow"),
                text(o, "deny"),
            ]
        })
        .collect();
    list.sort();
    list
}

/// The name `cataly setup` gives the work-session forum.
pub(crate) const WORK_FORUM: &str = "cataly-work";

/// The work-session forum among a server's channels `listed`: a `watched` forum with a tag for
/// every status, the one named as `cataly setup` names it (`#cataly-work`) first. One the owner
/// renamed is still found by its ID and tags (#418); a forum with only some status tags never is.
pub(crate) fn work_forum(watched: &[Snowflake], listed: &[Value]) -> Option<Snowflake> {
    let tagged: Vec<(Snowflake, bool)> = watched
        .iter()
        .filter_map(|w| {
            let l = listed.iter().find(|l| {
                l.get("id")
                    .and_then(Value::as_str)
                    .and_then(Snowflake::parse)
                    == Some(*w)
            })?;
            let tags = status_tags(l);
            (l.get("type").and_then(Value::as_u64) == Some(15)
                && ThreadStatus::ALL
                    .iter()
                    .all(|s| tags.iter().any(|(_, t)| t == s)))
            .then(|| {
                (
                    *w,
                    l.get("name").and_then(Value::as_str) == Some(WORK_FORUM),
                )
            })
        })
        .collect();
    tagged
        .iter()
        .find(|(_, named)| *named)
        .or_else(|| tagged.first())
        .map(|(w, _)| *w)
}

/// Proof of source (DISC-IN req. 59): the exact message `message` in `room`, written by `owner`.
async fn proven(
    rest: &Rest,
    room: Snowflake,
    message: Snowflake,
    owner: Snowflake,
) -> Result<(), (bool, String)> {
    let source = rest
        .message(room, message)
        .await
        .map_err(|e| (false, e.why))?;
    let author = source
        .pointer("/author/id")
        .and_then(Value::as_str)
        .and_then(Snowflake::parse);
    let bot = source.pointer("/author/bot").and_then(Value::as_bool) == Some(true);
    if author != Some(owner) || bot {
        return Err((false, "the source is not an owner message".into()));
    }
    Ok(())
}

/// The source message's channel when it is watched or a thread under a watched channel (DISC-OUT
/// req. 49), with that watched parent for a thread.
async fn source(
    rest: &Rest,
    config: &Config,
    room: Snowflake,
) -> Result<(Value, Option<Snowflake>), (bool, String)> {
    let out_of_scope = || {
        (
            false,
            "the source message's channel is not in scope".to_string(),
        )
    };
    // The source channel's type is always looked up, listed or not.
    let channel = rest.channel(room).await.map_err(|e| (false, e.why))?;
    if matches!(channel.get("type").and_then(Value::as_u64), Some(10..=12)) {
        let parent = channel
            .get("parent_id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse)
            .filter(|p| config.discord.channels.contains(p))
            .ok_or_else(out_of_scope)?;
        Ok((channel, Some(parent)))
    } else if config.discord.channels.contains(&room) {
        Ok((channel, None))
    } else {
        Err(out_of_scope())
    }
}

/// The type of a thread started without a message in a channel of type `kind`: an announcement
/// channel takes announcement threads (10), others public threads (11).
fn sibling(kind: Option<u64>) -> u64 {
    if kind == Some(5) { 10 } else { 11 }
}

/// Where a lane thread from a message in `room` goes, with the source's server: `None` for a
/// thread on the message itself in a listed channel, else the channel the thread starts in with
/// the thread type (`None` for a forum or media post). `alone`: the message already has a thread,
/// so a message in a listed channel gets one beside it in that channel.
async fn beside(
    rest: &Rest,
    config: &Config,
    room: Snowflake,
    alone: bool,
) -> Result<(Option<(Snowflake, Option<u64>)>, Option<String>), (bool, String)> {
    let (channel, parent) = source(rest, config, room).await?;
    let guild = channel
        .get("guild_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    // A message inside a thread under a listed channel: Discord nests no threads, so the new
    // thread starts beside it in that listed channel without a starter message; a forum or
    // media parent takes a post with a starter message instead. Discord gives a message one
    // thread, so a second from a message in a listed channel starts beside it there.
    let Some(parent) = parent else {
        let kind = channel.get("type").and_then(Value::as_u64);
        return Ok((alone.then_some((room, Some(sibling(kind)))), guild));
    };
    let home = rest.channel(parent).await.map_err(|e| (false, e.why))?;
    let kind = home.get("type").and_then(Value::as_u64);
    let forum = matches!(kind, Some(15 | 16));
    // REQUIRE_TAG (1 << 4): the product never picks a tag itself.
    if forum && home.get("flags").and_then(Value::as_u64).unwrap_or(0) & (1 << 4) != 0 {
        return Err((
            false,
            "the forum requires a tag on every post; no work session thread was made".into(),
        ));
    }
    Ok((Some((parent, (!forum).then(|| sibling(kind)))), guild))
}

/// A link to the message `message` in `room` of the server `guild`.
fn link(guild: &str, room: Snowflake, message: Snowflake) -> String {
    format!("https://discord.com/channels/{guild}/{room}/{message}")
}

impl DiscordThreads {
    pub(crate) fn new(config: watch::Receiver<Arc<Config>>, rest: MakeRest) -> Self {
        Self {
            config,
            rest,
            found: Mutex::new(None),
        }
    }

    fn client(&self) -> Result<(Arc<Rest>, Arc<Config>), String> {
        let config = Arc::clone(&self.config.borrow());
        Ok(((self.rest)(&config)?, config))
    }

    /// The work-session forum of the configured server ([`work_forum`]). One listing of the
    /// server's channels finds it; the answer holds while the server and the watched channels stay
    /// the same.
    async fn work_forum(&self, rest: &Rest, config: &Config) -> Result<Option<Snowflake>, String> {
        let Some(guild) = config.discord.guild else {
            return Ok(None);
        };
        let channels = &config.discord.channels;
        let known = self
            .found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|f| f.guild == guild && f.channels == *channels)
            .map(|f| f.forum);
        if let Some(forum) = known {
            return Ok(forum);
        }
        let listed = rest.guild_channels(guild).await.map_err(|e| e.why)?;
        let forum = work_forum(channels, &listed);
        *self.found.lock().unwrap_or_else(PoisonError::into_inner) = Some(Found {
            guild,
            channels: channels.clone(),
            forum,
        });
        Ok(forum)
    }

    /// Forgets the forum found, so the next lane lists the server's channels again.
    fn forget_forum(&self) {
        *self.found.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The work forum `f` for a lane from a message in `room`, with its status tags and the
    /// source's server, when the forum shows a post to exactly who sees the source: the same
    /// server and the same permission overwrites as the source channel (a thread's parent). A DM,
    /// a private thread, any other overwrites or a forum that is gone keep the lane beside its
    /// source.
    async fn forum_for(
        &self,
        rest: &Rest,
        config: &Config,
        room: Snowflake,
        f: Snowflake,
    ) -> Result<Option<(Snowflake, Vec<(String, ThreadStatus)>, String)>, (bool, String)> {
        let (channel, parent) = source(rest, config, room).await?;
        let Some(guild) = channel.get("guild_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        if channel.get("type").and_then(Value::as_u64) == Some(12) {
            return Ok(None);
        }
        let container = match parent {
            Some(p) => rest.channel(p).await.map_err(|e| (false, e.why))?,
            None => channel.clone(),
        };
        let forum = match rest.channel(f).await {
            Ok(forum) => forum,
            Err(e) if !e.uncertain && matches!(e.status, Some(403 | 404)) => {
                self.forget_forum();
                return Ok(None);
            }
            Err(e) => return Err((false, e.why)),
        };
        if forum.get("guild_id").and_then(Value::as_str) != Some(guild)
            || overwrites(&forum) != overwrites(&container)
        {
            return Ok(None);
        }
        Ok(Some((f, status_tags(&forum), guild.to_string())))
    }

    async fn post_now(&self, thread: &str, text: &str, seed: &str, files: &[File]) -> Posted {
        let (rest, config) = match self.client() {
            Ok(c) => c,
            Err(e) => return Posted::Rejected(e),
        };
        let Ok(thread) = id(thread) else {
            return Posted::Rejected("bad thread ID".into());
        };
        let uploads: Vec<Upload<'_>> = files.iter().map(Upload::of).collect();
        match rest
            .post_with(
                &ChannelRef::Id(thread),
                text,
                seed,
                &config.outgoing,
                &uploads,
            )
            .await
            .outcome
        {
            Sent::Confirmed => Posted::Confirmed,
            Sent::Rejected(why) => Posted::Rejected(why),
            Sent::Uncertain(why) => Posted::Uncertain(why),
        }
    }

    async fn status_now(&self, thread: &str, status: ThreadStatus) -> Result<(), String> {
        let (rest, config) = self.client()?;
        let thread = id(thread)?;
        let channel = rest.channel(thread).await.map_err(|e| e.why)?;
        let name = channel
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut body = serde_json::Map::new();
        if let Some(title) = untitled(name).filter(|t| *t != name) {
            body.insert("name".into(), json!(title));
        }
        let parent = channel
            .get("parent_id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse);
        // Only a post in the work-session forum carries its status; elsewhere the panel shows it.
        let work = self.work_forum(&rest, &config).await?;
        if let Some(forum) = parent.filter(|p| Some(*p) == work) {
            let applied: Vec<String> = channel
                .get("applied_tags")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect();
            let tags = status_tags(&rest.channel(forum).await.map_err(|e| e.why)?);
            if let Some((want, _)) = tags.iter().find(|(_, s)| *s == status) {
                // The owner's own tags stay; one status tag replaces the others.
                let mut next: Vec<String> = applied
                    .iter()
                    .filter(|a| !tags.iter().any(|(t, _)| t == *a))
                    .cloned()
                    .collect();
                next.push(want.clone());
                if next != applied {
                    body.insert("applied_tags".into(), json!(next));
                }
            }
        }
        if body.is_empty() {
            return Ok(());
        }
        // An archived thread takes an edit only with being opened again.
        if channel
            .pointer("/thread_metadata/archived")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            body.insert("archived".into(), json!(false));
        }
        rest.call(
            "PATCH channels",
            Method::PATCH,
            &format!("/channels/{thread}"),
            Some(Value::Object(body)),
            Kind::Idempotent,
        )
        .await
        .map(drop)
        .map_err(|e| e.why)
    }

    async fn create_now(
        &self,
        room: &str,
        message: &str,
        title: &str,
        alone: bool,
    ) -> Result<NewThread, (bool, String)> {
        let (rest, config) = self.client().map_err(|e| (false, e))?;
        let (room, message) = (
            id(room).map_err(|e| (false, e))?,
            id(message).map_err(|e| (false, e))?,
        );
        let owner = config
            .discord
            .owner
            .ok_or((false, "no [discord] owner".to_string()))?;
        let forum = self
            .work_forum(&rest, &config)
            .await
            .map_err(|e| (false, e))?;
        // The work forum only when it shows the post to no one the source hides it from; a forum
        // that is gone sends the thread back beside its source.
        let forum = match forum {
            Some(f) => self.forum_for(&rest, &config, room, f).await?,
            None => None,
        };
        // Without the forum, where the thread goes is known (and refused) before the proof.
        let place = match forum {
            Some(_) => None,
            None => Some(beside(&rest, &config, room, alone).await?),
        };
        proven(&rest, room, message, owner).await?;
        if let Some((f, tags, guild)) = forum {
            // A forum post starts with a link to its source.
            let working: Vec<&str> = tags
                .iter()
                .find(|(_, s)| *s == ThreadStatus::Working)
                .map(|(t, _)| t.as_str())
                .into_iter()
                .collect();
            let body = json!({ "name": title, "auto_archive_duration": 10080,
                "applied_tags": working,
                "message": {
                    "content": link(&guild, room, message),
                    "allowed_mentions": { "parse": [], "replied_user": false } } });
            let path = format!("/channels/{f}/threads");
            match rest
                .call(
                    "POST channels/threads",
                    Method::POST,
                    &path,
                    Some(body),
                    Kind::Once,
                )
                .await
            {
                Ok(created) => return Self::made(rest, &config, &created, f, owner, None),
                // Never made: the forum was deleted or closed to the bot; the next lane looks again.
                Err(e) if !e.uncertain && matches!(e.status, Some(403 | 404)) => {
                    self.forget_forum();
                }
                Err(e) => return Err((e.uncertain, e.why)),
            }
        }
        // Elsewhere the thread sits on or beside the source.
        let place = match place {
            Some(place) => place,
            None => beside(&rest, &config, room, alone).await?,
        };
        // A DM has no server; its link names `@me`.
        let link = link(place.1.as_deref().unwrap_or("@me"), room, message);
        let (home, call, path, body) = match place.0 {
            None => (
                room,
                "POST channels/messages/threads",
                format!("/channels/{room}/messages/{message}/threads"),
                json!({ "name": title, "auto_archive_duration": 10080 }),
            ),
            Some((p, None)) => (
                p,
                "POST channels/threads",
                format!("/channels/{p}/threads"),
                json!({ "name": title, "auto_archive_duration": 10080,
                    "message": { "content": if alone { &link } else { title },
                    "allowed_mentions": { "parse": [], "replied_user": false } } }),
            ),
            Some((p, Some(sibling))) => (
                p,
                "POST channels/threads",
                format!("/channels/{p}/threads"),
                json!({ "name": title, "auto_archive_duration": 10080, "type": sibling }),
            ),
        };
        let created = rest
            .call(call, Method::POST, &path, Some(body), Kind::Once)
            .await
            .map_err(|e| (e.uncertain, e.why))?;
        let opener = (alone && matches!(place.0, Some((_, Some(_))))).then_some(link);
        Self::made(rest, &config, &created, home, owner, opener)
    }

    /// Verify the acknowledgment. The lane runs the optional membership write after journaling it.
    fn made(
        rest: Arc<Rest>,
        config: &Config,
        created: &Value,
        home: Snowflake,
        owner: Snowflake,
        opener: Option<String>,
    ) -> Result<NewThread, (bool, String)> {
        let thread = created
            .get("id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse);
        let parent = created
            .get("parent_id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse);
        let Some(thread) = thread.filter(|_| parent == Some(home)) else {
            return Err((
                true,
                "Discord's answer named no thread under the source channel".into(),
            ));
        };
        let add_owner = config.lanes.thread_member.then(|| {
            Box::pin(async move {
                let _ = rest
                    .call(
                        "PUT channels/thread-members",
                        Method::PUT,
                        &format!("/channels/{thread}/thread-members/{owner}"),
                        None,
                        Kind::Idempotent,
                    )
                    .await;
            }) as BoxFut<'static, ()>
        });
        Ok(NewThread {
            id: thread.to_string(),
            opener,
            add_owner,
        })
    }
}

impl Threads for DiscordThreads {
    fn post<'a>(
        &'a self,
        thread: &'a str,
        text: &'a str,
        seed: &'a str,
        files: &'a [File],
    ) -> BoxFut<'a, Posted> {
        Box::pin(self.post_now(thread, text, seed, files))
    }

    fn status<'a>(
        &'a self,
        thread: &'a str,
        status: ThreadStatus,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(self.status_now(thread, status))
    }

    fn create<'a>(
        &'a self,
        room: &'a str,
        message: &'a str,
        title: &'a str,
        alone: bool,
    ) -> BoxFut<'a, Result<NewThread, (bool, String)>> {
        Box::pin(self.create_now(room, message, title, alone))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::http::tests::{Seen, canned};

    /// Thread calls against a loopback Discord answering each request in turn with `answers`
    /// (JSON, 200), with `channels` watched in the server `guild`.
    async fn rig(
        channels: &[&str],
        guild: Option<&str>,
        answers: &[Value],
    ) -> (DiscordThreads, Seen) {
        let (base, seen) = canned(
            answers
                .iter()
                .map(|v| {
                    let v = v.to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{v}",
                        v.len()
                    )
                })
                .collect(),
        )
        .await;
        let mut config = Config::default();
        config.discord.owner = Snowflake::parse("2");
        config.discord.channels = channels
            .iter()
            .filter_map(|c| Snowflake::parse(c))
            .collect();
        config.discord.guild = guild.and_then(Snowflake::parse);
        config.lanes.thread_member = false;
        let (_tx, rx) = watch::channel(Arc::new(config));
        let threads = DiscordThreads::new(
            rx,
            Arc::new(move |_: &Config| Ok(Arc::new(Rest::new(base.clone(), "t", None)?))),
        );
        (threads, seen)
    }

    /// Each request as its request line and JSON body.
    fn requests(seen: &Seen) -> Vec<(String, Value)> {
        let seen = seen.lock().unwrap();
        let seen = seen.iter().map(|raw| {
            let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
            let line = head.lines().next().unwrap_or("").to_string();
            (line, serde_json::from_str(body).unwrap_or(Value::Null))
        });
        seen.collect()
    }

    /// A lane thread from the message 40 in the room 30; returns the outcome and the requests.
    async fn create(
        channels: &[&str],
        guild: Option<&str>,
        answers: &[Value],
    ) -> (Result<String, (bool, String)>, Vec<(String, Value)>) {
        let (threads, seen) = rig(channels, guild, answers).await;
        let made = threads
            .create_now("30", "40", "T", false)
            .await
            .map(|t| t.id);
        (made, requests(&seen))
    }

    /// The status `status` set on the thread 50; returns the outcome and the requests.
    async fn status(
        status: ThreadStatus,
        answers: &[Value],
    ) -> (Result<(), String>, Vec<(String, Value)>) {
        let (threads, seen) = rig(&["10", "15"], Some("9"), answers).await;
        let set = threads.status_now("50", status).await;
        (set, requests(&seen))
    }

    /// The work-session forum with its three status tags and one of the owner's own.
    fn forum() -> Value {
        json!({ "id": "15", "type": 15, "name": WORK_FORUM, "flags": 0, "guild_id": "9",
            "available_tags": [
            { "id": "71", "name": "진행" },
            { "id": "72", "name": "Needs you" },
            { "id": "73", "name": "끝남" },
            { "id": "79", "name": "bug" },
        ] })
    }

    /// The server's channels: a watched forum without status tags, an unwatched one with them and
    /// the work-session forum.
    fn listing() -> Value {
        json!([
            { "id": "16", "type": 15, "available_tags": [{ "id": "81", "name": "bug" }] },
            { "id": "17", "type": 15, "available_tags": [{ "id": "82", "name": "Done" }] },
            { "id": "30", "type": 0 },
            forum(),
        ])
    }

    fn owner_message() -> Value {
        json!({ "id": "40", "author": { "id": "2" } })
    }

    #[tokio::test]
    async fn a_lane_thread_from_a_listed_thread_sits_beside_it() {
        let (made, seen) = create(
            &["10", "30"],
            None,
            &[
                json!({ "id": "30", "type": 11, "parent_id": "10" }),
                json!({ "id": "10", "type": 0 }),
                owner_message(),
                json!({ "id": "50", "parent_id": "10" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("50".to_string()));
        let (line, body) = &seen[3];
        assert!(line.starts_with("POST /api/channels/10/threads "), "{line}");
        assert_eq!(body["type"], 11);
    }

    #[tokio::test]
    async fn a_lane_thread_in_an_announcement_channel_is_an_announcement_thread() {
        let (made, seen) = create(
            &["10"],
            None,
            &[
                json!({ "id": "30", "type": 10, "parent_id": "10" }),
                json!({ "id": "10", "type": 5 }),
                owner_message(),
                json!({ "id": "50", "parent_id": "10" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("50".to_string()));
        let (line, body) = &seen[3];
        assert!(line.starts_with("POST /api/channels/10/threads "), "{line}");
        assert_eq!(body["type"], 10);
    }

    /// A message that already has a work session's thread takes no second one: the next starts in
    /// the message's channel without a starter message, and its first post links the message.
    #[tokio::test]
    async fn a_second_lane_thread_from_a_message_starts_beside_it_and_links_it() {
        let (threads, seen) = rig(
            &["30"],
            None,
            &[
                json!({ "id": "30", "type": 0, "guild_id": "9" }),
                owner_message(),
                json!({ "id": "50", "parent_id": "30" }),
                json!({ "id": "50", "type": 11, "parent_id": "30" }),
                json!({ "id": "60", "channel_id": "50" }),
            ],
        )
        .await;
        let made = threads.create_now("30", "40", "T", true).await.unwrap();
        assert_eq!(made.id, "50");
        assert_eq!(
            requests(&seen).len(),
            3,
            "creation does not post the separate opener"
        );
        let opener = made.opener.unwrap();
        assert_eq!(
            threads.post_now(&made.id, &opener, "link:50", &[]).await,
            Posted::Confirmed
        );
        let seen = requests(&seen);
        let (line, body) = &seen[2];
        assert!(line.starts_with("POST /api/channels/30/threads "), "{line}");
        assert_eq!(body["name"], "T");
        assert_eq!(body["type"], 11);
        assert!(body.get("message").is_none(), "{body}");
        assert!(
            !seen
                .iter()
                .any(|(line, _)| line.contains("/messages/40/threads")),
            "nothing on the message"
        );
        let (line, body) = &seen[4];
        assert!(
            line.starts_with("POST /api/channels/50/messages "),
            "{line}"
        );
        assert_eq!(body["content"], "https://discord.com/channels/9/30/40");
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }

    #[tokio::test]
    async fn a_lane_thread_in_a_forum_is_a_post_with_a_starter_message() {
        let (made, seen) = create(
            &["15"],
            None,
            &[
                json!({ "id": "30", "type": 11, "parent_id": "15" }),
                json!({ "id": "15", "type": 15, "flags": 0 }),
                owner_message(),
                json!({ "id": "50", "parent_id": "15" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("50".to_string()));
        let (line, body) = &seen[3];
        assert!(line.starts_with("POST /api/channels/15/threads "), "{line}");
        assert_eq!(body["message"]["content"], "T");
        assert_eq!(body["message"]["allowed_mentions"]["parse"], json!([]));
        assert!(body.get("type").is_none());
    }

    #[tokio::test]
    async fn a_forum_that_requires_tags_is_refused_before_any_write() {
        let (made, seen) = create(
            &["15"],
            None,
            &[
                json!({ "id": "30", "type": 11, "parent_id": "15" }),
                json!({ "id": "15", "type": 15, "flags": 16 }),
            ],
        )
        .await;
        assert!(
            matches!(&made, Err((false, why)) if why.contains("tag")),
            "{made:?}"
        );
        assert!(seen.iter().all(|(line, _)| line.starts_with("GET ")));
    }

    /// With the watched `#cataly-work` carrying every status tag and showing a post to whoever sees
    /// the source, a lane thread is a post there: it starts with a link to the source and carries
    /// the working tag. A watched forum without those tags is not the work-session forum.
    #[tokio::test]
    async fn a_lane_thread_is_a_post_in_the_work_session_forum() {
        let (made, seen) = create(
            &["30", "16", "15"],
            Some("9"),
            &[
                listing(),
                json!({ "id": "30", "type": 0, "guild_id": "9" }),
                forum(),
                owner_message(),
                json!({ "id": "50", "parent_id": "15" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("50".to_string()));
        assert!(seen[0].0.starts_with("GET /api/guilds/9/channels "));
        let (line, body) = &seen[4];
        assert!(line.starts_with("POST /api/channels/15/threads "), "{line}");
        assert_eq!(body["name"], "T");
        assert_eq!(body["applied_tags"], json!(["71"]));
        assert_eq!(
            body["message"]["content"],
            "https://discord.com/channels/9/30/40"
        );
        assert_eq!(body["message"]["allowed_mentions"]["parse"], json!([]));
    }

    /// A source channel with permission overwrites the forum lacks (a private channel) keeps its
    /// lane thread on the message: a forum post would show the work to people who cannot see the
    /// request.
    #[tokio::test]
    async fn a_private_source_keeps_the_thread_on_the_message() {
        let private = json!({ "id": "30", "type": 0, "guild_id": "9", "permission_overwrites": [
            { "id": "9", "type": 0, "allow": "0", "deny": "1024" },
        ] });
        let (made, seen) = create(
            &["30", "15"],
            Some("9"),
            &[
                listing(),
                private.clone(),
                forum(),
                private,
                owner_message(),
                json!({ "id": "40", "parent_id": "30" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("40".to_string()));
        let (line, _) = &seen[5];
        assert!(
            line.starts_with("POST /api/channels/30/messages/40/threads "),
            "{line}"
        );
        assert!(
            !seen
                .iter()
                .any(|(line, _)| line.starts_with("POST /api/channels/15/"))
        );
    }

    /// A forum that is not watched is not used: Cataly would not read the owner there.
    #[tokio::test]
    async fn an_unwatched_forum_leaves_the_thread_on_the_message() {
        let (made, seen) = create(
            &["30"],
            Some("9"),
            &[
                listing(),
                json!({ "id": "30", "type": 0 }),
                owner_message(),
                json!({ "id": "40", "parent_id": "30" }),
            ],
        )
        .await;
        assert_eq!(made, Ok("40".to_string()));
        let (line, body) = &seen[3];
        assert!(
            line.starts_with("POST /api/channels/30/messages/40/threads "),
            "{line}"
        );
        assert_eq!(body["name"], "T", "no status word in the title");
    }

    /// The server's channels are listed once while the watched channels stay the same.
    #[tokio::test]
    async fn the_work_session_forum_is_looked_up_once() {
        let post = json!({ "id": "50", "type": 11, "parent_id": "15", "name": "Fix login",
            "applied_tags": ["72"] });
        let (threads, seen) = rig(
            &["10", "15"],
            Some("9"),
            &[post.clone(), listing(), forum(), post, forum()],
        )
        .await;
        for _ in 0..2 {
            assert_eq!(
                threads.status_now("50", ThreadStatus::NeedsYou).await,
                Ok(())
            );
        }
        let seen = requests(&seen);
        assert_eq!(seen.len(), 5);
        let listings = seen.iter().filter(|(line, _)| line.contains("/guilds/"));
        assert_eq!(listings.count(), 1);
    }

    /// A post's status tag replaces the one before; the owner's own tags stay; nothing is archived.
    #[tokio::test]
    async fn the_status_is_the_posts_tag() {
        let (set, seen) = status(
            ThreadStatus::Done,
            &[
                json!({ "id": "50", "type": 11, "parent_id": "15", "name": "Fix login",
                    "applied_tags": ["79", "71"], "thread_metadata": { "archived": false } }),
                listing(),
                forum(),
                json!({ "id": "50" }),
            ],
        )
        .await;
        assert_eq!(set, Ok(()));
        let (line, body) = &seen[3];
        assert!(line.starts_with("PATCH /api/channels/50 "), "{line}");
        assert_eq!(body, &json!({ "applied_tags": ["79", "73"] }));
    }

    /// A tag already in place needs no edit.
    #[tokio::test]
    async fn an_unchanged_status_edits_nothing() {
        let (set, seen) = status(
            ThreadStatus::NeedsYou,
            &[
                json!({ "id": "50", "type": 11, "parent_id": "15", "name": "Fix login",
                    "applied_tags": ["72"] }),
                listing(),
                forum(),
            ],
        )
        .await;
        assert_eq!(set, Ok(()));
        assert!(seen.iter().all(|(line, _)| line.starts_with("GET ")));
    }

    /// A thread outside the forum keeps its title, except the status word an earlier version put
    /// in front; an archived one is opened again for that edit.
    #[tokio::test]
    async fn an_old_status_word_leaves_the_title() {
        let (set, seen) = status(
            ThreadStatus::Working,
            &[
                json!({ "id": "50", "type": 11, "parent_id": "10", "name": "[done] Fix login",
                    "thread_metadata": { "archived": true } }),
                listing(),
                json!({ "id": "50" }),
            ],
        )
        .await;
        assert_eq!(set, Ok(()));
        let (line, body) = &seen[2];
        assert!(line.starts_with("PATCH /api/channels/50 "), "{line}");
        assert_eq!(body, &json!({ "name": "Fix login", "archived": false }));
    }

    #[test]
    fn old_status_words_come_off_the_title() {
        assert_eq!(untitled("Fix login"), Some("Fix login"));
        assert_eq!(untitled("[working] Fix login"), Some("Fix login"));
        assert_eq!(untitled("[done] [waiting] x"), Some("x"));
        assert_eq!(untitled("[done] "), None);
    }

    /// The work forum is a watched forum with every status tag, `#cataly-work` first; a forum with
    /// only the Done tag, or an unwatched one, is never it, and a renamed one still is.
    #[test]
    fn the_work_forum_has_every_status_tag_and_prefers_setups_name() {
        let id = |s: &str| Snowflake::parse(s).unwrap();
        let renamed = json!({ "id": "18", "type": 15, "name": "sessions",
            "available_tags": forum()["available_tags"].clone() });
        let mut listed = listing().as_array().cloned().unwrap_or_default();
        listed.push(renamed);
        assert_eq!(
            work_forum(&[id("17"), id("18"), id("15")], &listed),
            Some(id("15"))
        );
        assert_eq!(work_forum(&[id("17"), id("18")], &listed), Some(id("18")));
        assert_eq!(work_forum(&[id("16"), id("17")], &listed), None);
    }
}
