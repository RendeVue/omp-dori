//! Ops panel publication and work-session status. An uncertain create is reconciled against
//! message history before another create; a failed history read is never treated as absence.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::docs::{self, BOARD};
use super::record::Record;
use super::{BoxFut, Lanes, ThreadStatus};
use crate::host::{Control, Runtime};
use crate::store::Store;
pub(crate) const EVERY_MS: i64 = 60_000;
/// A body whose gist is unchanged (only numbers that move on their own differ) waits this long.
pub(crate) const QUIET_MS: i64 = 15 * 60_000;

/// What the board needs from a messenger.
pub(crate) trait Board: Send + Sync {
    fn board_find<'a>(
        &'a self,
        channel: &'a str,
        before: Option<&'a str>,
    ) -> BoxFut<'a, Result<Found, String>>;
    /// Creates a message; `Err((uncertain, why))`.
    fn board_create<'a>(
        &'a self,
        channel: &'a str,
        text: &'a str,
        nonce: &'a str,
    ) -> BoxFut<'a, Result<String, (bool, String)>>;
    /// Replaces a post's body. `upload` sends the board's images again, replacing the ones it
    /// has (a changed image); without it the post keeps them.
    fn board_edit<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
        text: &'a str,
        upload: bool,
    ) -> BoxFut<'a, Result<(), String>>;
    /// Pins a newly created post where the messenger and the bot's permissions allow; best effort.
    /// `Err((refused, why))`: `refused` when the bot lacks the permission to pin.
    fn board_pin<'a>(
        &'a self,
        _channel: &'a str,
        _message: &'a str,
    ) -> BoxFut<'a, Result<(), (bool, String)>> {
        Box::pin(async { Ok(()) })
    }
    /// Whether the messenger shows the post pinned; `None` when it cannot tell.
    fn board_is_pinned<'a>(
        &'a self,
        _channel: &'a str,
        _message: &'a str,
    ) -> BoxFut<'a, Option<bool>> {
        Box::pin(async { None })
    }
}

pub(crate) enum Found {
    Message(String),
    Absent,
    More(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Post {
    pub(crate) message: Option<String>,
    /// `pending` while a create is in flight, `doubt` after an uncertain one.
    pub(crate) state: Option<String>,
    pub(crate) body: String,
    pub(crate) at_ms: i64,
    /// SHA-256 of the gist the post last showed; empty before the first post that recorded it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) gist: String,
    /// The images the post last uploaded, by their digest; empty while it shows the stock ones.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) media: String,
    pub(crate) attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) search_before: Option<String>,
}

/// What a post shows: its body, the gist worth an edit within the minute, and the digest of the
/// images the body refers to (empty while they are the stock ones).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shown<'a> {
    pub(crate) body: &'a str,
    pub(crate) gist: &'a str,
    pub(crate) media: &'a str,
}

/// One step for one destination; returns the post to store, or `None` when nothing is due. `write`
/// stores the pending mark before the create. A changed `shown.media` edits the post and uploads
/// its images again.
pub(crate) async fn step<B: Board + ?Sized, F, Fut>(
    board: &B,
    channel: &str,
    post: &Post,
    shown: Shown<'_>,
    now: i64,
    write: F,
) -> Option<Post>
where
    F: FnOnce(Post) -> Fut,
    Fut: Future<Output = bool>,
{
    let mut prior = post.clone();
    if prior.state.is_some() {
        match board
            .board_find(channel, prior.search_before.as_deref())
            .await
        {
            Ok(Found::Message(id)) => {
                prior.message = Some(id);
                prior.state = None;
                prior.search_before = None;
                prior.body.clear();
                prior.at_ms = 0;
            }
            Ok(Found::Absent) => {
                prior.state = None;
                prior.search_before = None;
                prior.body.clear();
                prior.at_ms = 0;
            }
            Ok(Found::More(before)) => {
                return Some(Post {
                    search_before: Some(before),
                    ..prior
                });
            }
            Err(error) => {
                crate::log::warn("panel history not read", &[("error", &error)]);
                return None;
            }
        }
    }
    let upload = prior.media != shown.media;
    if (prior.body == shown.body && !upload) || now - prior.at_ms < EVERY_MS {
        return None;
    }
    let mut next = Post {
        body: shown.body.to_string(),
        at_ms: now,
        media: shown.media.to_string(),
        ..prior.clone()
    };
    if let Some(id) = &prior.message {
        if let Err(e) = board.board_edit(channel, id, shown.body, upload).await {
            crate::log::warn("board edit failed", &[("channel", &channel), ("error", &e)]);
            return Some(Post {
                at_ms: now,
                ..prior.clone()
            });
        }
        return Some(next);
    }
    next.attempts += 1;
    let pending = Post {
        state: Some("pending".into()),
        ..next.clone()
    };
    if !write(pending).await {
        return None;
    }
    let nonce = format!("board:{channel}:{}", next.attempts);
    Some(
        match board.board_create(channel, shown.body, &nonce).await {
            Ok(id) => Post {
                message: Some(id),
                state: None,
                ..next
            },
            Err((true, why)) => {
                crate::log::warn(
                    "board creation uncertain",
                    &[("channel", &channel), ("error", &why)],
                );
                Post {
                    state: Some("doubt".into()),
                    ..next
                }
            }
            Err((false, why)) => {
                crate::log::warn(
                    "board creation refused",
                    &[("channel", &channel), ("error", &why)],
                );
                Post {
                    state: None,
                    body: String::new(),
                    ..next
                }
            }
        },
    )
}

