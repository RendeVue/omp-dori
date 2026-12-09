//! Parsers for `omp usage --json` and `omp session lease --json` (DESIGN 3.3), the one
//! account-limits reader with its cache (WS req. 37-39, OJ req. 20), and the read of OMP's default
//! model (`omp config get modelRoles --json`) that setup offers for the lead.
//!
//! Verified against omp 19.1.1 (an isolated profile with no accounts, and an extension usage provider):
//! top level `generatedAt`, `reports`, `accountsWithoutUsage`, `disabledCredentials`, `capacity`;
//! per report `provider`, `fetchedAt`, `limits`; per limit `id`, `label`, `scope.provider`,
//! `amount.used`, `amount.limit`, `amount.unit`. Not verified: where a limit carries its reset time
//! and window length. Those are read from the candidate names below and treated as unknown when
//! absent; an unknown shape is "unavailable", never zero use. Per `disabledCredentials` entry, from
//! omp 19.1.1's own description of the list (no account here has one): `id`, `provider`, `type`,
//! `cause`, and when known `disabledAtMs`, `email`, `accountId`, `orgId`, `orgName`.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::sys::command::{KILL_GRACE, Output, Spec};
use crate::sys::now_ms;
use crate::worker::Place;

/// `omp usage --json`: 15 s, 1 MiB (DESIGN 9.4).
const USAGE_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum age of a cached account-limits answer, in milliseconds.
pub(crate) const CACHE_MS: i64 = 5 * 60 * 1_000;
/// Least time between periodic reads while the hub rests, in milliseconds.
const RESTING_MS: i64 = 15 * 60 * 1_000;
/// `omp session lease --json`: 10 s, 1 MiB.
const LEASE_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_CAP: u64 = 1024 * 1024;
/// `omp config get modelRoles --json`: 10 s.
const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);

/// One usage limit of one account.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Limit {
    /// Provider ID as OMP reports it.
    pub(crate) provider: String,
    /// 1-based ordinal of the account among this provider's reports; never the account's name.
    pub(crate) account: usize,
    /// The limit's own identity.
    pub(crate) id: String,
    pub(crate) label: String,
    /// Used share in per cent, when the amount allows computing it.
    pub(crate) used_percent: Option<f64>,
    /// Reset instant, epoch ms (unverified field names).
    pub(crate) reset_ms: Option<i64>,
    /// Window length in ms (unverified field names; falls back to the label, like "5h" or "7d").
    pub(crate) window_ms: Option<i64>,
    /// The limit counts money, not quota: Claude's extra usage (window `extra`) or a prepaid extra
    /// balance (unit `usd`). OMP lists it only while the account has paid extra usage enabled.
    pub(crate) paid: bool,
}

impl Limit {
    /// Stable identity: provider, account ordinal and limit ID (OJ req. 20).
    pub(crate) fn key(&self) -> String {
        format!("{}#{}/{}", self.provider, self.account, self.id)
    }
}

/// A parsed usage answer.
/// A login OMP dropped by itself and lists in `disabledCredentials`: an OAuth login whose refresh
/// failed or that the provider revoked, with no working login of the same account (omp 19.1.1
/// lists no other kind). It works again only after someone signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpiredLogin {
    /// Provider ID as OMP reports it.
    pub(crate) provider: String,
    /// OMP's number for the stored login; never the account's name.
    pub(crate) id: u64,
    /// When OMP dropped it, in milliseconds since the epoch, when it says.
    pub(crate) since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Usage {
    pub(crate) limits: Vec<Limit>,
    pub(crate) expired_logins: Vec<ExpiredLogin>,
}

impl Usage {
    /// Whether an account of `provider` reports paid extra usage. omp 19.1.1's Claude usage provider
    /// (read from its binary) lists `anthropic:extra`, `scope.windowId` `extra`, unit `usd`, exactly
    /// while extra usage is enabled on the account.
    pub(crate) fn extra_usage(&self, provider: &str) -> bool {
        self.limits.iter().any(|l| l.paid && l.provider == provider)
    }
}

