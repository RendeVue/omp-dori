//! The only worktree removal boundary. Durable authority is necessary, never sufficient.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::docs::{self, FILE};
use super::record::{Record, State};
use super::{Lanes, git};
use crate::host::Runtime;
use crate::host::startup::Cleanup;
use crate::worker::Place;

/// A file registered by the publish feature removed in 0.2.9; only its path is read.
#[derive(serde::Deserialize)]
struct Published {
    path: String,
}

/// Resolve paths where they are used, never against the hub's filesystem for a worker lane.
pub(super) async fn canonical_path(place: &Place, path: &str) -> Result<PathBuf, String> {
    match place {
        Place::Local => std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}")),
        Place::Worker(worker) => {
            let answer: serde_json::Value = crate::worker::link::connect(worker)
                .await?
                .call(
                    crate::worker::method::STAT,
                    serde_json::json!({ "path": path }),
                    Duration::from_secs(10),
                )
                .await?;
            answer
                .get("real")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .ok_or_else(|| format!("cannot resolve {path} on worker {worker}"))
        }
    }
}

/// How a kept worktree's reason starts when ignored files are all that keeps it; a close names
/// such a worktree in its answer.
pub(super) const ONLY_IGNORED: &str = "only ignored files remain";

/// What a finished close answers: its outcome, and each worktree only ignored files keep, so the
/// caller can ask the owner about them.
pub(super) fn close_answer(outcome: &str, receipt: &[String]) -> String {
    let mut answer = format!("closed {outcome}");
    let before = answer.len();
    for line in receipt.iter().filter(|line| line.contains(ONLY_IGNORED)) {
        answer.push_str("; ");
        answer.push_str(line);
    }
    if answer.len() > before {
        answer.push_str(
            "; ask the owner whether to delete those files: work.clean with their message \
             removes the worktree with them",
        );
    }
    answer
}

/// Who authorizes a removal, and with it whether ignored files may go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    /// The recorded close or fresh-rollback intent. Nothing ignored is deleted.
    Intent,
    /// The owner's word for a closed, completed session. Ignored files go with the worktree.
    OwnerDiscardsIgnored,
}

impl Authority {
    /// The record grants this removal and proves the session's writer is gone.
    fn check(self, saved: &Record) -> Result<(), String> {
        match self {
            Self::Intent => {
                let intent = saved
                    .intent
                    .as_ref()
                    .ok_or("no durable removal authority")?;
                match intent.outcome.as_str() {
                    "completed" => {}
                    "fresh-rollback" if saved.session_id.is_none() => {}
                    _ => return Err("the intent does not authorize removal".into()),
                }
                writer_gone(Some(intent.quiescence))
            }
            Self::OwnerDiscardsIgnored => {
                owner_may_clean(saved.state, saved.outcome.as_deref(), saved.startup_cleanup)
            }
        }
    }
}

fn writer_gone(exit: Option<Cleanup>) -> Result<(), String> {
    if exit.unwrap_or_default().confirmed() {
        Ok(())
    } else {
        Err("writer exit is unconfirmed (worker removal requires a reap acknowledgement)".into())
    }
}

/// The owner's word reaches only work that ended as done, with the exit of its last writer on
/// record as the close left it: an open, stopped or closing session keeps its files whatever
/// they are.
fn owner_may_clean(
    state: State,
    outcome: Option<&str>,
    exit: Option<Cleanup>,
) -> Result<(), String> {
    if !matches!(state, State::Closed) || outcome != Some("completed") {
        return Err("only a closed, completed work session's kept worktree is cleaned".into());
    }
    writer_gone(exit)
}

/// The ignored entries of a `git status --porcelain --ignored` listing when it lists nothing
/// else, as one short line (empty for an empty listing); `None` when a tracked or untracked
/// entry is listed.
fn ignored_only(status: &str) -> Option<String> {
    const SHOWN: usize = 6;
    let names = status
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.strip_prefix("!! "))
        .collect::<Option<Vec<_>>>()?;
    let shown = names
        .iter()
        .take(SHOWN)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    Some(match names.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    })
}

impl<R: Runtime> Lanes<R> {
    /// Re-read authority and preservation immediately before non-forced Git removal, locally
    /// or on the worker. Every unknown is a keep, including ignored files and stale ownership.
    pub(super) async fn remove_worktree(&self, rec: &Record, path: &str) -> Result<(), String> {
        self.remove(rec, path, Authority::Intent).await.map(drop)
    }

    /// A close's removals: one receipt line for each owned worktree. A removed path leaves the
    /// record, so a later worktree at that place is not this session's.
    pub(super) async fn remove_worktrees(&self, rec: &mut Record) -> Vec<String> {
        self.remove_each(rec, Authority::Intent).await
    }