/// One step for the post recorded under `key`, its record kept in the store: unchanged content and
/// a pending or doubtful post are left alone; a change within the minute returns when it is due;
/// else [`step`] runs and a new post is pinned. `shown` is the body and its gist, the part worth an
/// edit within the minute; a body whose gist is the last post's waits [`QUIET_MS`] from it, and a
/// changed image is a change too. `force` counts an unchanged body as a change (still at most once
/// a minute).
pub(crate) async fn publish<B: Board + ?Sized>(
    store: &Store,
    board: &B,
    key: &str,
    channel: &str,
    shown: Shown<'_>,
    now: i64,
    force: bool,
) -> Option<i64> {
    // The update time alone is no change.
    let content = |b: &str| {
        b.rsplit_once("\nupdated ")
            .map_or(b, |(c, _)| c)
            .to_string()
    };
    let (mut post, version) = match docs::get::<Post>(store, BOARD, key).await {
        Ok(Some(p)) => p,
        Ok(None) => (Post::default(), 0),
        Err(e) => {
            crate::log::warn("board record unreadable", &[("error", &e)]);
            return None;
        }
    };
    if post.state.is_none()
        && !force
        && content(&post.body) == content(shown.body)
        && post.media == shown.media
    {
        return None;
    }
    let gist = crate::config::sha256_hex(shown.gist.as_bytes());
    let wait = if force || post.gist != gist || post.media != shown.media {
        EVERY_MS
    } else {
        QUIET_MS
    };
    if post.state.is_none() && now - post.at_ms < wait {
        return Some(post.at_ms + wait);
    }
    if force {
        post.body.clear();
    }
    let created = post.message.is_none();
    let mut stored = version;
    let (s, k) = (store.clone(), key.to_string());
    let revision = &mut stored;
    let write = |pending: Post| async move {
        let saved = docs::put(&s, BOARD, &k, &pending, Some(*revision))
            .await
            .is_ok();
        if saved {
            *revision += 1;
        }
        saved
    };
    let mut posted = step(board, channel, &post, shown, now, write).await?;
    if posted.body == shown.body {
        posted.gist = gist;
    }
    if created
        && let Some(id) = &posted.message
        && let Err((_, why)) = board.board_pin(channel, id).await
    {
        crate::log::info("board post not pinned", &[("error", &why)]);
    }
    if let Err(e) = docs::put(store, BOARD, key, &posted, Some(stored)).await {
        crate::log::warn("board record not saved", &[("error", &e)]);
    }
    None
}

/// The lanes as the ops panel counts them, by the status their threads show ([`ThreadStatus`]).
#[derive(Debug, Default)]
pub(crate) struct OpsCounts {
    /// Open lanes in progress.
    pub(crate) running: usize,
    /// The other open lanes: they need the owner.
    pub(crate) waiting: usize,
    /// The model of each live lane session (`provider/id`, or the requested selector until OMP
    /// names one).
    pub(crate) models: Vec<String>,
    /// Per worker: its open lanes, and how many of them are lost and wait for it to come back.
    pub(crate) workers: std::collections::HashMap<String, (usize, usize)>,
    pub(crate) work: Vec<crate::jobs::ops::render::work::Line>,
    pub(crate) work_error: Option<String>,
}