fn instant_ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
        // Values below 10^11 are seconds (until the year 5138).
        #[allow(clippy::cast_possible_truncation)]
        let ms = if n < 1e11 { n * 1000.0 } else { n } as i64;
        return Some(ms);
    }
    v.as_str()
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(jiff::Timestamp::as_millisecond)
}

fn first<'a>(v: &'a Value, paths: &[&[&str]]) -> Option<&'a Value> {
    paths.iter().find_map(|path| {
        path.iter()
            .try_fold(v, |at, key| at.get(key))
            .filter(|found| !found.is_null())
    })
}

/// Window length from a label like `5h`, `7d`, `weekly` or `daily`.
fn label_window_ms(label: &str) -> Option<i64> {
    let l = label.trim().to_ascii_lowercase();
    match l.as_str() {
        "weekly" | "week" => return Some(7 * 86_400_000),
        "daily" | "day" => return Some(86_400_000),
        _ => {}
    }
    crate::config::parse_duration(&l)
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .filter(|ms| *ms > 0)
}

/// Parses `omp usage --json` output.
pub(crate) fn parse_usage(bytes: &[u8]) -> Result<Usage, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|_| "usage output is not JSON".to_string())?;
    let reports = root
        .get("reports")
        .and_then(Value::as_array)
        .ok_or("usage output has no reports list")?;
    let mut usage = Usage::default();
    let mut ordinals: Vec<(String, usize)> = Vec::new();
    for report in reports {
        let provider = report
            .get("provider")
            .and_then(Value::as_str)
            .ok_or("a usage report has no provider")?
            .to_string();
        let account = if let Some((_, n)) = ordinals.iter_mut().find(|(p, _)| *p == provider) {
            *n += 1;
            *n
        } else {
            ordinals.push((provider.clone(), 1));
            1
        };
        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .ok_or("a usage report has no limits list")?;
        for limit in limits {
            let label = limit
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let id = limit
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| (!label.is_empty()).then(|| label.clone()))
                .ok_or("a usage limit has neither id nor label")?;
            let used = first(limit, &[&["amount", "used"]]).and_then(Value::as_f64);
            let max = first(limit, &[&["amount", "limit"]]).and_then(Value::as_f64);
            let used_percent = match (used, max) {
                (Some(u), Some(m)) if m > 0.0 && u.is_finite() && m.is_finite() => {
                    Some(u / m * 100.0)
                }
                _ => first(limit, &[&["amount", "usedFraction"], &["usedFraction"]])
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite())
                    .map(|f| f * 100.0),
            };
            let reset_ms = first(
                limit,
                &[
                    &["resetsAt"],
                    &["resetAt"],
                    &["window", "resetsAt"],
                    &["window", "resetAt"],
                    &["amount", "resetsAt"],
                ],
            )
            .and_then(instant_ms);
            let window_ms = first(
                limit,
                &[&["window", "durationMs"], &["windowMs"], &["durationMs"]],
            )
            .and_then(Value::as_i64)
            .filter(|ms| *ms > 0)
            .or_else(|| label_window_ms(&label));
            usage.limits.push(Limit {
                provider: provider.clone(),
                account,
                id,
                label,
                used_percent,
                reset_ms,
                window_ms,
                paid: first(limit, &[&["scope", "windowId"]]).and_then(Value::as_str)
                    == Some("extra")
                    || first(limit, &[&["amount", "unit"]]).and_then(Value::as_str) == Some("usd"),
            });
        }
    }
    // An entry without a provider or number is not one this reader knows; the list is optional.
    let dropped = root.get("disabledCredentials").and_then(Value::as_array);
    for login in dropped.into_iter().flatten() {
        let provider = login.get("provider").and_then(Value::as_str);
        let id = login.get("id").and_then(Value::as_u64);
        if let (Some(provider), Some(id)) = (provider, id) {
            usage.expired_logins.push(ExpiredLogin {
                provider: provider.to_string(),
                id,
                since_ms: login.get("disabledAtMs").and_then(instant_ms),
            });
        }
    }
    Ok(usage)
}

