//! Health (OJ-16, OJ-18, WS-34): one list of checks, each OK, INFO or WARN with a next step, shown by
//! `cataly health`, and the `health` job that reports a WARN only after the configured number of
//! consecutive bad ticks (two by default) and its clearing once. The `host` check reads what the
//! pressure job measured: a low host is reported as `host.low` and its end as `host.cleared`.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{TICK, Tick};
use crate::config::owner::{FileAge, Health, Pressure};
use crate::config::{Config, Destination, Owner, Work};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::jobs::owner::pressure::Low;
use crate::jobs::{Ctx, JobsError, duration_ms};

/// The check of free memory and disk on this host.
pub(crate) const HOST: &str = "host";

/// One check's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Check {
    pub(crate) name: String,
    /// `ok`, `info` or `warn`.
    pub(crate) level: String,
    pub(crate) detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next: Option<String>,
}

fn check(name: &str, level: &str, detail: impl Into<String>, next: Option<&str>) -> Check {
    Check {
        name: name.to_string(),
        level: level.to_string(),
        detail: detail.into(),
        next: next.map(str::to_string),
    }
}

/// The Discord token file the config names, or its default next to the config file.
pub(crate) fn token_path(config: &Config, config_file: &Path) -> std::path::PathBuf {
    config.discord.token_file.clone().unwrap_or_else(|| {
        config_file
            .parent()
            .unwrap_or(Path::new("/"))
            .join("secrets")
            .join("discord-token")
    })
}

/// The config, OMP and Discord token checks.
fn hub_checks(ctx: &Ctx, config: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    match ctx.config_error() {
        Some(e) => out.push(check(
            "config",
            "warn",
            format!("the file on disk is not applied: {e}"),
            Some("fix the file, then run cataly config reload"),
        )),
        None => out.push(check("config", "ok", "valid and applied", None)),
    }
    out.push(match ctx.omp.report() {
        None => check("omp", "info", "not probed yet", None),
        Some(r) => match r.sessions() {
            Err(e) => check(
                "omp",
                "warn",
                format!("{e} ({})", r.summary()),
                Some(if r.retry.is_some() {
                    "the hub probes again by itself and starts sessions once a probe works; if it keeps failing, check omp --version or set [omp] path"
                } else {
                    "install OMP 19.1.1 or newer, or set [omp] path"
                }),
            ),
            Ok(()) if r.untested => check("omp", "info", r.summary(), None),
            Ok(()) => check("omp", "ok", r.summary(), None),
        },
    });
    out.push(match crate::omp::extension::check() {
        Ok(()) => check(
            "bridge",
            "ok",
            "OMP's extension folder links this version's bridge",
            None,
        ),
        Err(e) => check("bridge", "warn", e, Some("cataly status --install")),
    });
    let discord_out = config
        .destinations
        .values()
        .any(|d| matches!(d, Destination::Discord { .. }));
    if config.discord.intake() || discord_out {
        let path = token_path(config, &ctx.config_file);
        out.push(token_check("discord.token", &path));
    }
    for (name, on, configured, file) in [
        (
            "telegram.token",
            config.telegram.intake(),
            config.telegram.token_file.as_ref(),
            "telegram-token",
        ),
        (
            "slack.token",
            config.slack.intake(),
            config.slack.token_file.as_ref(),
            "slack-tokens",
        ),
    ] {
        if on {
            let path = crate::relay::intake::secret_path(configured, &ctx.config_file, file);
            out.push(token_check(name, &path));
        }
    }
    let intake = config.discord.intake() || config.telegram.intake() || config.slack.intake();
    if intake && config.lead.is_none() {
        out.push(check(
            "lead",
            "warn",
            "intake configured but no Cataly conversation: your messages wait with nobody to answer them",
            Some("cataly setup --model provider/id, then cataly config reload"),
        ));
    }
    out
}

