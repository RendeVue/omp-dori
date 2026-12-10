//! The hub-owned Superkit installation and launch policy. A session gets one fixed revision.

mod package;
mod release;

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;

use crate::config::Language;
use crate::jobs::Jobs;
use crate::log;
use crate::store::Store;
use crate::store::lead::{LeadDone, LeadWrite, SuperkitSource};

use super::tools::Role;

pub(crate) use package::Package;
pub(crate) use release::prepare_worker;

const CHECK_EVERY: Duration = Duration::from_mins(10);
const RETRY_WHEN_OFF: Duration = Duration::from_secs(5);

pub(crate) async fn enabled(store: &Store) -> Result<bool, String> {
    store
        .read(|r| r.meta("superkit.enabled"))
        .await
        .map(|value| value.is_none_or(|v| v == "on"))
        .map_err(|e| e.to_string())
}

pub(crate) async fn set(
    store: &Store,
    on: bool,
    source: SuperkitSource,
    sent_ms: i64,
    cited: bool,
    language: Language,
) -> Result<String, String> {
    let done = store
        .lead(LeadWrite::Superkit {
            source,
            sent_ms,
            enabled: on,
            cited,
        })
        .await
        .map_err(|e| e.to_string())?;
    match done {
        LeadDone::Done => Ok(setting_reply(language, on).into()),
        LeadDone::Refused(why) => Err(why),
        LeadDone::Count(_) => Err("the store did not confirm the Superkit setting".into()),
    }
}

pub(crate) fn setting_reply(language: Language, on: bool) -> &'static str {
    match (language, on) {
        (Language::English, true) => {
            "Managed Superkit is on. New or restarted sessions load it once it is installed. Running sessions are unchanged."
        }
        (Language::English, false) => {
            "Managed Superkit is off for new or restarted sessions. Running sessions and extensions you installed separately are unchanged."
        }
        (Language::Korean, true) => {
            "관리형 Superkit을 켰습니다. 설치가 끝나면 새로 시작하거나 다시 여는 세션에서 사용합니다. 실행 중인 세션은 그대로 둡니다."
        }
        (Language::Korean, false) => {
            "관리형 Superkit을 껐습니다. 새로 시작하거나 다시 여는 세션에 적용됩니다. 실행 중인 세션과 별도로 설치한 확장은 그대로 둡니다."
        }
    }
}

/// Look-only sessions retain their existing hosted policy without adding a workflow extension.
pub(crate) async fn selected(store: &Store, state: &Path, role: Role) -> Option<Package> {
    if role == Role::LookOnly {
        return None;
    }
    match enabled(store).await.and_then(|on| {
        if on {
            package::active(&state.join("superkit"))
        } else {
            Ok(None)
        }
    }) {
        Ok(active) => active.map(|(_, package)| package),
        Err(e) => {
            log::warn("managed Superkit unavailable for session", &[("error", &e)]);
            None
        }
    }
}

/// A cached revision must also load on the OMP executable a local session will use.
pub(crate) async fn selected_for_omp(
    store: &Store,
    state: &Path,
    role: Role,
    omp: &Path,
    deadline: tokio::time::Instant,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Option<Package>, crate::host::StartError> {
    use crate::host::{
        StartError,
        startup::{Cleanup, StartupOutcome, StartupStage},
    };

    let failed = |outcome, detail: &str| StartError::Startup {
        stage: StartupStage::Spawn,
        outcome,
        cleanup: Cleanup::NotSpawned,
        detail: detail.into(),
    };
    let prepare = async {
        let package = selected(store, state, role).await?;
        if let Err(e) = package::prove_cached(&state.join("superkit"), &package, omp, None).await {
            log::warn("starting OMP without managed Superkit", &[("error", &e)]);
            return None;
        }
        Some(package)
    };
    tokio::select! {
        biased;
        () = crate::host::startup::cancelled(cancel) => Err(failed(StartupOutcome::Cancelled, "startup cancelled before spawn")),
        result = tokio::time::timeout_at(deadline, prepare) =>
            result.map_err(|_| failed(StartupOutcome::Timeout, "the startup deadline passed before spawn")),
    }
}

/// A supervised gateway task, independent of the Cataly binary's own release check.
pub(crate) async fn run(
    jobs: Jobs,
    state: PathBuf,
    mut stop: watch::Receiver<bool>,
    checked: watch::Sender<bool>,
) -> Result<(), String> {
    let root = state.join("superkit");
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let settings = jobs.ctx().config.borrow().clone();
        let allowed = settings.sessions.superkit_auto_update && enabled(&jobs.ctx().store).await?;
        let omp = allowed
            .then(|| super::resolve(&settings.omp.path))
            .flatten();
        let delay = if let Some(omp) = omp {
            let update = release::update(&root, &omp);
            let result = tokio::select! {
                result = update => result,
                _ = stop.changed() => return Ok(()),
            };
            match result {
                Ok(Some(tag)) => log::info("managed Superkit installed", &[("version", &tag)]),
                Ok(None) => {}
                Err(error) => log::warn("managed Superkit update failed", &[("error", &error)]),
            }
            CHECK_EVERY
        } else {
            RETRY_WHEN_OFF
        };
        checked.send_if_modified(|first| {
            let changed = !*first;
            *first = true;
            changed
        });
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = stop.changed() => return Ok(()),
        }
    }
}