/// `omp session lease --json` output: sessions a running OMP owns, and those it could not probe.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Lease {
    pub(crate) held: Vec<String>,
    pub(crate) unknown: Vec<String>,
}

/// Parses `{held, unknown}` (verified against omp 19.1.1).
pub(crate) fn parse_lease(bytes: &[u8]) -> Result<Lease, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|_| "lease output is not JSON".to_string())?;
    let list = |key: &str| -> Result<Vec<String>, String> {
        root.get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("lease output has no {key} list"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("lease {key} entry is not a string"))
            })
            .collect()
    };
    Ok(Lease {
        held: list("held")?,
        unknown: list("unknown")?,
    })
}

/// Runs one bounded OMP read command and returns its stdout.
async fn read_command(omp: &Path, words: &[&str], limit: Duration) -> Result<Vec<u8>, String> {
    read_command_on(omp, &Place::Local, None, words, limit).await
}

async fn read_command_on(
    omp: &Path,
    place: &Place,
    cwd: Option<&Path>,
    words: &[&str],
    limit: Duration,
) -> Result<Vec<u8>, String> {
    let mut argv = vec![omp.display().to_string()];
    argv.extend(words.iter().map(|a| (*a).to_string()));
    let env = match place {
        Place::Local => super::child_env(),
        Place::Worker(_) => Vec::new(),
    };
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let spec = Spec {
        argv: &argv,
        cwd,
        env: &env,
        timeout: limit,
        kill_grace: KILL_GRACE,
        output_cap: OUTPUT_CAP,
        output: Output::Capture,
    };
    let done = place.run(&spec).await?;
    if done.timed_out {
        return Err(format!("omp {} timed out", words.join(" ")));
    }
    if done.truncated || done.stdout_bytes > OUTPUT_CAP {
        return Err(format!("omp {} wrote more than 1 MiB", words.join(" ")));
    }
    if !done.success() {
        return Err(format!("omp {} failed ({:?})", words.join(" "), done.exit));
    }
    Ok(done.stdout)
}

/// `omp session lease --json -- <ids>`.
pub(crate) async fn lease(omp: &Path, ids: &[&str]) -> Result<Lease, String> {
    let mut args = vec!["session", "lease", "--json", "--"];
    args.extend_from_slice(ids);
    parse_lease(&read_command(omp, &args, LEASE_TIMEOUT).await?)
}

/// The model OMP starts with when none is named: `modelRoles.default` of `omp config get
/// modelRoles --json` (verified against omp 19.1.1: `{"key": "modelRoles", "value": {"default":
/// "provider/id:thinking", ...}}`), without its thinking suffix. `None` when OMP names none.
pub(crate) fn parse_default_model(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let model = v.get("value")?.get("default")?.as_str()?.trim();
    let model = match model.rsplit_once(':') {
        Some((m, level)) if crate::config::session::THINKING.contains(&level) => m,
        _ => model,
    };
    super::transcript::model_selector(model).then(|| model.to_string())
}

/// [`parse_default_model`] of OMP's answer; `None` when OMP cannot say.
pub(crate) async fn default_model(omp: &Path) -> Option<String> {
    let words = ["config", "get", "modelRoles", "--json"];
    let bytes = read_command(omp, &words, CONFIG_TIMEOUT).await.ok()?;
    parse_default_model(&bytes)
}

