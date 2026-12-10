//! The release notice (IR-21, IR-22; req. 36-39; owner decision 12): once a day the hub reads
//! GitHub's latest stable release and tells the owner, once per version, when it is newer than this
//! binary. It never downloads, installs or restarts anything by itself; `cataly update` does that
//! when the owner runs it or asks the lead, whose `update.install` starts it (`hub::updater`). A
//! version the owner rolled back from is never announced again. With the check off
//! no request is made. The notice, and the message after the hub first runs an updated or rolled
//! back version, go to `[update] destinations`, else to the owner's home room through the normal
//! outgoing path; they are never work for the lead.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::Jobs;
use super::event::{self, Emit, EventKind, Severity, Template};
use super::memory::Memory;
use crate::config::{Config, Language};
use crate::log;
use crate::proto::{LeadStart, Resumed};
use crate::store::{Apply, NewEvent};
use crate::sys::install::Layout;
use crate::sys::now_ms;
use crate::sys::release::{self, Release, Version};

/// The memory this task keeps (survives a restart, IR req. 39).
const JOB: &str = "update";
const SUBJECT: &str = "release";
/// The memory subject holding the version of the hub's last run.
const HUB: &str = "hub";
/// One check per day; the next is due a day after the attempt, whatever its result (IR req. 36).
const EVERY_MS: i64 = 24 * 60 * 60 * 1000;
/// How often the task looks at the config and the clock while it waits.
const LOOK: Duration = Duration::from_secs(30);

/// The sessions the hub brought back at start; `None` while it is still bringing them back. A
/// lead still recovering is said as such, never as final.
pub(crate) type ResumedView = Arc<dyn Fn() -> Option<Resumed> + Send + Sync>;

/// How long the message after an update waits for the sessions to come back.
const RESUME_WAIT: Duration = Duration::from_mins(1);
/// How long the final result may still take after that: one whole recovery episode with its last
/// attempt and cleanup, and a margin.
const FINAL_WAIT: Duration = Duration::from_secs(
    crate::host::startup::EPISODE_BUDGET.as_secs()
        + crate::host::startup::STARTUP_BUDGET.as_secs()
        + crate::host::startup::STARTUP_CLEANUP_BUDGET.as_secs()
        + 30,
);
/// The episode target prefix of a lane.
const LANE_TARGET: &str = "lane:";

/// Runs until the hub stops. `layout` is the program folder holding the silenced version and the
/// install records. First, once per version change, the owner hears that the hub now runs a newer
/// (or, after a rollback, an older) version than its previous run, and which sessions it resumed.
/// Sessions still recovering after a minute are said to be recovering, never as final, and the
/// second message reports the result or the last known state when the final wait runs out.
pub(crate) async fn run(
    jobs: Jobs,
    layout: Option<Layout>,
    resumed: ResumedView,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let started = Instant::now();
    // Keep the old log open: a new owner request replaces it atomically and reports its own
    // outcome. The old updater may still append its final result after this hub starts.
    let mut outcome_log = std::fs::File::open(&jobs.ctx().update_log).ok();
    let mut memory = load(&jobs).await?;
    let mut watched = BTreeSet::new();
    let mut pending = None;
    if let Some(previous) = changed(&mut memory, layout.as_ref()) {
        // Unsaved when the hub stops meanwhile, so the next start says it.
        let Some(sessions) = settle(&jobs, &resumed, &mut watched, RESUME_WAIT, &mut stop).await
        else {
            return Ok(());
        };
        let config = Arc::clone(&jobs.ctx().config.borrow());
        let text = sessions_text(config.hub.language, sessions.as_ref(), false);
        if let Some(event) = updated(&previous, &text, &config) {
            jobs.ctx()
                .stream
                .append(vec![event])
                .await
                .map_err(|e| e.to_string())?;
        }
        if !sessions.as_ref().is_some_and(Resumed::settled) {
            pending = Some(previous);
        }
    }
    save(&jobs, memory).await?;
    if pending.is_some() {
        let Some(sessions) = settle(&jobs, &resumed, &mut watched, FINAL_WAIT, &mut stop).await
        else {
            return Ok(());
        };
        let config = Arc::clone(&jobs.ctx().config.borrow());
        let text = sessions_text(config.hub.language, sessions.as_ref(), true);
        jobs.ctx()
            .stream
            .append(vec![final_result(&text, &config)])
            .await
            .map_err(|e| e.to_string())?;
    }
    let silenced_file = layout.map(|l| l.silenced());
    loop {
        post_outcome(&jobs, &mut outcome_log).await?;
        let config = Arc::clone(&jobs.ctx().config.borrow());
        let mut memory = load(&jobs).await?;
        let last = memory
            .get(SUBJECT, "last_check_ms")
            .and_then(|v| v.parse::<i64>().ok());
        let since_start = started.elapsed();
        let wait_start = config.update.first_after.saturating_sub(since_start);
        let wait_day = last.map_or(Duration::ZERO, |l| {
            Duration::from_millis(u64::try_from(l + EVERY_MS - now_ms()).unwrap_or(0))
        });
        let wait = if config.update.check {
            wait_start.max(wait_day)
        } else {
            LOOK
        };
        if !wait.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(wait.min(LOOK)) => continue,
                _ = stop.changed() => return Ok(()),
            }
        }
        memory.transition(SUBJECT, "last_check_ms", &now_ms().to_string());
        let api = config.update.api()?;
        let fetched = tokio::select! {
            r = release::fetch_release(&api, None) => r,
            _ = stop.changed() => return Ok(()),
        };
        let notice = match fetched {
            Ok(Some(latest)) => notice(
                &mut memory,
                &latest,
                silenced(silenced_file.as_ref()).as_ref(),
                &config,
            ),
            Ok(None) => None,
            Err(e) => {
                log::warn("release check failed", &[("error", &e)]);
                None
            }
        };
        if let Some(notice) = notice {
            jobs.ctx()
                .stream
                .append(vec![notice])
                .await
                .map_err(|e| e.to_string())?;
        }
        save(&jobs, memory).await?;
    }
}

