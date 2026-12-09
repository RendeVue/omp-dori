//! The quota watch (OJ-07, OJ-09; DESIGN 9.2). Each limit, identified by provider, account ordinal
//! and limit ID, has a band: the highest alert level its used share reaches. A rise warns once; a
//! fall from a warned band to below every level sends one recovery note. Unavailable usage data keeps
//! the last bands and counts as a soft failure of the tick. A tick asked for by hand, and every
//! scheduled tick while the hub is active, runs `omp usage`; while the hub rests a scheduled tick
//! uses the newest answer until it is as old as the job's interval, at least 15 minutes.

use std::time::Duration;

use super::Tick;
use crate::config::owner::Quota;
use crate::jobs::duration_ms;
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::omp::usage::{ExpiredLogin, Limit, periodic_age_ms};

/// The band of a used share: the highest level reached, 0 below all.
fn band(percent: f64, levels: &[u8]) -> u8 {
    levels
        .iter()
        .copied()
        .filter(|l| percent >= f64::from(*l))
        .max()
        .unwrap_or(0)
}

fn duration_text(ms: i64) -> String {
    if ms <= 0 {
        return "now".into();
    }
    let minutes = ms / 60_000;
    match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h{m}m"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

/// A tick comes a moment short of a whole number of intervals after the read before it: that read
/// took its seconds first. An answer this close to its full age is read again.
const SHORT_MS: i64 = 60_000;

/// How old a usage answer a tick may use instead of running `omp usage`: none while the hub is
/// active, so the tick always reads; while it rests, `every` and at least 15 minutes, less
/// [`SHORT_MS`].
fn reuse_ms(resting: bool, every: Duration) -> Option<i64> {
    resting.then(|| periodic_age_ms(duration_ms(every), true) - SHORT_MS)
}

pub(super) async fn tick(t: &mut Tick<'_>, q: &Quota) -> Result<(), String> {
    // A tick at hub start can run before the first probe resolved the executable; the tick's own
    // deadline bounds this wait.
    t.ctx.omp.first_probe().await;
    let omp = t.ctx.omp.path();
    let resting = t.scheduled && t.ctx.ops.resting().await;
    let every = t.job.trigger.every().unwrap_or_default();
    let read = t
        .ctx
        .omp
        .usage
        .read_within(omp.as_deref(), reuse_ms(resting, every))
        .await;
    match (read.error, read.snapshot) {
        (None, Some(snapshot)) => {
            for l in snapshot
                .usage
                .limits
                .iter()
                .filter(|l| q.providers.is_empty() || q.providers.contains(&l.provider))
            {
                bands(t, q, l);
            }
            logins(t, q, &snapshot.usage.expired_logins);
        }
        // Unavailable data keeps the last bands.
        (error, _) => t.soft_failure = Some(error.unwrap_or_else(|| "no usage data".into())),
    }
    Ok(())
}

fn bands(t: &mut Tick<'_>, q: &Quota, l: &Limit) {
    let Some(percent) = l.used_percent else {
        return;
    };
    let key = l.key();
    let now_band = band(percent, &q.levels);
    let before: u8 = t
        .memory
        .get(&key, "band")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    t.memory.transition(&key, "band", &now_band.to_string());
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let shown = percent.round().clamp(0.0, 1000.0) as u32;
    // The early warning, below every level (a level's own alert tells the rest): once in a
    // window, and recorded without telling on the job's first tick.
    if now_band == 0
        && let (Some(reset), Some(window), false) = (l.reset_ms, l.window_ms, l.paid)
        && let Some(left) = runs_out_in(percent, window, reset - t.now)
        && new_window(t.memory.get(&key, "pace"), reset, window)
    {
        t.memory.transition(&key, "pace", &reset.to_string());
        if !t.first {
            t.emit(
                Emit::new(EventKind::QuotaPace, Severity::Warning, true, &key)
                    .with("limit", &l.id)
                    .with("provider", &l.provider)
                    .with("account", l.account)
                    .with("percent", shown)
                    .with("window", duration_text(window))
                    .with("reset_in", duration_text(reset - t.now))
                    .with("runs_out_in", duration_text(left)),
            );
        }
    }
    if t.first {
        return;
    }
    if now_band > before {
        let reset_in = l
            .reset_ms
            .map_or_else(|| "unknown".to_string(), |r| duration_text(r - t.now));
        let window = l.window_ms.map_or_else(|| l.label.clone(), duration_text);
        t.emit(
            Emit::new(EventKind::QuotaLevel, Severity::Warning, true, &key)
                .with("limit", &l.id)
                .with("provider", &l.provider)
                .with("account", l.account)
                .with("percent", shown)
                .with("window", window)
                .with("reset_in", reset_in),
        );
    } else if before > 0 && now_band == 0 {
        t.emit(
            Emit::new(EventKind::QuotaRecovered, Severity::Info, false, &key)
                .with("limit", &l.id)
                .with("provider", &l.provider)
                .with("account", l.account)
                .with("percent", shown),
        );
    }
}

/// In how many milliseconds a limit is used up at the average rate of its window so far, when
/// that is before the window resets `reset_in_ms` from now. A rate is read only once a quarter of
/// the window has passed: the first minutes of a window say little about the rest.
fn runs_out_in(percent: f64, window_ms: i64, reset_in_ms: i64) -> Option<i64> {
    let elapsed = window_ms - reset_in_ms;
    if !(percent > 0.0 && percent < 100.0) || reset_in_ms <= 0 || elapsed * 4 < window_ms {
        return None;
    }
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let left = ((100.0 - percent) / percent * elapsed as f64) as i64;
    (left < reset_in_ms).then_some(left)
}

/// Whether the window resetting at `reset` is another than the one a warning was recorded for
/// (`told`, its reset time): reset times of one window differ by less than half its length.
fn new_window(told: Option<&str>, reset: i64, window_ms: i64) -> bool {
    told.and_then(|at| at.parse::<i64>().ok())
        .is_none_or(|at| (at - reset).abs().saturating_mul(2) >= window_ms)
}

/// One warning for each login OMP dropped: it is listed now and was not at the tick before. A login
/// OMP no longer lists is working again or gone, so a later loss of it warns again.
fn logins(t: &mut Tick<'_>, q: &Quota, expired: &[ExpiredLogin]) {
    const LOGIN: &str = "login";
    let now: Vec<(String, &ExpiredLogin)> = expired
        .iter()
        .filter(|l| q.providers.is_empty() || q.providers.contains(&l.provider))
        .map(|l| (format!("login:{}:{}", l.provider, l.id), l))
        .collect();
    for (key, state) in t.memory.with_condition(LOGIN) {
        if state == "expired" && !now.iter().any(|(k, _)| *k == key) {
            t.memory.transition(&key, LOGIN, "back");
        }
    }
    for (key, login) in now {
        if !t.memory.transition(&key, LOGIN, "expired") || t.first {
            continue;
        }
        let since = login.since_ms.map_or_else(
            || "an unknown time".to_string(),
            |since| duration_text(t.now - since),
        );
        t.emit(
            Emit::new(EventKind::QuotaLoginExpired, Severity::Warning, true, &key)
                .with("provider", &login.provider)
                .with("since", since),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_runs_out_only_at_a_trusted_rate_and_before_its_reset() {
        const H: i64 = 3_600_000;
        // 70 % after 3 of 5 hours: the last 30 % take 3 h * 30 / 70, before the reset in 2 h.
        assert_eq!(runs_out_in(70.0, 5 * H, 2 * H), Some(3 * H * 3 / 7));
        // 50 % after 4 of 5 hours lasts another 4: the reset comes first.
        assert_eq!(runs_out_in(50.0, 5 * H, H), None);
        // A fifth of the window is too little to read a rate from; a quarter is enough.
        assert_eq!(runs_out_in(90.0, 5 * H, 4 * H), None);
        assert!(runs_out_in(90.0, 4 * H, 3 * H).is_some());
        for (percent, reset_in) in [
            (0.0, 2 * H),
            (100.0, 2 * H),
            (130.0, 2 * H),
            (70.0, 0),
            (70.0, 6 * H),
        ] {
            assert_eq!(
                runs_out_in(percent, 5 * H, reset_in),
                None,
                "{percent} {reset_in}"
            );
        }
        assert!(new_window(None, 9 * H, 5 * H) && new_window(Some("odd"), 9 * H, 5 * H));
        let told = (9 * H).to_string();
        assert!(
            !new_window(Some(&told), 9 * H + 60_000, 5 * H),
            "the same window, a minute off"
        );
        assert!(new_window(Some(&told), 14 * H, 5 * H), "the next window");
    }

    #[test]
    fn bands_and_durations() {
        assert_eq!(band(69.9, &[70, 85, 95]), 0);
        assert_eq!(band(86.0, &[70, 85, 95]), 85);
        assert_eq!(band(100.0, &[70, 85, 95]), 95);
        assert_eq!(duration_text(90 * 60_000), "1h30m");
        assert_eq!(duration_text(0), "now");
    }

    /// Which of `ticks` (whether the hub rests, minutes since the tick before) of a job ticking
    /// every 5 minutes ran `omp usage`. A read is taken to end 2 s after its tick began, as the
    /// command does, so the next tick finds it that much younger than the minutes between them.
    async fn reading_ticks(tag: &str, ticks: &[(bool, i64)]) -> Vec<usize> {
        use crate::omp::usage::Reader;
        use crate::omp::usage::tests::{VERIFIED, age};
        use crate::sys::fs::tests::{make_executable, scratch};

        let dir = scratch(tag);
        let (omp, runs) = (dir.join("omp"), dir.join("runs"));
        std::fs::write(
            &omp,
            format!(
                "#!/bin/sh\necho run >> '{}'\nprintf '%s' '{VERIFIED}'\n",
                runs.display()
            ),
        )
        .unwrap();
        make_executable(&omp);
        let count = || std::fs::read_to_string(&runs).map_or(0, |s| s.lines().count());
        let reader = Reader::default();
        let mut reading = Vec::new();
        for (n, &(resting, minutes)) in ticks.iter().enumerate() {
            age(&reader, minutes * 60_000);
            let before = count();
            let took = 2_000;
            let read = reader
                .read_within(Some(&omp), reuse_ms(resting, Duration::from_mins(5)))
                .await;
            assert!(read.error.is_none(), "{:?}", read.error);
            if count() > before {
                reading.push(n);
                age(&reader, -took);
            }
        }
        reading
    }

    /// While the hub rests a scheduled tick reads once its last read is 15 minutes old; while it
    /// is active every 5-minute tick reads; once it wakes, a read 6 minutes old is read again on the
    /// next tick.
    #[tokio::test]
    async fn reads_are_15_minutes_apart_only_while_the_hub_rests() {
        let resting = [
            (true, 0),
            (true, 5),
            (true, 5),
            (true, 5),
            (true, 5),
            (true, 5),
            (true, 5),
        ];
        assert_eq!(reading_ticks("quota-resting", &resting).await, [0, 3, 6]);
        let active = [(false, 0), (false, 5), (false, 5), (false, 5)];
        assert_eq!(reading_ticks("quota-active", &active).await, [0, 1, 2, 3]);
        let wakes = [(true, 0), (true, 5), (false, 1)];
        assert_eq!(reading_ticks("quota-wakes", &wakes).await, [0, 2]);
    }
}