/// The configured lead's line in `cataly health`. Never a warning: a lead that cannot start alerts
/// the owner on its own, and a sleeping lead is a normal state. A recovering start shows its
/// evidence (target, phase and elapsed time, attempts and next retry, cleanup and lease) and the
/// inbox; a held lead shows the text the owner was told.
pub(crate) fn lead_check(view: &crate::host::lead::View) -> Check {
    use crate::host::lead::Phase;
    let said = |state: &str| match &view.reason {
        Some(reason) => format!("{state}: {reason}"),
        None => state.to_string(),
    };
    let inbox = format!(
        "inbox {} waiting, {} notes, {} sent, {} in doubt",
        view.waiting, view.notes, view.sent, view.in_doubt
    );
    let evidence = |state: String| {
        std::iter::once(state)
            .chain(
                view.startup
                    .iter()
                    .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")),
            )
            .chain(std::iter::once(inbox.clone()))
            .collect::<Vec<_>>()
            .join("; ")
    };
    match &view.phase {
        Phase::Asleep => {
            let since = view.asleep.as_ref().map_or_else(String::new, |a| {
                format!(" since {}", crate::jobs::instant_text(a.since_ms))
            });
            check(
                "lead",
                "ok",
                format!("asleep{since}; it wakes on the same session when a message needs it"),
                None,
            )
        }
        Phase::Live => check("lead", "ok", said("running"), None),
        Phase::Starting | Phase::Stopped if view.recovering => check(
            "lead",
            "info",
            evidence(said("recovering")),
            Some("cataly chat status"),
        ),
        Phase::Starting => check("lead", "ok", "starting", None),
        Phase::NotStarted => check("lead", "info", said("not started"), None),
        Phase::Stopped => check("lead", "info", said("stopped"), None),
        // The owner's hold text only: the raw reason and startup evidence are in `chat status --json`.
        Phase::Held => check(
            "lead",
            "info",
            format!(
                "{}; {inbox}",
                view.notice.as_deref().map_or_else(
                    || "held".to_string(),
                    |n| n.lines().collect::<Vec<_>>().join(" ")
                )
            ),
            Some("fix the cause, then cataly chat start"),
        ),
    }
}

/// Whether a relay's token file holds a token.
fn token_check(name: &str, path: &Path) -> Check {
    match crate::relay::intake::read_secret(path) {
        Ok(_) => check(name, "ok", "present", None),
        Err(e) => check(
            name,
            "warn",
            e,
            Some("put the token in that file, owned by you with mode 600"),
        ),
    }
}

/// Every check, in a fixed order.
pub(crate) async fn checks(ctx: &Ctx) -> Result<Vec<Check>, JobsError> {
    Ok(checks_and_host(ctx).await?.0)
}

/// [`checks`] and what the host check found low, from the same read.
async fn checks_and_host(ctx: &Ctx) -> Result<(Vec<Check>, Low), JobsError> {
    let config = ctx.config();
    let now = crate::sys::now_ms();
    let mut out = hub_checks(ctx, &config);
    let rows = ctx.store.read(crate::store::Reads::jobs).await?;
    for (name, job) in &config.jobs {
        let Some(every) = job.trigger.every().filter(|_| job.enabled) else {
            continue;
        };
        let key = name.clone();
        let last_good = match &job.work {
            Work::Owner(_) => ctx
                .store
                .read(move |r| r.memory_value(&key, TICK, "last_good", false))
                .await?
                .and_then(|v| v.parse::<i64>().ok()),
            Work::Command { .. } => ctx.store.read(move |r| r.last_good_run(&key)).await?,
        };
        let since = last_good
            .or_else(|| rows.iter().find(|r| &r.name == name).map(|r| r.created_ms))
            .unwrap_or(now);
        let held = rows
            .iter()
            .any(|r| &r.name == name && (r.held || r.consumed));
        let limit = duration_ms(every).saturating_mul(2);
        let label = format!("job.{name}");
        out.push(if held {
            check(&label, "info", "on hold", None)
        } else if now - since > limit {
            check(
                &label,
                "warn",
                format!(
                    "no good tick for {} s (cadence {} s)",
                    (now - since) / 1000,
                    every.as_secs()
                ),
                Some("see cataly status jobs and the hub log"),
            )
        } else {
            check(&label, "ok", "ticking", None)
        });
    }
    let mut host = Low::default();
    if let Some((low, p)) = host_low(ctx, &config).await? {
        out.push(host_check(low, &p));
        host = low;
    }
    // A path listed twice, in one health job or across several, is one check: counted once per
    // tick, against the shortest limit, so a looser row cannot hide a stricter one.
    let mut files: Vec<FileAge> = Vec::new();
    for job in config.jobs.values() {
        if let Work::Owner(Owner::Health(h)) = &job.work {
            for f in &h.files {
                match files.iter_mut().find(|seen| seen.path == f.path) {
                    Some(seen) => seen.max_age = seen.max_age.min(f.max_age),
                    None => files.push(f.clone()),
                }
            }
        }
    }
    out.extend(files.iter().map(|f| file_age(f, now)));
    Ok((out, host))
}