/// Send the old updater's failure through the existing post-update route and notice memory.
async fn post_outcome(jobs: &Jobs, log: &mut Option<std::fs::File>) -> Result<(), String> {
    let Some((message, result)) = log.as_mut().and_then(stopped_outcome) else {
        return Ok(());
    };
    let mut memory = load(jobs).await?;
    if memory.transition(HUB, "outcome", &format!("{message}\n{result}")) {
        let config = Arc::clone(&jobs.ctx().config.borrow());
        let kind = EventKind::OwnerOp;
        let emit = Emit::new(kind, Severity::Warning, false, "hub")
            .with("op", "update.install")
            .with("message", message)
            .with("result", result);
        jobs.ctx()
            .stream
            .append(vec![post(
                emit,
                &kind.owner_wording(config.hub.language),
                &config,
            )])
            .await
            .map_err(|e| e.to_string())?;
        save(jobs, memory).await?;
    }
    *log = None;
    Ok(())
}

/// A switch-back or attention outcome from the previous hub's owner-requested update. Read only
/// the header and a bounded tail, never a package manager's entire download log. These are the
/// existing CLI outcome prefixes (`cli::install::Say`), in either language; a partial last line
/// is not an outcome yet. The normal release-task tick also catches a result appended after start.
fn stopped_outcome(file: &mut std::fs::File) -> Option<(String, String)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut head = [0; 1024];
    let count = file.read(&mut head).ok()?;
    let head = String::from_utf8_lossy(head.get(..count)?);
    let (message, _) = head
        .strip_prefix("update started on the owner's message ")?
        .split_once(": ")?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(64 * 1024)))
        .ok()?;
    let mut tail = Vec::new();
    file.take(64 * 1024).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let (_, result) = tail.strip_suffix('\n')?.rsplit_once("\ncataly: ")?;
    let (outcome, _) = result.split_once(": ")?;
    matches!(
        outcome,
        "switched back" | "needs attention" | "되돌림" | "확인 필요"
    )
    .then(|| (message.to_string(), result.to_string()))
}

async fn load(jobs: &Jobs) -> Result<Memory, String> {
    let rows = jobs
        .ctx()
        .store
        .read(|r| r.memory(JOB, false))
        .await
        .map_err(|e| e.to_string())?;
    Ok(Memory::new(JOB, false, rows))
}

