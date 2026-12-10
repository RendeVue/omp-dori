//! Worker-offline queued launches. Their keys stay reserved, and they start as soon as the worker
//! answers (docs/design/workers.md 2.6). Legacy predecessor launches remain cancellable but never
//! run with their removed dependency checks silently bypassed.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::docs::{self, QUEUED};
use super::record::{self, OpenInput};
use super::workspace::{RESERVATION, Reservation};
use super::{Lanes, Opening, remote, s};
use crate::host::Runtime;
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::params as p;
use crate::store::lanes::LaneWrite;
use crate::sys::now_ms;

const STARTING: &str = "starting";
const STARTED: &str = "started";
const PENDING: &str = "pending";
/// Open inputs that are gone; a launch queued before their removal drops them when it starts.
const REMOVED_INPUTS: [&str; 2] = ["ceilings", "priority"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Queued {
    pub(crate) key: String,
    /// The open's inputs with the request inline under its legacy key and any checkout directory
    /// canonical.
    pub(crate) input: Value,
    /// Empty-workspace identity before a brief file becomes inline text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) workspace_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) request_id: Option<String>,
    /// Written empty for rollback; a pre-upgrade dependency launch stays held until cancelled.
    pub(crate) after: Vec<String>,
    /// No longer used; written for one version so 0.2.10 still reads the entry after a rollback.
    pub(crate) priority: u8,
    pub(crate) created_ms: i64,
    pub(crate) expires_ms: i64,
    pub(crate) state: String,
    /// What the lead was last told: `ready`, `held: ...` or `expired`.
    pub(crate) told: Option<String>,
    pub(crate) note: Option<String>,
    /// The kickoff line for its thread, posted when it starts (a lane queued for its worker).
    #[serde(default)]
    pub(crate) kickoff: Option<String>,
    /// Reauthenticated at start; old readers ignore this and still parse the ordinary input.
    #[serde(default)]
    pub(crate) owner_message: Option<String>,
}

impl Queued {
    /// The worker the launch waits for, when it names one.
    fn worker(&self) -> Option<&str> {
        p::WORKER.text(&self.input)
    }
}

impl Queued {
    pub(crate) fn reserves(&self) -> bool {
        self.state != STARTED
    }

    fn may_start(&self) -> bool {
        self.state == PENDING || (self.state == STARTING && self.workspace_digest.is_some())
    }
}

impl<R: Runtime> Lanes<R> {
    /// Stores an open whose worker cannot be reached.
    pub(super) async fn queue(
        &self,
        open: &OpenInput,
        valid: &record::Validated,
        mut input: Value,
        thread_from: Option<&str>,
        kickoff: Option<&str>,
        digest: &str,
    ) -> Result<Value, String> {
        let key = &valid.key;
        if self.row(key).await?.is_some() {
            return Err(format!("the key {key} is already used by a work session"));
        }
        if docs::get::<Queued>(&self.env.store, QUEUED, key)
            .await?
            .is_some_and(|(q, _)| q.reserves())
        {
            return Err(format!("the key {key} is already queued"));
        }
        let hours = open
            .expires_hours
            .unwrap_or_else(|| self.cfg().coord.planner.queue_expiry.as_secs_f64() / 3600.0);
        if !hours.is_finite() || hours <= 0.0 {
            return Err("expires_hours must be a positive number".into());
        }
        let reserved = self.workspace_reservation(valid, digest).await?;
        if open.workspace.is_some() {
            self.preflight_empty_owner(valid).await?;
            self.remember_open_id(open.request_id.as_deref(), digest, key)
                .await?;
        }
        if let Some(source) = thread_from {
            self.reserve_workspace(valid, digest, reserved).await?;
            let thread = self.thread_for(key, &valid.title, source).await?;
            p::THREAD.set(&mut input, json!(thread));
        }
        if let Some(m) = input.as_object_mut() {
            for param in [p::REQUEST, p::REQUEST_FILE, p::REQUEST_ID, p::EXPIRES_HOURS] {
                m.remove(param.name());
            }
            // Ordinary launches remain readable by the previous release. Keep `workflow` inside
            // the strictly parsed input: older readers must refuse it, not start its brief alone.
            m.insert(record::LEGACY_REQUEST.to_string(), json!(valid.brief));
            if let Some(checkout) = &valid.checkout {
                m.insert(
                    p::CWD.name().to_string(),
                    json!(checkout.cwd.display().to_string()),
                );
            }
            if let Some(worker) = &valid.worker {
                m.insert(p::WORKER.name().into(), json!(worker));
            }
        }
        let now = now_ms();
        #[allow(clippy::cast_possible_truncation)]
        let q = Queued {
            key: key.clone(),
            input,
            workspace_digest: open.workspace.map(|_| digest.to_string()),
            request_id: open.workspace.and(open.request_id.clone()),
            after: Vec::new(),
            priority: record::default_priority(),
            created_ms: now,
            expires_ms: now + (hours * 3_600_000.0) as i64,
            state: PENDING.into(),
            told: None,
            note: None,
            kickoff: kickoff.map(str::to_string),
            owner_message: valid.owner_word.as_ref().map(crate::hub::owner::Word::tag),
        };
        // A started entry of an earlier lane under this key is replaced.
        docs::put(&self.env.store, QUEUED, key, &q, None).await?;
        self.nudge.notify_one();
        Ok(json!({ "key": key, "outcome": "queued" }))
    }

    /// A fresh worker launch is ready once its worker answers; old dependency launches stay held,
    /// and so does a launch this version would refuse to open (a 0.2.10 entry with a `pr_policy`
    /// check), as `refused` with the reason.
    async fn readiness(&self, q: &Queued, now: i64, admitted: bool) -> Result<(), String> {
        if !admitted && now >= q.expires_ms {
            return Err("expired".into());
        }
        if !q.after.is_empty() {
            return Err(
                "predecessor launches were removed; cancel this entry and open it when ready"
                    .into(),
            );
        }
        self.queued_open(q)
            .map_err(|e| format!("refused: {e}; cancel this entry and queue it again"))?;
        let worker = q
            .worker()
            .ok_or("this legacy queued launch has no worker; cancel it")?;
        if q.workspace_digest.is_some() {
            self.empty_worker(worker).await.map(drop)
        } else {
            self.worker_up(worker).await.map(drop)
        }
    }

    /// The launch the entry opens, parsed and checked as a fresh open is.
    fn queued_open(&self, q: &Queued) -> Result<(OpenInput, record::Validated), String> {
        let mut input = q.input.clone();
        if let Some(m) = input.as_object_mut() {
            for name in REMOVED_INPUTS {
                m.remove(name);
            }
        }
        p::REQUEST.rename_alias(&mut input, record::LEGACY_REQUEST)?;
        let open: OpenInput =
            p::parse::<OpenInput>(&input).map_err(|e| format!("queued input: {e}"))?;
        let valid = record::validate(&open, &self.cfg().lanes)?;
        Ok((open, valid))
    }

    /// Tells the lead when a pending launch became ready, held or expired, once per change (LANE
    /// req. 25), and starts a launch that waited only for its worker once that worker answers.
    /// Runs with oversight.
    pub(super) async fn queue_sweep(self: &Arc<Self>) {
        let Ok((all, _)) = docs::all::<Queued>(&self.env.store, QUEUED).await else {
            return;
        };
        let now = now_ms();
        for (mut q, version) in all {
            if !q.may_start()
                || (q.state == STARTING && !matches!(self.row(&q.key).await, Ok(None)))
            {
                continue;
            }
            let state = match self.readiness(&q, now, false).await {
                Ok(()) => "ready".to_string(),
                Err(e) if e == "expired" || e.starts_with("refused") => e,
                Err(e) => format!("held: {e}"),
            };
            if state == "ready"
                && !self
                    .starts
                    .stopping
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                let detail = match self.start_queued(&q.key).await {
                    Ok(v) => format!(
                        "started on {}: {}",
                        q.worker().unwrap_or_default(),
                        s(&v, "outcome").unwrap_or_default()
                    ),
                    Err(e) => format!("did not start: {e}"),
                };
                self.emit(
                    Emit::new(EventKind::LaneQueued, Severity::Info, true, &q.key)
                        .with("lane", &q.key)
                        .with("detail", detail),
                );
                continue;
            }
            // A refused launch never becomes ready by itself: the lead hears it once, to act.
            let changed = match (&q.told, state.as_str()) {
                (None, s) => s == "ready" || s == "expired" || s.starts_with("refused"),
                (Some(t), s) => t != s && !(t.starts_with("held") && s.starts_with("held")),
            };
            if !changed {
                continue;
            }
            q.told = Some(state.clone());
            if docs::put(&self.env.store, QUEUED, &q.key, &q, Some(version))
                .await
                .is_err()
            {
                continue;
            }
            let detail = match state.as_str() {
                "ready" => "is ready; use work.start to start it manually".into(),
                "expired" => "expired; it can only be cancelled".into(),
                held => format!("is {held}"),
            };
            self.emit(
                Emit::new(
                    EventKind::LaneQueued,
                    Severity::Info,
                    state == "ready" || state.starts_with("refused"),
                    &q.key,
                )
                .with("lane", &q.key)
                .with("detail", detail),
            );
        }
    }

    /// Starts a queued launch for the lead or the owner after the re-checks (LANE req. 26).
    pub(super) async fn start_queued(self: &Arc<Self>, key: &str) -> Result<Value, String> {
        let _opening = Opening::enter(&self.opening, key)?;
        let (mut q, version) = docs::get::<Queued>(&self.env.store, QUEUED, key)
            .await?
            .ok_or_else(|| format!("no queued launch {key}"))?;
        // A hub that stopped before saving the lane could not have spawned its writer. Reuse
        // only that empty workspace reservation; a saved lane owns its recovery from here on.
        let prior = if q.state == STARTING {
            self.open_row(key).await?
        } else {
            None
        };
        if !q.may_start()
            || prior
                .as_ref()
                .is_some_and(|(rec, _)| !rec.retryable_empty_open())
        {
            return Err(format!(
                "queued launch {key} is {}; it is never retried automatically",
                q.state
            ));
        }
        let now = now_ms();
        self.readiness(&q, now, prior.is_some())
            .await
            .map_err(|e| format!("not ready: {e}"))?;
        let (open, mut valid) = self.queued_open(&q)?;
        remote::placement(&self.cfg(), &valid)?;
        if prior.is_none()
            && let Some(message) = &q.owner_message
        {
            valid.owner_word =
                Some(crate::hub::owner::word(&self.env.store, &json!({"message": message})).await?);
        }
        let digest = match open.workspace {
            Some(_) => q
                .workspace_digest
                .clone()
                .ok_or("queued workspace has no request digest")?,
            None => record::open_digest(&open, &valid, None, None, None),
        };
        q.state = STARTING.into();
        let version = docs::put(&self.env.store, QUEUED, key, &q, Some(version)).await?;
        let outcome = self
            .open_one(valid, q.request_id.clone(), digest, None, q.kickoff.clone())
            .await
            .map(|(outcome, _)| outcome);
        match &outcome {
            // The kickoff may have reached the agent: left for inspection, never retried.
            Ok(o) if o.starts_with("unconfirmed") => q.note = Some(o.clone()),
            Ok(_) => q.state = STARTED.into(),
            // A retained lane owns its allocation and must be inspected, not opened again.
            Err(e) => {
                q.state = if self.row(key).await?.is_some() {
                    STARTING
                } else {
                    PENDING
                }
                .into();
                q.note = Some(e.clone());
            }
        }
        docs::put(&self.env.store, QUEUED, key, &q, Some(version)).await?;
        outcome.map(|o| json!({ "key": key, "outcome": o }))
    }

    /// Cancels a queued launch; refused once a lane record exists (LANE req. 27).
    pub(super) async fn cancel_queued(&self, key: &str) -> Result<String, String> {
        let _opening = Opening::enter(&self.opening, key)?;
        if self.row(key).await?.is_some() {
            return Err(format!("work session {key} exists; close it instead"));
        }
        let (q, _) = docs::get::<Queued>(&self.env.store, QUEUED, key)
            .await?
            .ok_or_else(|| format!("no queued launch {key}"))?;
        let unallocated_workspace = if q.workspace_digest.is_some() {
            docs::get::<Reservation>(&self.env.store, RESERVATION, key)
                .await?
                .is_some_and(|(rec, _)| rec.root_id.is_none())
                .then(|| RESERVATION.to_string())
        } else {
            None
        };
        self.env
            .store
            .lanes(LaneWrite::CancelQueued {
                key: key.into(),
                kind: QUEUED.into(),
                unallocated_workspace,
                request_id: q.request_id,
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!("queued launch {key} cancelled"))
    }

    pub(super) async fn queued(&self, input: &Value) -> Result<Value, String> {
        let (all, damaged) = docs::all::<Queued>(&self.env.store, QUEUED).await?;
        let now = now_ms();
        let mut out = Vec::new();
        for (q, _) in all {
            if p::KEY.text(input).is_some_and(|k| k != q.key) {
                continue;
            }
            let admitted = q.state == STARTING
                && q.workspace_digest.is_some()
                && self
                    .open_row(&q.key)
                    .await?
                    .is_some_and(|(rec, _)| rec.retryable_empty_open());
            let ready = self.readiness(&q, now, admitted).await;
            out.push(json!({
                "key": q.key,
                "state": q.state,
                "after": q.after,
                "expires_ms": q.expires_ms,
                "ready": ready.is_ok(),
                "held": ready.err(),
                "note": q.note,
            }));
        }
        Ok(json!({ "queued": out, "damaged": damaged }))
    }
}