/// Configured chat selectors from OMP on the chosen session's host, in its working directory.
/// A missing or unreadable OMP setting still permits direct input.
pub(crate) async fn model_suggestions(omp: &Path, place: &Place, cwd: &Path) -> Vec<String> {
    async fn setting(
        omp: &Path,
        place: &Place,
        cwd: &Path,
        key: &str,
    ) -> Result<Vec<String>, String> {
        let args = ["config", "get", key, "--json"];
        let bytes = read_command_on(omp, place, Some(cwd), &args, Duration::from_secs(2)).await?;
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let roles = parsed
            .get("value")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{key} is not a role map"))?;
        let mut models = Vec::new();
        for value in roles.get("default").into_iter().chain(
            roles
                .iter()
                .filter(|(role, _)| !matches!(role.as_str(), "default" | "judge"))
                .map(|(_, value)| value),
        ) {
            for list in value.as_str().into_iter().chain(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            ) {
                models.extend(
                    list.split(',')
                        .map(str::trim)
                        .filter(|s| super::transcript::model_selector(s))
                        .map(str::to_owned),
                );
            }
        }
        Ok(models)
    }
    let (roles, chains) = tokio::join!(
        setting(omp, place, cwd, "modelRoles"),
        setting(omp, place, cwd, "retry.fallbackChains")
    );
    let mut suggestions = Vec::new();
    for result in [roles, chains] {
        match result {
            Ok(names) => suggestions.extend(names),
            Err(why) => crate::log::debug("model suggestions unavailable", &[("reason", &why)]),
        }
    }
    suggestions
}

/// How old the newest answer may be for a periodic read (the ops panel's pass, a scheduled quota
/// tick) to use it instead of fetching: its own `period_ms` while the hub is active, at least
/// 15 minutes while it rests (the lead asleep or stopped and no work session open).
pub(crate) fn periodic_age_ms(period_ms: i64, resting: bool) -> i64 {
    if resting {
        period_ms.max(RESTING_MS)
    } else {
        period_ms
    }
}

/// A usage answer with its age.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub(crate) usage: Usage,
    pub(crate) fetched_ms: i64,
}

/// The one account-limits reader: runs only the read (`omp usage --json`), never another usage
/// subcommand, and keeps the last good answer for the cache period.
#[derive(Default)]
pub(crate) struct Reader {
    last: Mutex<Option<Snapshot>>,
}

/// What a read returned.
#[derive(Debug, Clone)]
pub(crate) struct Read {
    /// The newest good answer, if any.
    pub(crate) snapshot: Option<Snapshot>,
    /// Why this read could not refresh it.
    pub(crate) error: Option<String>,
    /// The answer is older than the cache period, dated in the future, or the fetch failed.
    pub(crate) stale: bool,
}

impl Reader {
    /// The newest good answer without reading again, for answers that must be quick.
    pub(crate) fn last(&self) -> Option<Snapshot> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a fresh cached answer unless `force`, otherwise fetches.
    pub(crate) async fn read(&self, omp: Option<&Path>, force: bool) -> Read {
        self.read_within(omp, (!force).then_some(CACHE_MS)).await
    }