/// What the enabled pressure job last found low, with its settings; `None` without such a job.
async fn host_low(ctx: &Ctx, config: &Config) -> Result<Option<(Low, Pressure)>, JobsError> {
    let Some((name, p)) = config
        .jobs
        .values()
        .filter(|j| j.enabled)
        .find_map(|j| match &j.work {
            Work::Owner(Owner::Pressure(p)) => Some((j.name.clone(), p.clone())),
            _ => None,
        })
    else {
        return Ok(None);
    };
    let value = ctx
        .store
        .read(move |r| r.memory_value(&name, "host", "low", false))
        .await?;
    let low = value.as_deref().map_or_default(Low::parse);
    Ok(Some((low, p)))
}

fn host_check(low: Low, p: &Pressure) -> Check {
    if !low.any() {
        return check(HOST, "ok", "enough free memory and disk", None);
    }
    check(
        HOST,
        "warn",
        host_detail(low, p),
        Some("free some memory or disk; the ops panel shows the numbers"),
    )
}

/// What is short on a low host, against the pressure job's lines.
pub(super) fn host_detail(low: Low, p: &Pressure) -> String {
    let mut short = Vec::new();
    if low.disk {
        short.push(format!("free disk below {} GB", p.min_free_disk_gb));
    }
    if low.memory {
        short.push(format!("free memory below {}%", p.min_free_memory));
    }
    short.join("; ")
}

fn file_age(f: &FileAge, now: i64) -> Check {
    let label = format!("file.{}", f.path.display());
    let modified = std::fs::metadata(&f.path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok());
    match modified {
        None => check(
            &label,
            "warn",
            "missing or unreadable",
            Some("check the path in the health job"),
        ),
        Some(at) if now - at > duration_ms(f.max_age) => check(
            &label,
            "warn",
            format!(
                "unchanged for {} min (limit {} min)",
                (now - at) / 60_000,
                f.max_age.as_secs() / 60
            ),
            None,
        ),
        Some(_) => check(&label, "ok", "fresh", None),
    }
}