    async fn remove_each(&self, rec: &mut Record, authority: Authority) -> Vec<String> {
        let mut lines = Vec::with_capacity(rec.worktrees.len());
        let mut kept = Vec::with_capacity(rec.worktrees.len());
        for path in &rec.worktrees {
            lines.push(match self.remove(rec, path, authority).await {
                Ok(gone) if gone.is_empty() => format!("worktree {path} removed"),
                Ok(gone) => format!("worktree {path} removed with its ignored files ({gone})"),
                Err(e) => {
                    kept.push(path.clone());
                    format!("worktree {path} kept: {e}")
                }
            });
        }
        rec.worktrees = kept;
        lines
    }

    /// `work.clean`: on the owner's word, removes a closed, completed session's kept worktrees
    /// whose only leftovers are ignored files, which go with them. Every other reason to keep a
    /// worktree still keeps it.
    pub(super) async fn clean(
        &self,
        key: &str,
        owner: &crate::hub::owner::Word,
    ) -> Result<String, String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        Authority::OwnerDiscardsIgnored.check(&rec)?;
        if rec.worktrees.is_empty() {
            return Err("the work session has no worktree".into());
        }
        crate::hub::owner::once(&self.env.store, owner, &format!("work.clean:{key}")).await?;
        let lines = self
            .remove_each(&mut rec, Authority::OwnerDiscardsIgnored)
            .await;
        rec.receipt.extend(lines.iter().cloned());
        let note = format!("cleaned; owner {}: {}", owner.tag(), owner.text);
        self.save(&rec, Some(rev), Some(note)).await?;
        Ok(lines.join("; "))
    }

    /// The one removal: `Ok` names the ignored entries that went with the worktree, if any.
    async fn remove(
        &self,
        rec: &Record,
        path: &str,
        authority: Authority,
    ) -> Result<String, String> {
        let _worktree_use = self.worktree_use.write().await;
        let (saved, _) = self.load(&rec.key).await?;
        if saved.empty_workspace.is_some()
            || saved.run_id != rec.run_id
            || !saved.worktrees.iter().any(|p| p == path)
        {
            return Err("worktree ownership changed".into());
        }
        authority.check(&saved)?;
        if self
            .session(&rec.key)
            .is_some_and(|s| crate::host::Control::alive(&*s))
        {
            return Err("a work session writer is still live".into());
        }
        if self.delivery_doubt(&saved).await.is_some() || self.undelivered(&rec.key).await > 0 {
            return Err("input is pending or uncertain".into());
        }
        let place = saved.place();
        // One resolution where the worktree lives serves both preservation checks below.
        let Ok(tree) = canonical_path(&place, path).await else {
            return Err("its path cannot be resolved".into());
        };
        if self.holds_published(path, &tree).await {
            return Err("it holds a published file".into());
        }
        if let Some(id) = &saved.session_id
            && self.lease_free(saved.worker.as_deref(), id).await != Some(true)
        {
            return Err("session lease is held or unknown".into());
        }
        self.worktree_unused(&saved, &place, path, &tree, authority)
            .await?;
        let dir = Path::new(path);
        let limit = Duration::from_secs(60);
        let (ok, status) = git::git(
            &place,
            dir,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignored",
            ],
            limit,
        )
        .await?;
        let ignored = match ignored_only(&status).filter(|_| ok) {
            Some(ignored) if ignored.is_empty() => ignored,
            Some(ignored) if authority == Authority::OwnerDiscardsIgnored => {
                // Its commits are on no remote of this checkout and no listing here shows them.
                if git::holds_repository(&place, dir, limit).await? {
                    return Err("a Git repository of its own lies inside it".into());
                }
                ignored
            }
            Some(ignored) => return Err(format!("{ONLY_IGNORED} ({ignored})")),
            None => {
                return Err(
                    "tracked, untracked or ignored content exists, or status is unreadable".into(),
                );
            }
        };
        let (ok, commits) = git::git(
            &place,
            dir,
            &["rev-list", "--count", "HEAD", "--not", "--remotes"],
            limit,
        )
        .await?;
        if !ok || commits.trim() != "0" {
            return Err("unpushed commits exist or commit preservation is unknown".into());
        }
        match git::git(&place, dir, &["worktree", "remove", path], limit).await {
            Ok((true, _)) => Ok(ignored),
            Ok((false, _)) => Err("git worktree remove refused; retained".into()),
            Err(e) if ignored.is_empty() => Err(e),
            // Git deletes the files before its own record of the worktree, which stays whole.
            Err(e) => Err(format!(
                "{e}; some of its ignored files may be deleted already"
            )),
        }
    }

    /// Caller holds `worktree_use` alone until removal finishes, fencing new path reservations.
    /// A close counts open sessions only. The owner's word also yields to a closed or stopped
    /// session that names the place: ignored files there may be its own.
    async fn worktree_unused(
        &self,
        rec: &Record,
        place: &Place,
        path: &str,
        tree: &Path,
        authority: Authority,
    ) -> Result<(), String> {
        let open_only = authority == Authority::Intent;
        let rows = self
            .env
            .store
            .read(move |r| r.lanes(open_only))
            .await
            .map_err(|e| format!("work sessions unreadable: {e}"))?;
        for row in rows {
            if row.key == rec.key {
                continue;
            }
            let Record {
                key,
                state,
                outcome,
                cwd,
                worktrees,
                worker,
                ..
            } = serde_json::from_str(&row.record)
                .map_err(|e| format!("work session {} unreadable: {e}", row.key))?;
            if worker != rec.worker {
                continue;
            }
            let closed = matches!(state, State::Closed);
            // Finished work no longer runs in its folder; what it kept is in its list.
            let done = closed && outcome.as_deref() == Some("completed");
            let places = std::iter::once(&cwd)
                .filter(|_| !done)
                .chain(worktrees.iter().filter(|p| done || *p != &cwd));
            for used in places {
                let real = if closed {
                    // Its place may be gone, and a worker is not asked about every old session:
                    // the path as recorded counts, resolved here when it is here.
                    let local = matches!(place, Place::Local);
                    local
                        .then(|| std::fs::canonicalize(used).ok())
                        .flatten()
                        .unwrap_or_else(|| PathBuf::from(used))
                } else {
                    canonical_path(place, used)
                        .await
                        .map_err(|e| format!("work session {key} path unreadable: {e}"))?
                };
                if real.starts_with(tree) || closed && Path::new(used).starts_with(path) {
                    return Err(format!("in use by work session {key}"));
                }
            }
        }
        Ok(())
    }

    /// Whether a worktree holds a file published before 0.2.9 (EVR-19: kept at close, so public
    /// links stay live). Older ownership records may name a symlink, so `real`, the worktree
    /// resolved where it lives, is compared too. An unreadable registry keeps the worktree.
    async fn holds_published(&self, worktree: &str, real: &Path) -> bool {
        docs::all::<Published>(&self.env.store, FILE)
            .await
            .map_or(true, |(all, damaged)| {
                !damaged.is_empty()
                    || all.iter().any(|(d, _)| {
                        let path = Path::new(&d.path);
                        path.starts_with(worktree) || path.starts_with(real)
                    })
            })
    }

    pub(super) async fn delivery_doubt(&self, rec: &Record) -> Option<String> {
        match self.mailbox(&rec.key).in_doubt_count().await {
            Ok(count) => {
                if count == 0 && rec.doubt.is_none() {
                    None
                } else {
                    Some(format!(
                        "{count} delivery(s) in doubt; worktrees kept; {}",
                        rec.doubt
                            .as_deref()
                            .unwrap_or("delivery outcome is unknown")
                    ))
                }
            }
            Err(error) => Some(format!(
                "delivery state unreadable; worktrees kept: {error}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_is_ignored_only_when_every_entry_is_ignored() {
        assert_eq!(ignored_only(""), Some(String::new()));
        assert_eq!(
            ignored_only("!! target/\n!! a.log\n").as_deref(),
            Some("target/, a.log")
        );
        for other in [
            "?? notes.txt",
            " M a.txt",
            "A  b.txt",
            "R  a -> b",
            "!!target/",
        ] {
            assert_eq!(
                ignored_only(&format!("!! target/\n{other}\n")),
                None,
                "{other}"
            );
            assert_eq!(
                ignored_only(&format!("{other}\n!! target/\n")),
                None,
                "{other}"
            );
        }
        let many = ["0", "1", "2", "3", "4", "5", "6", "7", "8"].map(|n| format!("!! d{n}/"));
        assert_eq!(
            ignored_only(&many.join("\n")).as_deref(),
            Some("d0/, d1/, d2/, d3/, d4/, d5/ and 3 more")
        );
    }

    #[test]
    fn the_owners_word_reaches_only_closed_completed_work_whose_writer_is_gone() {
        for exit in [
            Cleanup::LocalReaped,
            Cleanup::WorkerReaped,
            Cleanup::NotSpawned,
        ] {
            owner_may_clean(State::Closed, Some("completed"), Some(exit)).unwrap();
        }
        let gone = Some(Cleanup::LocalReaped);
        for (state, outcome, exit) in [
            (State::Closed, Some("completed"), None),
            (State::Closed, Some("completed"), Some(Cleanup::Unknown)),
            (State::Closed, Some("parked"), gone),
            (State::Closed, None, gone),
            (State::Closing, Some("completed"), gone),
            (State::Running, Some("completed"), gone),
            (State::Held, None, gone),
        ] {
            owner_may_clean(state, outcome, exit).unwrap_err();
        }
    }
}