    /// Returns the cached answer while it is younger than `max_age_ms`, otherwise fetches; `None`
    /// always fetches.
    pub(crate) async fn read_within(&self, omp: Option<&Path>, max_age_ms: Option<i64>) -> Read {
        if let Some(max_age_ms) = max_age_ms {
            let now = now_ms();
            let cached = self
                .last
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .filter(|s| s.fetched_ms <= now && now - s.fetched_ms < max_age_ms)
                .cloned();
            if let Some(snapshot) = cached {
                return Read {
                    snapshot: Some(snapshot),
                    error: None,
                    stale: false,
                };
            }
        }
        let fetched = match omp {
            Some(omp) => read_command(omp, &["usage", "--json"], USAGE_TIMEOUT)
                .await
                .and_then(|bytes| parse_usage(&bytes)),
            None => Err("the OMP executable was not found".to_string()),
        };
        match fetched {
            Ok(usage) => {
                let snapshot = Snapshot {
                    usage,
                    fetched_ms: now_ms(),
                };
                *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(snapshot.clone());
                Read {
                    snapshot: Some(snapshot),
                    error: None,
                    stale: false,
                }
            }
            Err(error) => Read {
                stale: true,
                snapshot: self.last(),
                error: Some(error),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The exact output omp 19.1.1 printed for one extension usage provider.
    pub(crate) const VERIFIED: &str = r#"{
      "generatedAt": 1795554930728,
      "reports": [{"provider": "cyfake", "fetchedAt": 1795554930696,
        "limits": [{"id": "five", "label": "5h", "scope": {"provider": "cyfake"},
                    "amount": {"used": 86, "limit": 100, "unit": "percent"}}]}],
      "accountsWithoutUsage": [], "disabledCredentials": [],
      "capacity": {"cyfake": [{"window": "5h", "accounts": 1, "usedAccounts": 0.86, "remainingAccounts": 0.14}]}
    }"#;

    /// Moves the reader's newest answer `ms` into the past, as if that much time went by.
    pub(crate) fn age(reader: &Reader, ms: i64) {
        if let Some(s) = reader.last.lock().unwrap().as_mut() {
            s.fetched_ms -= ms;
        }
    }

    #[tokio::test]
    async fn failed_refresh_uses_newest_last_good_answer() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        use crate::sys::fs::tests::{make_executable, scratch};

        let dir = scratch("usage-refresh");
        let good = dir.join("good");
        std::fs::write(&good, format!("#!/bin/sh\nprintf '%s' '{VERIFIED}'\n")).unwrap();
        make_executable(&good);

        let bad = dir.join("bad");
        let release = dir.join("bad.release");
        std::fs::write(
            &bad,
            b"#!/bin/sh\nwhile [ ! -e \"$0.release\" ]; do sleep 0.01; done\nexit 1\n",
        )
        .unwrap();
        make_executable(&bad);

        for force in [false, true] {
            let fetched_ms = now_ms();
            let reader = Reader {
                last: Mutex::new(Some(Snapshot {
                    usage: Usage::default(),
                    fetched_ms,
                })),
            };
            let cached = reader.read(None, false).await;
            assert!(!cached.stale && cached.error.is_none());
            assert_eq!(cached.snapshot.unwrap().fetched_ms, fetched_ms);
            if !force {
                reader.last.lock().unwrap().as_mut().unwrap().fetched_ms -= CACHE_MS;
            }

            // Start the failing refresh before a second caller publishes its good result.
            let failed = reader.read(Some(&bad), force);
            tokio::pin!(failed);
            assert!(
                poll_fn(|cx| Poll::Ready(failed.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            let refreshed = reader.read(Some(&good), true).await;
            assert!(!refreshed.stale && refreshed.error.is_none());
            let refreshed = refreshed.snapshot.unwrap();
            std::fs::write(&release, "").unwrap();

            let result = failed.await;
            assert!(result.stale);
            assert!(result.error.unwrap().starts_with("omp usage --json failed"));
            let snapshot = result.snapshot.unwrap();
            assert_eq!(snapshot.usage, refreshed.usage);
            assert_eq!(snapshot.fetched_ms, refreshed.fetched_ms);
            std::fs::remove_file(&release).unwrap();
        }
    }

    #[test]
    fn parses_the_verified_shape() {
        let u = parse_usage(VERIFIED.as_bytes()).unwrap();
        assert_eq!(u.limits.len(), 1);
        let l = &u.limits[0];
        assert_eq!(l.key(), "cyfake#1/five");
        assert_eq!(l.used_percent, Some(86.0));
        assert_eq!(l.window_ms, Some(5 * 3_600_000));
        assert_eq!(l.reset_ms, None, "no reset field in the verified shape");
        assert_eq!(
            l.provider, "cyfake",
            "an extension provider keeps the name OMP reports"
        );
        let empty = parse_usage(br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}}"#).unwrap();
        assert!(empty.limits.is_empty(), "no reports, no limits");
    }

    #[test]
    fn dropped_logins_are_read_by_provider_and_number_only() {
        let u = parse_usage(
            br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[],"capacity":{},
                "disabledCredentials":[
                  {"id":7,"provider":"acme","type":"oauth","email":"o@example.com",
                   "cause":"oauth refresh failed","disabledAtMs":1700000000000},
                  {"id":8,"provider":"other","type":"oauth","cause":"revoked"},
                  {"provider":"acme","cause":"no number"},
                  {"id":9,"cause":"no provider"}]}"#,
        )
        .unwrap();
        let login = |provider: &str, id, since_ms| ExpiredLogin {
            provider: provider.into(),
            id,
            since_ms,
        };
        assert_eq!(
            u.expired_logins,
            [
                login("acme", 7, Some(1_700_000_000_000)),
                login("other", 8, None)
            ]
        );
        let without =
            parse_usage(br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[]}"#).unwrap();
        assert!(without.expired_logins.is_empty(), "the list is optional");
    }

    #[test]
    fn two_accounts_and_shared_window_names_stay_apart() {
        let text = r#"{"reports":[
          {"provider":"anthropic","limits":[{"id":"a","label":"5h","amount":{"used":10,"limit":100},"resetsAt":1700000000}]},
          {"provider":"anthropic","limits":[{"id":"b","label":"5h","amount":{"used":1,"limit":4},"window":{"resetsAt":"2026-11-25T10:00:00Z","durationMs":3600000}}]}]}"#;
        let u = parse_usage(text.as_bytes()).unwrap();
        assert_eq!(u.limits[0].key(), "anthropic#1/a");
        assert_eq!(u.limits[1].key(), "anthropic#2/b");
        assert_eq!(u.limits[0].reset_ms, Some(1_700_000_000_000));
        assert_eq!(u.limits[1].used_percent, Some(25.0));
        assert_eq!(u.limits[1].window_ms, Some(3_600_000));
        assert!(u.limits[1].reset_ms.is_some());
    }