async fn save(jobs: &Jobs, memory: Memory) -> Result<(), String> {
    jobs.ctx()
        .store
        .apply(Apply {
            memory: memory.into_writes(),
            ..Apply::default()
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// The version the owner rolled back from, if any.
fn silenced(file: Option<&PathBuf>) -> Option<Version> {
    let bytes = crate::sys::fs::read_private(file?, 64).ok()??;
    Version::parse(String::from_utf8_lossy(&bytes).trim())
}

/// The previous run's version when this run's differs: an update or a rollback, once per change,
/// never on an ordinary restart. The previous run's version is kept in this task's memory; before
/// any run recorded one, the install records' previous version counts when this binary is the
/// installed current one.
fn changed(memory: &mut Memory, layout: Option<&Layout>) -> Option<String> {
    let latest = release::VERSION;
    let recorded = memory.get(HUB, "version").map(str::to_string);
    memory.transition(HUB, "version", latest);
    let previous = recorded.or_else(|| {
        let l = layout.filter(|l| l.current_version().as_deref() == Some(latest))?;
        Some(crate::sys::install::role(l, "previous")?.version)
    })?;
    (previous != latest).then_some(previous)
}

/// Detect a version change for the lead's startup wake without consuming the owner's update
/// notice. The update task still persists the version only when it sends that notice.
pub(crate) async fn version_changed(jobs: &Jobs, layout: Option<&Layout>) -> bool {
    match load(jobs).await {
        Ok(mut memory) => changed(&mut memory, layout)
            .as_deref()
            .and_then(Version::parse)
            .is_some(),
        Err(error) => {
            log::warn("previous version not read", &[("error", &error)]);
            false
        }
    }
}

/// Polls the sessions until nothing is still recovering, or `wait` passes: `None` when the hub
/// stops meanwhile, else the sessions as last seen (`None` inside while the hub has not said).
/// Lanes whose recovery episode was seen active are followed to their end.
async fn settle(
    jobs: &Jobs,
    resumed: &ResumedView,
    watched: &mut BTreeSet<String>,
    wait: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Option<Option<Resumed>> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let now = sessions(jobs, resumed, watched).await;
        if now.as_ref().is_some_and(Resumed::settled) || tokio::time::Instant::now() >= deadline {
            return Some(now);
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = stop.changed() => return None,
        }
    }
}

/// The hub's view of its sessions, with the lanes whose resume is recovering or ended held.
async fn sessions(
    jobs: &Jobs,
    resumed: &ResumedView,
    watched: &mut BTreeSet<String>,
) -> Option<Resumed> {
    let mut r = resumed()?;
    let episodes = match jobs
        .ctx()
        .store
        .read(crate::store::Reads::startup_episodes)
        .await
    {
        Ok(episodes) => episodes,
        Err(e) => {
            log::warn("lane recovery not read", &[("error", &e)]);
            Vec::new()
        }
    };
    let now = now_ms();
    for e in &episodes {
        let Some(key) = e.target.strip_prefix(LANE_TARGET) else {
            continue;
        };
        let active = e.state == "active" && e.deadline_ms > now;
        if active {
            watched.insert(key.to_string());
        }
        if !watched.contains(key) {
            continue;
        }
        if active {
            r.lanes_recovering.push(key.to_string());
        } else if e.state == "bound" {
            if !r.lane_names.iter().any(|n| n == key) {
                r.lane_names.push(key.to_string());
            }
        } else {
            r.lanes_held.push(key.to_string());
        }
    }
    r.lanes = r.lanes.max(r.lane_names.len());
    Some(r)
}

/// The sessions part of the version-change messages. Only the preliminary message promises
/// another report; the terminal one points the owner to status if recovery is still unresolved.
fn sessions_text(language: Language, sessions: Option<&Resumed>, terminal: bool) -> String {
    let mut text = match (sessions, language) {
        (Some(r), _) => resumed_summary(language, r),
        (None, Language::Korean) => "세션을 아직 되살리는 중입니다(대화와 작업은 보존됨).".into(),
        (None, Language::English) => {
            "The sessions are still coming back (conversations and work are kept).".into()
        }
    };
    if !sessions.is_some_and(Resumed::settled) {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(match (language, terminal) {
            (Language::Korean, false) => "최종 결과는 확정되면 따로 알려드립니다.",
            (Language::English, false) => "The final result follows when it is known.",
            (Language::Korean, true) => {
                "대기 시간 안에 복구 완료를 확인하지 못했습니다. \
                 현재 상태는 `cataly status chat` 또는 `cataly status work`에서 확인하세요."
            }
            (Language::English, true) => {
                "Recovery could not be confirmed within the wait. \
                 Check `cataly status chat` or `cataly status work` for the current status."
            }
        });
    }
    text
}

/// The message after an update or a rollback from `previous`, with the sessions text.
fn updated(previous: &str, sessions: &str, config: &Config) -> Option<NewEvent> {
    let latest = release::VERSION;
    let (old, new) = (Version::parse(previous)?, Version::parse(latest)?);
    if old == new {
        return None;
    }
    let rolled_back = new < old;
    let language = config.hub.language;
    let template = config
        .update
        .updated(language, rolled_back)
        .map_err(|e| log::warn("update message template", &[("error", &e)]))
        .ok()?;
    let kind = if rolled_back {
        EventKind::UpdateRolledBack
    } else {
        EventKind::UpdateDone
    };
    let emit = Emit::new(kind, Severity::Info, false, "hub")
        .with("previous", previous)
        .with("latest", latest)
        .with("sessions", sessions);
    Some(post(emit, &template, config))
}

/// The second message after a version change: settled sessions or their last known state.
fn final_result(sessions: &str, config: &Config) -> NewEvent {
    let kind = EventKind::UpdateSessions;
    let wording = match config.hub.language {
        Language::Korean => "{latest} 버전으로 전환한 후 세션 복구 결과: {sessions}",
        Language::English => "Session recovery after switching to {latest}: {sessions}",
    };
    let template = Template::parse(wording, kind).unwrap_or_else(|_| kind.default_wording());
    let emit = Emit::new(kind, Severity::Info, false, "hub")
        .with("latest", release::VERSION)
        .with("sessions", sessions);
    post(emit, &template, config)
}

/// The CLI's summary of the hub's resumed sessions, empty when none are known.
pub(crate) fn resumed_text(language: Language, resumed: Option<Resumed>) -> String {
    resumed.map_or_else(String::new, |r| sessions_text(language, Some(&r), false))
}

/// What the hub brought back, in the owner's language: how the lead came back (a fresh lead
/// says why, one not running says why when the hub knows) and the lanes running again by name.
/// A hub before 0.1.2 says only whether the lead runs and how many lanes do.
fn resumed_summary(language: Language, resumed: &Resumed) -> String {
    let korean = language == Language::Korean;
    let lead = match resumed.lead_start {
        None if resumed.lead && korean => Some("Cataly가 실행 중입니다.".to_string()),
        None if resumed.lead => Some("Cataly is running.".to_string()),
        None => None,
        Some(how) => {
            let lost = |ko: &str, en: &str| {
                if korean {
                    format!("Cataly는 이전 대화를 이어가지 못해 새로 시작했습니다({ko}).")
                } else {
                    format!(
                        "Cataly could not continue its earlier conversation and started fresh ({en})."
                    )
                }
            };
            Some(match (how, korean) {
                (LeadStart::Resumed, true) => "Cataly를 이어서 열었습니다.".into(),
                (LeadStart::Resumed, false) => "Resumed Cataly.".into(),
                (LeadStart::First, true) => "Cataly를 새로 시작했습니다(이전 대화 없음).".into(),
                (LeadStart::First, false) => {
                    "Started Cataly fresh (no earlier conversation).".into()
                }
                (LeadStart::Asked, true) => "Cataly를 요청대로 새로 시작했습니다.".into(),
                (LeadStart::Asked, false) => "Started Cataly fresh, as asked.".into(),
                (LeadStart::RolledOver, true) => {
                    "Cataly 대화 기록이 커져 인계 메모와 함께 새 대화로 전환했습니다.".into()
                }
                (LeadStart::RolledOver, false) => {
                    "Started a new Cataly conversation with a handoff from the previous one.".into()
                }
                (LeadStart::Gone, _) => lost("대화 기록 파일이 없음", "its transcript is gone"),
                (LeadStart::Unverified, _) => lost(
                    "대화 기록이 재개 검사를 통과하지 못함",
                    "its transcript did not pass the resume check",
                ),
                (LeadStart::Ended, _) => lost(
                    "이전 세션이 이어갈 수 없는 상태로 끝남",
                    "the earlier session ended in a state that is not resumed",
                ),
                (LeadStart::NotRunning, _) => not_running(korean, resumed),
            })
        }
    };
    let n = resumed.lanes.max(resumed.lane_names.len());
    let names = resumed.lane_names.join(", ");
    let lanes = match (n, names.is_empty(), korean) {
        (0, _, _) => None,
        (n, true, true) => Some(format!("작업 세션 {n}개를 이어서 열었습니다.")),
        (n, false, true) => Some(format!("작업 세션 {n}개를 이어서 열었습니다: {names}.")),
        (1, true, false) => Some("Resumed 1 work session.".into()),
        (1, false, false) => Some(format!("Resumed 1 work session: {names}.")),
        (n, true, false) => Some(format!("Resumed {n} work sessions.")),
        (n, false, false) => Some(format!("Resumed {n} work sessions: {names}.")),
    };
    let list = |names: &[String]| names.join(", ");
    let recovering = match (resumed.lanes_recovering.len(), korean) {
        (0, _) => None,
        (n, true) => Some(format!(
            "작업 세션 {n}개를 복구하는 중입니다(작업과 worktree는 보존됨): {}.",
            list(&resumed.lanes_recovering)
        )),
        (n, false) => Some(format!(
            "Recovering {n} work session(s), work and worktrees kept: {}.",
            list(&resumed.lanes_recovering)
        )),
    };
    let held = match (resumed.lanes_held.len(), korean) {
        (0, _) => None,
        (n, true) => Some(format!(
            "작업 세션 {n}개가 보류되었습니다(작업과 worktree는 보존됨): {}. `cataly status work`로 확인하세요.",
            list(&resumed.lanes_held)
        )),
        (n, false) => Some(format!(
            "{n} work session(s) held, work and worktrees kept: {}; see `cataly status work`.",
            list(&resumed.lanes_held)
        )),
    };
    lead.into_iter()
        .chain(lanes)
        .chain(recovering)
        .chain(held)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lead is not running: still recovering (not final), held for the owner, asleep (a normal
/// state), or why, when the hub knows.
fn not_running(korean: bool, resumed: &Resumed) -> String {
    if resumed.lead_recovering {
        return if korean {
            "Cataly는 이전 대화를 복구하는 중입니다(대화와 작업은 보존됨).".into()
        } else {
            "Cataly is still recovering its earlier conversation, which is kept with its work."
                .into()
        };
    }
    if let Some(since) = resumed.lead_asleep_ms {
        let since = super::instant_text(since);
        return if korean {
            format!("Cataly는 쉬는 중입니다({since}부터). 필요할 때 같은 대화로 깨어납니다.")
        } else {
            format!(
                "Cataly is asleep (since {since}) and wakes on the same conversation when it is needed."
            )
        };
    }
    if resumed.lead_held {
        // The raw reason stays in `chat status --json`; the owner reads what happened in plain words.
        let cause =
            crate::host::lead::notice::Cause::of(resumed.lead_reason.as_deref().unwrap_or("-"));
        let (what, todo) = cause.text(if korean {
            Language::Korean
        } else {
            Language::English
        });
        return if korean {
            format!(
                "Cataly가 보류되었습니다. {what} 대화와 작업은 보존되어 있습니다. {todo} 업데이트만으로는 보류가 풀리지 않습니다."
            )
        } else {
            format!(
                "Cataly is held. {what} Its conversation and work are kept. {todo} An update does not lift the hold by itself."
            )
        };
    }
    match (&resumed.lead_reason, korean) {
        (Some(reason), true) => format!("Cataly는 실행 중이 아닙니다: {reason}."),
        (Some(reason), false) => format!("Cataly is not running: {reason}."),
        (None, true) => "Cataly는 실행 중이 아닙니다.".into(),
        (None, false) => "Cataly is not running.".into(),
    }
}

/// The notice for `latest`, once per version, never for a silenced one or an older one (IR req. 37).
fn notice(
    memory: &mut Memory,
    latest: &Release,
    silenced: Option<&Version>,
    config: &Config,
) -> Option<NewEvent> {
    let installed = Version::parse(release::VERSION)?;
    let version = &latest.version;
    if !version.stable() || *version <= installed || silenced == Some(version) {
        return None;
    }
    let template = config
        .update
        .template(config.hub.language)
        .map_err(|e| log::warn("update notice template", &[("error", &e)]))
        .ok()?;
    if !memory.transition(SUBJECT, "announced", &version.to_string()) {
        return None;
    }
    let emit = Emit::new(
        EventKind::UpdateAvailable,
        Severity::Attention,
        false,
        "hub",
    )
    .with("current", installed)
    .with("latest", version)
    .with(
        "url",
        format!(
            "https://github.com/{}/releases/tag/{}",
            release::REPOSITORY,
            latest.tag
        ),
    );
    Some(post(emit, &template, config))
}

/// The event in `template`'s wording, to `[update] destinations`, else the owner's home room.
fn post(emit: Emit, template: &Template, config: &Config) -> NewEvent {
    event::owner_post(
        emit,
        template,
        config.update.destinations.clone(),
        config,
        now_ms(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Destination, HOME_DESTINATION};
    use crate::relay::discord::ChannelRef;

    /// The first message with the sessions as the hub reported them.
    fn updated(previous: &str, resumed: Option<Resumed>, config: &Config) -> Option<NewEvent> {
        super::updated(
            previous,
            &resumed_text(config.hub.language, resumed),
            config,
        )
    }

    fn release(tag: &str) -> Release {
        Release {
            tag: tag.into(),
            version: Version::parse(tag).unwrap(),
            assets: Vec::new(),
        }
    }

    const DISCORD: &str =
        "[discord]\nowner = \"100000000000000001\"\nchannels = [\"100000000000000010\"]\n";

    #[test]
    fn announces_once_and_never_a_silenced_version() {
        let config = config::parse("").unwrap();
        let mut memory = Memory::new(JOB, false, Vec::new());
        let mut n = |t: &str, s: Option<&str>| {
            let s = s.map(|s| Version::parse(s).unwrap());
            notice(&mut memory, &release(t), s.as_ref(), &config)
        };
        assert!(n("v0.0.1", None).is_none(), "older");
        assert!(n("v99.0.0-rc.1", None).is_none(), "prerelease");
        assert!(n("v99.0.0", Some("99.0.0")).is_none(), "silenced");
        let first = n("v99.0.0", None).unwrap();
        assert!(first.destinations.is_empty(), "no relay, log only");
        assert!(n("v99.0.0", None).is_none(), "once");
        assert!(n("v99.1.0", None).is_some());
    }

    #[test]
    fn newer_release_goes_once_to_the_home_room_in_korean() {
        let config = config::parse(DISCORD).unwrap();
        let mut memory = Memory::new(JOB, false, Vec::new());
        let event = notice(&mut memory, &release("v99.0.0"), None, &config).unwrap();
        assert_eq!(event.destinations, [HOME_DESTINATION]);
        assert_eq!(
            config.destination(HOME_DESTINATION),
            Some(Destination::Discord {
                channel: ChannelRef::parse("100000000000000010").unwrap()
            })
        );
        assert_eq!(
            event.text,
            format!(
                "새로운 버전이 나왔습니다, 주인님! \"업데이트해\"라고 말씀해 주시면 바로 설치하겠습니다.\n\
                 {} -> 99.0.0 https://github.com/{}/releases/tag/v99.0.0",
                release::VERSION,
                release::REPOSITORY
            )
        );
        assert!(!event.urgent);
        assert!(notice(&mut memory, &release("v99.0.0"), None, &config).is_none());
    }

    #[test]
    fn template_language_and_destinations_override() {
        let text = format!(
            "{DISCORD}[destinations.phone]\nkind = \"command\"\nargv = [\"true\"]\n\
             [update]\ntemplate = \"new {{latest}} (was {{current}}): {{url}}\"\n\
             destinations = [\"phone\", \"log\"]\n"
        );
        let config = config::parse(&text).unwrap();
        let mut memory = Memory::new(JOB, false, Vec::new());
        let event = notice(&mut memory, &release("v99.0.0"), None, &config).unwrap();
        assert_eq!(event.destinations, ["phone"]);
        assert!(
            event
                .text
                .starts_with(&format!("new 99.0.0 (was {}): https://", release::VERSION)),
            "{}",
            event.text
        );
        let config = config::parse("[hub]\nlanguage = \"en\"\n").unwrap();
        let event = notice(&mut memory, &release("v99.2.0"), None, &config).unwrap();
        assert!(
            event.text.starts_with(
                "A new version is out, Master. Say \"update\" and I will install it.\n"
            )
        );
        for bad in [
            "[update]\ntemplate = \"{version}\"\n",
            "[hub]\nlanguage = \"fr\"\n",
            "[update]\nlanguage = \"en\"\n",
            "[update]\ndestinations = [\"nowhere\"]\n",
        ] {
            assert!(config::parse(bad).is_err(), "{bad}");
        }
    }

    /// The message after a version change: once, in the owner's language, never on a restart of
    /// the same version, naming the sessions resumed; a rollback has its own wording;
    /// `updated_template` replaces the update's.
    #[test]
    fn updated_and_rolled_back_once_per_change() {
        let (older, newer, v) = ("0.0.1", "999.0.0", release::VERSION);
        let mut memory = Memory::new(JOB, false, Vec::new());
        assert_eq!(changed(&mut memory, None), None, "first run");
        assert_eq!(changed(&mut memory, None), None, "same version");
        let mut memory = Memory::new(
            JOB,
            false,
            vec![(HUB.into(), "version".into(), older.into())],
        );
        assert_eq!(changed(&mut memory, None).as_deref(), Some(older));
        assert_eq!(changed(&mut memory, None), None, "once");

        let config = config::parse(DISCORD).unwrap();
        let both = Some(Resumed {
            lead: true,
            lanes: 2,
            lead_start: Some(LeadStart::Resumed),
            lane_names: vec!["build".into(), "docs".into()],
            ..Resumed::default()
        });
        let event = updated(older, both.clone(), &config).unwrap();
        assert_eq!(event.kind, "update.done");
        assert_eq!(event.destinations, [HOME_DESTINATION]);
        assert_eq!(
            event.text,
            format!(
                "{v} 버전으로 업데이트했습니다. 주인님, 감사합니다!\n{older} -> {v}\n\
                 Cataly를 이어서 열었습니다. 작업 세션 2개를 이어서 열었습니다: build, docs."
            )
        );
        // The owner's 0.1.1 update: the lead started fresh, so the message says so and why.
        let fresh = Some(Resumed {
            lead: false,
            lanes: 0,
            lead_start: Some(LeadStart::Unverified),
            lane_names: Vec::new(),
            ..Resumed::default()
        });
        let event = updated(older, fresh, &config).unwrap();
        assert!(
            event.text.ends_with(
                "\nCataly는 이전 대화를 이어가지 못해 새로 시작했습니다(대화 기록이 재개 검사를 통과하지 못함)."
            ),
            "{}",
            event.text
        );
        assert!(!event.text.contains("이어서 열었습니다"), "{}", event.text);
        let event = updated(newer, None, &config).unwrap();
        assert_eq!(event.kind, "update.rolled_back");
        assert_eq!(
            event.text,
            format!("{v} 버전으로 되돌렸습니다.\n{newer} -> {v}")
        );

        let english = config::parse(&format!("{DISCORD}[hub]\nlanguage = \"en\"\n")).unwrap();
        let lead = Some(Resumed {
            lead: true,
            lanes: 1,
            lead_start: Some(LeadStart::Resumed),
            lane_names: vec!["build".into()],
            ..Resumed::default()
        });
        let event = updated(older, lead, &english).unwrap();
        assert_eq!(
            event.text,
            format!(
                "Updated to {v}. Thank you, Master!\n{older} -> {v}\nResumed Cataly. Resumed 1 work session: build."
            )
        );
        assert_eq!(
            resumed_text(
                Language::English,
                Some(Resumed {
                    lead: false,
                    lanes: 0,
                    lead_start: Some(LeadStart::Gone),
                    lane_names: Vec::new(),
                    ..Resumed::default()
                })
            ),
            "Cataly could not continue its earlier conversation and started fresh (its transcript is gone)."
        );
        // A 0.1.1 hub reports only that the lead runs: never claimed as resumed.
        let old_hub = Some(Resumed {
            lead: true,
            lanes: 2,
            lead_start: None,
            lane_names: Vec::new(),
            ..Resumed::default()
        });
        assert_eq!(
            resumed_text(Language::Korean, old_hub),
            "Cataly가 실행 중입니다. 작업 세션 2개를 이어서 열었습니다."
        );
        let event = updated(newer, None, &english).unwrap();
        assert!(event.text.starts_with("Rolled back to "), "{}", event.text);
        let own = config::parse(&format!(
            "{DISCORD}[update]\nupdated_template = \"now {{latest}} (was {{previous}})\"\n"
        ))
        .unwrap();
        let event = updated(older, both, &own).unwrap();
        assert_eq!(event.text, format!("now {v} (was {older})"));
        assert!(config::parse("[update]\nupdated_template = \"{url}\"\n").is_err());
    }

    /// A lead that is not running is said with its reason, and the message never claims the lead
    /// resumed.
    #[test]
    fn the_update_message_says_why_the_lead_is_not_running() {
        let older = "0.0.1";
        let config = config::parse(DISCORD).unwrap();
        let stopped = Some(Resumed {
            lanes: 1,
            lead_start: Some(LeadStart::NotRunning),
            lane_names: vec!["build".into()],
            lead_reason: Some("the session cap of 1 is reached".into()),
            ..Resumed::default()
        });
        let event = updated(older, stopped, &config).unwrap();
        assert_eq!(event.kind, "update.done");
        assert!(
            event.text.ends_with(
                "\nCataly는 실행 중이 아닙니다: the session cap of 1 is reached. \
                 작업 세션 1개를 이어서 열었습니다: build."
            ),
            "{}",
            event.text
        );
        assert!(!event.text.contains("Cataly를 이어서"), "{}", event.text);
        let other = Some(Resumed {
            lead_start: Some(LeadStart::NotRunning),
            lead_reason: Some("the OMP executable was not found".into()),
            ..Resumed::default()
        });
        assert_eq!(
            resumed_text(Language::English, other),
            "Cataly is not running: the OMP executable was not found."
        );
        let asleep = Some(Resumed {
            lead_start: Some(LeadStart::NotRunning),
            lead_reason: Some("it is asleep and wakes when it is needed".into()),
            lead_asleep_ms: Some(1_800_000_000_000),
            ..Resumed::default()
        });
        assert_eq!(
            resumed_text(Language::Korean, asleep.clone()),
            "Cataly는 쉬는 중입니다(2027-01-15T08:00:00Z부터). 필요할 때 같은 대화로 깨어납니다."
        );
        assert_eq!(
            resumed_text(Language::English, asleep),
            "Cataly is asleep (since 2027-01-15T08:00:00Z) and wakes on the same conversation \
             when it is needed."
        );
    }

    /// With the check off, no request reaches the release API.
    #[tokio::test]
    async fn switched_off_makes_no_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = format!(
            "{DISCORD}[update]\ncheck = false\nfirst_after = \"1s\"\napi_base = \"http://127.0.0.1:{port}\"\n"
        );
        let (ctx, _stop, _dir) = crate::jobs::tests::ctx_with(&cfg, "update-off");
        let jobs = Jobs { ctx };
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(jobs, None, Arc::new(|| None), stop_rx));
        let accepted = tokio::time::timeout(Duration::from_millis(2500), listener.accept()).await;
        assert!(accepted.is_err(), "a request was made");
        stop_tx.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    /// An update can finish only after its replacement hub answers. Even without a version
    /// change or release checks, that hub tells the owner the failure once, across restarts.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_hubs_update_failure_is_posted_once_on_the_next_run() {
        use std::io::Write as _;
        for (outcome, late) in [
            ("switched back", false),
            ("needs attention", false),
            ("되돌림", true),
            ("확인 필요", true),
        ] {
            let (ctx, _stop, _dir) = crate::jobs::tests::ctx_with(
                &format!(
                    "{DISCORD}[destinations.phone]\nkind = \"command\"\nargv = [\"true\"]\n\
                         [update]\ncheck = false\ndestinations = [\"phone\"]\n"
                ),
                "update-outcome",
            );
            let log = &ctx.update_log;
            let message = "discord:600000000000000001/800000000000000004";
            let header =
                format!("update started on the owner's message {message}: update cataly\n");
            let ending =
                format!("cataly: {outcome}: the replacement did not start; check the service\n");
            std::fs::write(log, format!("{header}{}\n", "진행".repeat(20_000))).unwrap();
            let mut writer = std::fs::OpenOptions::new().append(true).open(log).unwrap();
            let mut appended = !late;
            if appended {
                writer.write_all(ending.as_bytes()).unwrap();
            }
            for _ in 0..2 {
                let (tx, rx) = watch::channel(false);
                let task = tokio::spawn(run(
                    Jobs {
                        ctx: Arc::clone(&ctx),
                    },
                    None,
                    Arc::new(|| Some(Resumed::default())),
                    rx,
                ));
                for _ in 0..100 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let rows = ctx.store.read(|r| r.memory(JOB, false)).await.unwrap();
                    if !appended && rows.iter().any(|m| m.1 == "version") {
                        // As restart_switch does: the old updater finishes after the new hub
                        // has started. A once-at-start log read would miss this ending.
                        writer.write_all(ending.as_bytes()).unwrap();
                        appended = true;
                    }
                    if rows.iter().any(|m| m.1 == "outcome") {
                        break;
                    }
                }
                tx.send(true).unwrap();
                task.await.unwrap().unwrap();
            }
            let events = ctx.store.read(|r| r.events_after(0, 100)).await.unwrap();
            let failures: Vec<_> = events.iter().filter(|e| e.kind == "owner.op").collect();
            assert_eq!(failures.len(), 1, "{outcome}: {events:?}");
            let event = failures[0];
            assert!(event.text.contains(message), "{}", event.text);
            assert!(
                event
                    .text
                    .contains(&format!("{outcome}: the replacement did not start")),
                "{}",
                event.text
            );
            let id = event.id;
            let deliveries = ctx.store.read(move |r| r.deliveries(id)).await.unwrap();
            assert_eq!(deliveries, [("phone".into(), "waiting".into(), None)]);
        }
    }

    /// After an update the lead is still recovering at the one-minute mark: the first message
    /// says so and that the result follows, never a final word; once it settles (here held) a
    /// second message gives the final result, with what is kept and how to go on.
    #[tokio::test(start_paused = true)]
    async fn an_update_says_recovering_and_then_the_final_result() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (ctx, _stop, _dir) = crate::jobs::tests::ctx_with(
            &format!("{DISCORD}[update]\ncheck = false\n"),
            "update-recovering",
        );
        ctx.store
            .apply(Apply {
                memory: vec![crate::store::MemoryWrite {
                    job: JOB.into(),
                    subject: HUB.into(),
                    condition: "version".into(),
                    dry: false,
                    value: Some("0.0.1".into()),
                }],
                ..Apply::default()
            })
            .await
            .unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&polls);
        // Recovering for 200 polls of 500 ms, past the one-minute wait; then held.
        let view: ResumedView = Arc::new(move || {
            let held = seen.fetch_add(1, Ordering::SeqCst) >= 200;
            Some(Resumed {
                lead_start: Some(LeadStart::NotRunning),
                lead_reason: Some(if held {
                    "startup Ready Rejected: bad protocol".into()
                } else {
                    "it is still recovering".into()
                }),
                lead_recovering: !held,
                lead_held: held,
                ..Resumed::default()
            })
        });
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Jobs {
                ctx: Arc::clone(&ctx),
            },
            None,
            view,
            stop_rx,
        ));
        let mut events = Vec::new();
        for _ in 0..2000 {
            events = ctx.store.read(|r| r.events_after(0, 100)).await.unwrap();
            if events.iter().any(|e| e.kind == "update.sessions") {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        stop_tx.send(true).unwrap();
        task.await.unwrap().unwrap();
        let done = events.iter().find(|e| e.kind == "update.done").unwrap();
        assert!(
            done.text.contains("복구하는 중") && done.text.contains("최종 결과는 확정되면"),
            "{}",
            done.text
        );
        assert!(!done.text.contains("보류"), "{}", done.text);
        let last = events
            .iter()
            .find(|e| e.kind == "update.sessions")
            .unwrap_or_else(|| panic!("no final result: {events:?}"));
        assert!(done.id < last.id);
        for part in [
            "세션 복구 결과",
            "보류",
            "Cataly를 시작했지만 준비되기 전에 멈췄어요.",
            "보존",
            "`cataly chat start`",
            "업데이트만으로는",
        ] {
            assert!(last.text.contains(part), "{part}: {}", last.text);
        }
        assert!(!last.text.contains("확정되면 따로"), "{}", last.text);
        assert!(!last.text.contains("대기 시간 안에"), "{}", last.text);
        assert!(
            !last.text.contains("Rejected"),
            "no raw reason: {}",
            last.text
        );
        assert!(polls.load(Ordering::SeqCst) > 200);
    }

    #[tokio::test(start_paused = true)]
    async fn rollback_recovery_timeout_reports_status_without_promising_another_result() {
        for (language, promise, timeout, heading, recovering, unknown) in [
            (
                "en",
                "The final result follows when it is known.",
                "Recovery could not be confirmed within the wait.",
                format!("Session recovery after switching to {}:", release::VERSION),
                "Cataly is still recovering",
                "The sessions are still coming back",
            ),
            (
                "ko",
                "최종 결과는 확정되면 따로 알려드립니다.",
                "대기 시간 안에 복구 완료를 확인하지 못했습니다.",
                format!("{} 버전으로 전환한 후 세션 복구 결과:", release::VERSION),
                "Cataly는 이전 대화를 복구하는 중입니다",
                "세션을 아직 되살리는 중입니다",
            ),
        ] {
            for known in [false, true] {
                let (ctx, _stop, _dir) = crate::jobs::tests::ctx_with(
                    &format!(
                        "{DISCORD}[hub]\nlanguage = \"{language}\"\n[update]\ncheck = false\n"
                    ),
                    "rollback-recovery-timeout",
                );
                ctx.store
                    .apply(Apply {
                        memory: vec![crate::store::MemoryWrite {
                            job: JOB.into(),
                            subject: HUB.into(),
                            condition: "version".into(),
                            dry: false,
                            value: Some("999.0.0".into()),
                        }],
                        ..Apply::default()
                    })
                    .await
                    .unwrap();

                let view: ResumedView = Arc::new(move || {
                    known.then(|| Resumed {
                        lead_start: Some(LeadStart::NotRunning),
                        lead_recovering: true,
                        ..Resumed::default()
                    })
                });
                let (stop_tx, stop_rx) = watch::channel(false);
                let task = tokio::spawn(run(
                    Jobs {
                        ctx: Arc::clone(&ctx),
                    },
                    None,
                    view,
                    stop_rx,
                ));
                // The paused clock jumps ahead while the job waits on the store's real I/O, so a
                // count of virtual sleeps can run out before a slow disk finishes one write. Bound
                // the wait in real time instead.
                let give_up = std::time::Instant::now() + Duration::from_secs(30);
                let events = loop {
                    let events = ctx.store.read(|r| r.events_after(0, 100)).await.unwrap();
                    if events.iter().any(|e| e.kind == "update.sessions")
                        || std::time::Instant::now() >= give_up
                    {
                        break events;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                };
                stop_tx.send(true).unwrap();
                task.await.unwrap().unwrap();

                let first = events
                    .iter()
                    .find(|e| e.kind == "update.rolled_back")
                    .unwrap();
                let last = events
                    .iter()
                    .find(|e| e.kind == "update.sessions")
                    .unwrap_or_else(|| panic!("no terminal result: {events:?}"));
                let detail = if known { recovering } else { unknown };
                assert!(first.id < last.id);
                assert!(first.text.contains(promise), "{}", first.text);
                assert!(first.text.contains(detail), "{}", first.text);
                assert!(last.text.starts_with(&heading), "{}", last.text);
                assert!(last.text.contains(detail), "{}", last.text);
                assert!(last.text.contains(timeout), "{}", last.text);
                assert!(!last.text.contains(promise), "{}", last.text);
                assert!(last.text.contains("`cataly status chat`"), "{}", last.text);
                assert!(last.text.contains("`cataly status work`"), "{}", last.text);
            }
        }
    }

    #[test]
    fn update_summary_preserves_recovery_and_hold_guidance() {
        let english = |r: Resumed| resumed_text(Language::English, Some(r));
        let recovering = english(Resumed {
            lead_start: Some(LeadStart::NotRunning),
            lead_recovering: true,
            lanes_recovering: vec!["build".into()],
            ..Resumed::default()
        });
        assert_eq!(
            recovering,
            "Cataly is still recovering its earlier conversation, which is kept with its work. \
             Recovering 1 work session(s), work and worktrees kept: build. The final result follows when it is known."
        );
        let held = english(Resumed {
            lead_start: Some(LeadStart::NotRunning),
            lead_held: true,
            lead_reason: Some("recovery is held (300 s recovery episode has no startup and cleanup budget remaining); explicit owner retry required".into()),
            lanes_held: vec!["docs".into()],
            ..Resumed::default()
        });
        assert!(
            held.starts_with(
                "Cataly is held. Cataly tried to restart, but did not come up within the set time (5 minutes). \
                 Its conversation and work are kept. Run `cataly chat start` to try again."
            ),
            "{held}"
        );
        assert!(!held.contains("recovery is held"), "{held}");
        assert!(held.contains("An update does not lift the hold by itself."));
        assert!(held.ends_with(
            "1 work session(s) held, work and worktrees kept: docs; see `cataly status work`."
        ));
    }
}