impl<R: Runtime> Lanes<R> {
    /// Lanes for the ops panel.
    pub(crate) async fn ops_counts(&self) -> OpsCounts {
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(error) => {
                return OpsCounts {
                    work_error: Some(error.to_string()),
                    ..OpsCounts::default()
                };
            }
        };
        let mut counts = OpsCounts::default();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                counts.work_error =
                    Some(format!("work session {} has an unreadable record", row.key));
                continue;
            };
            let status = ThreadStatus::of(rec.state);
            let snapshot = self.session(&rec.key).map(|session| session.snapshot());
            let progress = snapshot
                .as_deref()
                .filter(|s| s.session_id.is_some() && s.session_id == rec.session_id)
                .and_then(|s| s.progress.as_ref());
            counts.work.push(crate::jobs::ops::render::work::Line {
                key: rec.key,
                run: rec.run_id,
                title: rec.title,
                status,
                todo_counts: progress
                    .and_then(|p| p.todos.as_ref())
                    .map(|todos| (todos.done, todos.total)),
                context_percent: progress.and_then(|p| p.context_percent),
            });
            if status == ThreadStatus::Working {
                counts.running += 1;
            } else {
                counts.waiting += 1;
            }
            if let Some(worker) = rec.worker {
                let on = counts.workers.entry(worker).or_default();
                on.0 += 1;
                on.1 += usize::from(rec.lost.is_some());
            }
        }
        counts.models = self
            .live_map()
            .values()
            .filter(|s| s.alive())
            .map(|s| {
                let snap = s.snapshot();
                snap.model
                    .clone()
                    .unwrap_or_else(|| snap.requested_model.clone())
            })
            .collect();
        counts
    }

    /// Voice's lane status read (VOICE req. 69): every open lane with its live state and since
    /// when, then the sessions that are not lanes (`others`).
    #[cfg_attr(not(feature = "voice"), allow(dead_code))]
    pub(crate) async fn status_lines(&self, others: &[String]) -> Result<String, String> {
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .map_err(|e| e.to_string())?;
        let mut text = String::new();
        for row in &rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                let _ = writeln!(text, "{}: record damaged", row.key);
                continue;
            };
            let line = match self.session(&rec.key).map(|s| s.snapshot()) {
                Some(s) => format!(
                    "{}: {}, agent {} since {}{}",
                    rec.key,
                    rec.status(self.cfg().hub.language),
                    format!("{:?}", s.status).to_lowercase(),
                    crate::jobs::instant_text(s.updated_ms),
                    if s.dialogs.is_empty() {
                        ""
                    } else {
                        ", approval pending"
                    }
                ),
                None => format!(
                    "{}: {}, no live agent, opened {}",
                    rec.key,
                    rec.status(self.cfg().hub.language),
                    crate::jobs::instant_text(rec.opened_ms)
                ),
            };
            let _ = writeln!(text, "{line}");
        }
        if rows.is_empty() {
            text.push_str("no open work sessions\n");
        }
        for other in others {
            let _ = writeln!(text, "{other}");
        }
        Ok(text.trim_end().to_string())
    }

    /// Voice's report read (VOICE req. 69): the newest current-run report of up to `count` open
    /// lanes, newest first, each cut to `each` characters.
    #[cfg_attr(not(feature = "voice"), allow(dead_code))]
    pub(crate) async fn newest_reports(&self, count: usize, each: usize) -> Result<String, String> {
        let newest = self
            .env
            .store
            .read(crate::store::Reads::newest_open_reports)
            .await
            .map_err(|e| e.to_string())?;
        let lines: Vec<String> = newest
            .iter()
            .take(count)
            .map(|r| {
                format!(
                    "{} ({}, {}): {}",
                    r.key,
                    r.kind,
                    crate::jobs::instant_text(r.at_ms),
                    super::evidence::cut(&super::evidence::display(&r.text), each)
                )
            })
            .collect();
        Ok(if lines.is_empty() {
            "no reports yet".into()
        } else {
            lines.join("\n")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        /// Each edit that sent the board's images again, by message.
        uploads: Mutex<Vec<String>>,
        answer: Mutex<Option<Result<String, (bool, String)>>>,
        found: Mutex<Option<Result<Found, String>>>,
    }

    impl Board for Fake {
        fn board_find<'a>(
            &'a self,
            _c: &'a str,
            _before: Option<&'a str>,
        ) -> BoxFut<'a, Result<Found, String>> {
            let found = self.found.lock().unwrap().take();
            Box::pin(async move { found.unwrap_or_else(|| Err("history unavailable".into())) })
        }
        fn board_create<'a>(
            &'a self,
            _c: &'a str,
            text: &'a str,
            _n: &'a str,
        ) -> BoxFut<'a, Result<String, (bool, String)>> {
            self.calls.lock().unwrap().push(format!("create {text}"));
            let a = self
                .answer
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Ok("700000000000000001".into()));
            Box::pin(async move { a })
        }
        fn board_edit<'a>(
            &'a self,
            _c: &'a str,
            m: &'a str,
            text: &'a str,
            upload: bool,
        ) -> BoxFut<'a, Result<(), String>> {
            self.calls.lock().unwrap().push(format!("edit {m} {text}"));
            if upload {
                self.uploads.lock().unwrap().push(m.to_string());
            }
            Box::pin(async { Ok(()) })
        }
    }

    async fn ok(_: Post) -> bool {
        true
    }

    /// A post's body with no gist, showing `media`.
    fn shown<'a>(body: &'a str, media: &'a str) -> Shown<'a> {
        Shown {
            body,
            gist: "",
            media,
        }
    }

    /// Unknown history cannot trigger a create; finding the original edits that same message.
    #[tokio::test]
    async fn created_once_and_reconciled_after_a_lost_acknowledgement() {
        let fake = Fake::default();
        let p0 = Post::default();
        let p1 = step(&fake, "c", &p0, shown("one", ""), 100_000, ok)
            .await
            .unwrap();
        assert_eq!(p1.message.as_deref(), Some("700000000000000001"));
        assert!(
            step(&fake, "c", &p1, shown("one", ""), 400_000, ok)
                .await
                .is_none(),
            "unchanged body"
        );
        assert!(
            step(&fake, "c", &p1, shown("two", ""), 130_000, ok)
                .await
                .is_none(),
            "within the minute"
        );
        let p2 = step(&fake, "c", &p1, shown("two", ""), 160_001, ok)
            .await
            .unwrap();
        assert_eq!(p2.body, "two");
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        assert!(fake.calls.lock().unwrap()[1].starts_with("edit 700000000000000001"));
        // An uncertain create leaves the destination in doubt; nothing is created again.
        let fake = Fake::default();
        *fake.answer.lock().unwrap() = Some(Err((true, "timeout".into())));
        let d = step(&fake, "c", &Post::default(), shown("one", ""), 100_000, ok)
            .await
            .unwrap();
        assert_eq!(d.state.as_deref(), Some("doubt"));
        assert!(
            step(&fake, "c", &d, shown("three", ""), 900_000, ok)
                .await
                .is_none()
        );
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        *fake.found.lock().unwrap() = Some(Ok(Found::Message("700000000000000099".into())));
        let recovered = step(&fake, "c", &d, shown("three", ""), 900_001, ok)
            .await
            .unwrap();
        assert_eq!(recovered.message.as_deref(), Some("700000000000000099"));
        assert!(recovered.state.is_none());
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            ["create one", "edit 700000000000000099 three"]
        );
        // Only a complete successful search proving absence permits a new create.
        *fake.found.lock().unwrap() = Some(Ok(Found::Absent));
        *fake.answer.lock().unwrap() = Some(Ok("700000000000000100".into()));
        let replaced = step(&fake, "c", &d, shown("four", ""), 960_002, ok)
            .await
            .unwrap();
        assert_eq!(replaced.message.as_deref(), Some("700000000000000100"));
        assert_eq!(fake.calls.lock().unwrap().last().unwrap(), "create four");
        // A clear refusal clears the pending mark, so a later pass may try again.
        let fake = Fake::default();
        *fake.answer.lock().unwrap() = Some(Err((false, "403".into())));
        let r = step(&fake, "c", &Post::default(), shown("one", ""), 100_000, ok)
            .await
            .unwrap();
        assert!(r.state.is_none() && r.message.is_none());
        // A pending mark that cannot be stored stops before the create.
        let fake = Fake::default();
        assert!(
            step(
                &fake,
                "c",
                &Post::default(),
                shown("one", ""),
                100_000,
                |_| async { false }
            )
            .await
            .is_none()
        );
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    /// An image changed while the body stayed as it was is a change: the post is edited and its
    /// images are sent again, once the minute allows.
    #[tokio::test]
    async fn a_changed_image_edits_the_post_and_sends_it_again() {
        let fake = Fake::default();
        let p1 = step(&fake, "c", &Post::default(), shown("one", ""), 100_000, ok)
            .await
            .unwrap();
        assert_eq!(p1.media, "");
        assert!(fake.uploads.lock().unwrap().is_empty());
        let p2 = step(&fake, "c", &p1, shown("one", "digest"), 160_001, ok)
            .await
            .unwrap();
        assert_eq!(p2.media, "digest");
        assert_eq!(p2.body, "one");
        assert_eq!(
            fake.uploads.lock().unwrap().as_slice(),
            ["700000000000000001"]
        );
        assert!(
            step(&fake, "c", &p2, shown("one", "digest"), 900_000, ok)
                .await
                .is_none(),
            "the same images again"
        );
        // Back to the stock images: they are sent again too.
        let p3 = step(&fake, "c", &p2, shown("one", ""), 900_001, ok)
            .await
            .unwrap();
        assert_eq!(p3.media, "");
        assert_eq!(fake.uploads.lock().unwrap().len(), 2);
    }
}