    #[test]
    fn paid_extra_usage_is_told_apart_per_provider() {
        let text = r#"{"reports":[
          {"provider":"anthropic","limits":[
            {"id":"anthropic:5h","label":"5h","scope":{"provider":"anthropic","windowId":"5h"},"amount":{"used":10,"limit":100,"unit":"percent"}},
            {"id":"anthropic:extra","label":"Claude Extra Usage","scope":{"provider":"anthropic","windowId":"extra"},"amount":{"used":3,"limit":50,"unit":"usd"}}]},
          {"provider":"openai-codex","limits":[{"id":"w","label":"7d","amount":{"used":1,"limit":2,"unit":"percent"}}]}]}"#;
        let u = parse_usage(text.as_bytes()).unwrap();
        assert!(!u.limits[0].paid && u.limits[1].paid);
        assert!(u.extra_usage("anthropic"));
        assert!(!u.extra_usage("openai-codex"));
        assert!(
            !parse_usage(VERIFIED.as_bytes())
                .unwrap()
                .extra_usage("cyfake")
        );
    }

    #[test]
    fn malformed_usage_and_lease_are_errors() {
        assert!(parse_usage(b"nope").is_err());
        assert!(parse_usage(br#"{"reports":{}}"#).is_err());
        assert!(parse_usage(br#"{"reports":[{"limits":[]}]}"#).is_err());
        let lease = parse_lease(br#"{"held":["a"],"unknown":[]}"#).unwrap();
        assert_eq!(lease.held, ["a"]);
        assert!(parse_lease(br#"{"held":[1],"unknown":[]}"#).is_err());
        assert!(parse_lease(br#"{"held":[]}"#).is_err());
    }

    #[test]
    fn the_default_model_drops_its_thinking_level() {
        let verified = br#"{"key": "modelRoles", "value": {"smol": "x/y:low",
            "default": "anthropic/claude-opus-5-5:high"}, "type": "record", "description": ""}"#;
        assert_eq!(
            parse_default_model(verified).as_deref(),
            Some("anthropic/claude-opus-5-5")
        );
        let plain = br#"{"value": {"default": "openai/gpt-5.2"}}"#;
        assert_eq!(
            parse_default_model(plain).as_deref(),
            Some("openai/gpt-5.2")
        );
        assert_eq!(parse_default_model(br#"{"value": {"smol": "x/y"}}"#), None);
        assert_eq!(
            parse_default_model(br#"{"value": {"default": "opus"}}"#),
            None
        );
        assert_eq!(parse_default_model(b"Unknown setting"), None);
    }
}