pub(super) async fn tick(t: &mut Tick<'_>, h: &Health) -> Result<(), String> {
    let (all, host) = checks_and_host(t.ctx).await.map_err(|e| e.to_string())?;
    let ignore = t.ctx.config().health.ignore.clone();
    let mut seen: HashSet<String> = HashSet::new();
    for c in all.into_iter().filter(|c| !ignore.contains(&c.name)) {
        seen.insert(c.name.clone());
        if c.level == "warn" {
            let strikes = t
                .memory
                .get(&c.name, "strikes")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0)
                .saturating_add(1);
            t.memory
                .transition(&c.name, "strikes", &strikes.min(99).to_string());
            if strikes >= h.strikes && t.memory.get(&c.name, "reported").is_none() {
                t.memory.transition(&c.name, "reported", &c.detail);
                let emit = if c.name == HOST {
                    Emit::new(EventKind::HostLow, Severity::Warning, true, &c.name)
                        .with("cause", host.name())
                } else {
                    Emit::new(EventKind::HealthProblem, Severity::Warning, true, &c.name)
                        .with("check", &c.name)
                };
                t.emit(emit.with("detail", &c.detail));
            }
        } else {
            t.memory.clear(&c.name, "strikes");
            if t.memory.clear(&c.name, "reported").is_some() {
                t.emit(if c.name == HOST {
                    Emit::new(EventKind::HostCleared, Severity::Info, false, &c.name)
                } else {
                    Emit::new(EventKind::HealthCleared, Severity::Info, false, &c.name)
                        .with("check", &c.name)
                });
            }
        }
    }
    // Checks that no longer exist (a removed job or file) are forgotten silently.
    for (subject, _) in t.memory.with_condition("strikes") {
        if !seen.contains(&subject) {
            t.memory.clear(&subject, "strikes");
            t.memory.clear(&subject, "reported");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::jobs::owner::tests::live_tick;
    use crate::jobs::tests::ctx_with;

    #[tokio::test]
    async fn command_staleness_uses_the_last_good_live_run() {
        use std::fmt::Write as _;

        use crate::store::{JobRegistration, RunEnd, RunStart};

        let now = crate::sys::now_ms();
        let old = now - 3 * 3_600_000;
        let recent = now - 60_000;
        let cases = [
            ("dry", recent, true, Some("succeeded"), "ok"),
            ("error", recent, false, Some("error: time limit"), "ok"),
            ("running", recent, false, None, "ok"),
            ("stale_dry", old, true, Some("succeeded"), "warn"),
            ("stale_error", old, false, Some("error: time limit"), "warn"),
            ("nonzero", old, false, Some("failed"), "ok"),
        ];
        let mut cfg = String::new();
        for (name, ..) in cases {
            writeln!(
                cfg,
                "[jobs.{name}]\nkind = \"probe\"\nevery = \"1h\"\nargv = [\"true\"]\ncwd = \"/\""
            )
            .unwrap();
        }
        let (ctx, _stop, _dir) = ctx_with(&cfg, "health-command-staleness");
        for (name, success_end, dry, latest_outcome, _) in cases {
            let job = ctx.config().jobs[name].clone();
            ctx.store
                .register_job(JobRegistration {
                    name: name.into(),
                    kind: job.kind(),
                    trigger: job.trigger.canonical(),
                    next_due_ms: Some(now),
                    now_ms: old,
                })
                .await
                .unwrap();
            for (dry, end, outcome) in [
                (false, success_end, Some("succeeded")),
                (dry, now, latest_outcome),
            ] {
                let run = ctx
                    .store
                    .run_started(RunStart {
                        job: name.into(),
                        dry,
                        scheduled_ms: end - 1000,
                        started_ms: end - 1000,
                        stdout_path: "/runs/test.out".into(),
                        stderr_path: None,
                        consume: false,
                    })
                    .await
                    .unwrap();
                if let Some(outcome) = outcome {
                    ctx.store
                        .run_ended(RunEnd {
                            run,
                            ended_ms: end,
                            exit_code: match outcome {
                                "succeeded" => Some(0),
                                "failed" => Some(1),
                                _ => None,
                            },
                            signal: None,
                            timed_out: outcome == "error: time limit",
                            bytes: 0,
                            output_hash: None,
                            outcome: outcome.into(),
                            broken: false,
                        })
                        .await
                        .unwrap();
                }
            }
        }
        let checks = super::checks(&ctx).await.unwrap();
        for (name, _, _, _, level) in cases {
            let label = format!("job.{name}");
            let c = checks.iter().find(|c| c.name == label).unwrap();
            assert_eq!(c.level, level, "{}: {}", c.name, c.detail);
        }
    }

    #[tokio::test]
    async fn owner_staleness_and_host_use_live_memory() {
        use crate::store::{Apply, JobRegistration, MemoryWrite};

        let (ctx, _stop, _dir) = ctx_with(
            "[jobs.p]\nkind = \"pressure\"\nevery = \"1h\"\n",
            "health-live-memory",
        );
        let now = crate::sys::now_ms();
        let old = now - 3 * 3_600_000;
        let job = ctx.config().jobs["p"].clone();
        ctx.store
            .register_job(JobRegistration {
                name: job.name.clone(),
                kind: job.kind(),
                trigger: job.trigger.canonical(),
                next_due_ms: Some(now),
                now_ms: old,
            })
            .await
            .unwrap();
        for (live, level) in [(old, "warn"), (now, "ok")] {
            let memory = [(false, live), (true, now)]
                .into_iter()
                .map(|(dry, at)| MemoryWrite {
                    job: "p".into(),
                    subject: super::TICK.into(),
                    condition: "last_good".into(),
                    dry,
                    value: Some(at.to_string()),
                })
                .chain(std::iter::once(MemoryWrite {
                    job: "p".into(),
                    subject: "host".into(),
                    condition: "low".into(),
                    dry: true,
                    value: Some("disk".into()),
                }))
                .collect();
            ctx.store
                .apply(Apply {
                    memory,
                    ..Default::default()
                })
                .await
                .unwrap();
            let checks = super::checks(&ctx).await.unwrap();
            let p = checks.iter().find(|c| c.name == "job.p").unwrap();
            assert_eq!(p.level, level, "{}", p.detail);
            let host = checks.iter().find(|c| c.name == super::HOST).unwrap();
            assert_eq!(host.level, "ok", "dry pressure must not affect the host");
        }
    }

    /// What the pressure job keeps as low is told once as `host.low`, with its cause and the
    /// floors, and its end once as `host.cleared`; nothing is said while it stays low.
    #[tokio::test]
    async fn a_low_host_is_told_once_and_cleared_once() {
        let cfg = "[jobs.h]\nkind = \"health\"\n[jobs.p]\nkind = \"pressure\"\n\
                   min_free_memory = 7\nmin_free_disk_gb = 9\n[health]\nignore = [\"omp\", \"bridge\"]\n";
        let (ctx, _stop, _dir) = ctx_with(cfg, "health-host");
        let low = |value: Option<&str>| crate::store::Apply {
            memory: vec![crate::store::MemoryWrite {
                job: "p".into(),
                subject: "host".into(),
                condition: "low".into(),
                dry: false,
                value: value.map(str::to_string),
            }],
            ..Default::default()
        };
        assert!(live_tick(&ctx, "h").await.is_empty(), "not low");
        ctx.store.apply(low(Some("disk,memory"))).await.unwrap();
        assert!(live_tick(&ctx, "h").await.is_empty(), "first low tick");
        assert_eq!(live_tick(&ctx, "h").await, ["host.low"]);
        assert!(live_tick(&ctx, "h").await.is_empty(), "told once");
        let events = ctx.store.read(|r| r.events_after(0, 10)).await.unwrap();
        assert_eq!(
            events[0].text,
            "host low: free disk below 9 GB; free memory below 7%"
        );
        let fields = events[0].fields.as_deref().unwrap_or_default();
        assert!(fields.contains(r#""cause":"disk,memory""#), "{fields}");
        ctx.store.apply(low(None)).await.unwrap();
        assert_eq!(live_tick(&ctx, "h").await, ["host.cleared"]);
        assert!(live_tick(&ctx, "h").await.is_empty(), "cleared once");
    }

    #[tokio::test]
    async fn a_problem_counts_after_two_bad_ticks_and_clears_once() {
        let dir = crate::sys::fs::tests::scratch("health");
        let note = dir.join("note.md");
        let cfg = format!(
            "[jobs.h]\nkind = \"health\"\nfiles = [{{ path = \"{}\", max_age = \"1h\" }}]\n[health]\nignore = [\"omp\", \"bridge\"]\n",
            note.display()
        );
        let (ctx, _stop, _dir) = ctx_with(&cfg, "health-ctx");
        assert!(
            live_tick(&ctx, "h").await.is_empty(),
            "first bad tick: not yet"
        );
        assert_eq!(live_tick(&ctx, "h").await, ["health.problem"]);
        assert!(live_tick(&ctx, "h").await.is_empty(), "reported once");
        std::fs::write(&note, "fresh").unwrap();
        assert_eq!(live_tick(&ctx, "h").await, ["health.cleared"]);
        assert!(live_tick(&ctx, "h").await.is_empty(), "cleared once");
        std::fs::remove_file(&note).unwrap();
        assert!(
            live_tick(&ctx, "h").await.is_empty(),
            "one bad tick after clearing is not enough"
        );
        std::fs::write(&note, "again").unwrap();
        assert!(
            live_tick(&ctx, "h").await.is_empty(),
            "a single strike never reports"
        );
        let events = ctx.store.read(|r| r.events_after(0, 10)).await.unwrap();
        assert!(events[0].text.contains("missing"), "{}", events[0].text);
    }

    /// A path listed twice is one check, so it takes one strike per tick: two bad ticks before
    /// it is told, and a different path still counts on its own.
    #[tokio::test]
    async fn a_duplicated_file_takes_one_strike_per_tick() {
        let dir = crate::sys::fs::tests::scratch("health-dup");
        let note = dir.join("note.md");
        let other = dir.join("other.md");
        let cfg = format!(
            "[jobs.h]\nkind = \"health\"\nfiles = [{{ path = \"{n}\", max_age = \"1h\" }}, \
             {{ path = \"{n}\", max_age = \"1h\" }}, {{ path = \"{o}\" }}]\n\
             [health]\nignore = [\"omp\", \"bridge\"]\n",
            n = note.display(),
            o = other.display()
        );
        let (ctx, _stop, _dir) = ctx_with(&cfg, "health-dup-ctx");
        let label = format!("file.{}", note.display());
        let checks = super::checks(&ctx).await.unwrap();
        assert_eq!(checks.iter().filter(|c| c.name == label).count(), 1);
        assert!(
            live_tick(&ctx, "h").await.is_empty(),
            "first bad tick: not yet, even listed twice"
        );
        assert_eq!(
            live_tick(&ctx, "h").await,
            ["health.problem", "health.problem"],
            "one problem per path"
        );
        assert!(live_tick(&ctx, "h").await.is_empty(), "reported once");
        std::fs::write(&note, "fresh").unwrap();
        assert_eq!(live_tick(&ctx, "h").await, ["health.cleared"]);
        assert!(live_tick(&ctx, "h").await.is_empty(), "cleared once");
        let events = ctx.store.read(|r| r.events_after(0, 10)).await.unwrap();
        let fields: Vec<String> = events
            .iter()
            .map(|e| e.fields.clone().unwrap_or_default())
            .collect();
        for path in [&note, &other] {
            let check = format!(r#""check":"file.{}""#, path.display());
            assert_eq!(
                fields.iter().filter(|f| f.contains(&check)).count(),
                if path == &note { 2 } else { 1 },
                "{fields:?}"
            );
        }
    }

    /// A path listed with two limits, in one job or across two, is held to the shorter one in
    /// either order.
    #[tokio::test]
    async fn a_duplicated_file_uses_the_shorter_limit() {
        let dir = crate::sys::fs::tests::scratch("health-dup-limit");
        let note = dir.join("note.md");
        std::fs::write(&note, "old").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&note)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(2))
            .unwrap();
        let row = |age: &str| format!("{{ path = \"{}\", max_age = \"{age}\" }}", note.display());
        let label = format!("file.{}", note.display());
        let cases = [
            format!(
                "[jobs.h]\nkind = \"health\"\nfiles = [{}, {}]\n",
                row("1h"),
                row("24h")
            ),
            format!(
                "[jobs.h]\nkind = \"health\"\nfiles = [{}, {}]\n",
                row("24h"),
                row("1h")
            ),
            format!(
                "[jobs.a]\nkind = \"health\"\nfiles = [{}]\n[jobs.b]\nkind = \"health\"\nfiles = [{}]\n",
                row("24h"),
                row("1h")
            ),
        ];
        for (n, cfg) in cases.iter().enumerate() {
            let (ctx, _stop, _dir) = ctx_with(cfg, &format!("health-dup-limit-{n}"));
            let checks = super::checks(&ctx).await.unwrap();
            let found: Vec<_> = checks.iter().filter(|c| c.name == label).collect();
            assert_eq!(found.len(), 1, "case {n}");
            assert_eq!(found[0].level, "warn", "case {n}: {}", found[0].detail);
            assert!(
                found[0].detail.contains("limit 60 min"),
                "case {n}: {}",
                found[0].detail
            );
        }
    }

    #[tokio::test]
    async fn intake_without_a_lead_or_token_warns() {
        let find = |checks: &[super::Check], name: &str| {
            checks
                .iter()
                .find(|c| c.name == name)
                .map(|c| (c.level.clone(), c.detail.clone()))
        };
        let intake =
            "[discord]\nowner = \"100000000000000001\"\nchannels = [\"100000000000000002\"]\n";
        let (ctx, _stop, _dir) = ctx_with(intake, "health-intake");
        let checks = super::hub_checks(&ctx, &ctx.config());
        let (level, detail) = find(&checks, "lead").unwrap();
        assert_eq!(level, "warn");
        assert!(
            detail.contains("intake configured but no Cataly conversation"),
            "{detail}"
        );
        let (level, detail) = find(&checks, "discord.token").unwrap();
        assert_eq!(level, "warn", "intake alone needs the token: {detail}");

        let with_lead = format!("{intake}[lead]\nmodel = \"p/m\"\n");
        let (ctx, _stop, dir) = ctx_with(&with_lead, "health-lead");
        let secrets = dir.join("secrets");
        crate::sys::fs::ensure_private_dir(&secrets).unwrap();
        crate::sys::fs::create_atomic(&secrets.join("discord-token"), b"t0k\n").unwrap();
        let checks = super::hub_checks(&ctx, &ctx.config());
        assert_eq!(find(&checks, "lead"), None);
        assert_eq!(find(&checks, "discord.token").unwrap().0, "ok");

        let (ctx, _stop, _dir) = ctx_with("", "health-quiet");
        let checks = super::hub_checks(&ctx, &ctx.config());
        assert_eq!(find(&checks, "lead"), None, "no intake, no lead needed");
        assert_eq!(find(&checks, "discord.token"), None);
    }
}
