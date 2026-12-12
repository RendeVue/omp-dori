//! The host sampler (LANE-08, LANE-09, WS-36). Each tick the pressure job keeps in its memory
//! whether free memory or free disk is low (`host`/`low`: `disk`, `memory` or both). The health job
//! reports a low host once and its end once; without an enabled health job the pressure job does,
//! to its own destinations. The panel shows the numbers. Pressure does not gate session starts.

use std::path::{Path, PathBuf};

use super::Tick;
use crate::config::owner::{DISK_CLEAR_MARGIN_GB, MEMORY_CLEAR_MARGIN, Pressure};
use crate::config::{Owner, Work};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::sys::host;

/// Container memory headroom.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) enum Headroom {
    /// Could not be read.
    #[default]
    Unknown,
    /// No container limit applies.
    NoLimit,
    /// Headroom under the limit, in per cent (cgroups: Linux only).
    #[cfg(target_os = "linux")]
    Percent(f64),
}

/// One sample of the host. `None` means unknown.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Sample {
    /// One-minute load per core, in per cent: shown on the panel, never judged.
    pub(crate) load_percent: Option<f64>,
    /// Windows processor time spent busy, in per cent. Also for display only.
    pub(crate) cpu_busy_percent: Option<f64>,
    /// Free memory share in per cent (available/total, or the kernel's memory level on macOS).
    pub(crate) memory_free_percent: Option<f64>,
    pub(crate) headroom: Headroom,
    pub(crate) disk_free_gb: Option<f64>,
}

/// For display only, add the native CPU figure to the pressure readings.
pub(crate) async fn sample(disk_path: &Path) -> Sample {
    let cpu = host::cpu().await;
    Sample {
        load_percent: cpu.load.map(|l| crate::proto::HostLoad::from(l).percent()),
        cpu_busy_percent: cpu.busy_percent,
        ..resources(disk_path).await
    }
}

/// The pressure job itself needs no CPU sampling interval.
async fn resources(disk_path: &Path) -> Sample {
    use crate::proto::{HostDisk, HostMemory};
    let memory_free_percent = host::memory()
        .await
        .ok()
        .and_then(|m| HostMemory::from(m).free_percent());
    let disk_free_gb = host::disk(disk_path)
        .ok()
        .map(|d| HostDisk::from(d).free_gb());
    Sample {
        memory_free_percent,
        headroom: headroom(),
        disk_free_gb,
        ..Sample::default()
    }
}

/// Container memory headroom (LANE req. 19); an unreadable cgroup is unknown, not "no limit".
#[cfg(target_os = "linux")]
fn headroom() -> Headroom {
    match host::headroom() {
        Ok(Some(h)) => Headroom::Percent(h),
        Ok(None) => Headroom::NoLimit,
        Err(_) => Headroom::Unknown,
    }
}

/// Container memory headroom: cgroups exist on Linux only, so no container limit applies.
#[cfg(not(target_os = "linux"))]
const fn headroom() -> Headroom {
    Headroom::NoLimit
}

/// The file system the disk check reads: the configured path, else home, else the root.
pub(crate) fn disk_path(p: &Pressure) -> PathBuf {
    p.disk_path.clone().unwrap_or_else(|| {
        #[cfg(unix)]
        let home = std::env::var_os("HOME").map(PathBuf::from);
        #[cfg(windows)]
        let home = std::env::home_dir();
        home.unwrap_or_else(|| PathBuf::from("/"))
    })
}

pub(super) async fn tick(t: &mut Tick<'_>, p: &Pressure) -> Result<(), String> {
    let s = resources(&disk_path(p)).await;
    let health = t
        .ctx
        .config()
        .jobs
        .values()
        .any(|j| j.enabled && matches!(j.work, Work::Owner(Owner::Health(_))));
    evaluate(t, p, &s, health);
    Ok(())
}

/// What is low on the host, kept in the job's memory (`host`/`low`) as `disk,memory`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Low {
    /// Free disk below `min_free_disk_gb`, or unknown.
    pub(crate) disk: bool,
    /// Free memory or container headroom below `min_free_memory`, or unknown.
    pub(crate) memory: bool,
}

impl Low {
    /// What `s` is low on. What `was` low stays low until it rises a margin above its line, so a
    /// value near a line cannot flip it every tick.
    pub(crate) fn of(s: &Sample, p: &Pressure, was: Self) -> Self {
        // The margin never lifts the clearing line past 100%: a high floor clears halfway up.
        let floor = f64::from(p.min_free_memory);
        let memory_line = floor
            + if was.memory {
                MEMORY_CLEAR_MARGIN.min((100.0 - floor) / 2.0)
            } else {
                0.0
            };
        let headroom = match s.headroom {
            #[cfg(target_os = "linux")]
            Headroom::Percent(h) => h < memory_line,
            Headroom::NoLimit => false,
            Headroom::Unknown => true,
        };
        #[allow(clippy::cast_precision_loss)]
        let disk_line =
            p.min_free_disk_gb as f64 + if was.disk { DISK_CLEAR_MARGIN_GB } else { 0.0 };
        Self {
            disk: s.disk_free_gb.is_none_or(|d| d < disk_line),
            memory: headroom || s.memory_free_percent.is_none_or(|m| m < memory_line),
        }
    }

    pub(crate) const fn any(self) -> bool {
        self.disk || self.memory
    }

    pub(crate) fn name(self) -> String {
        [(self.disk, "disk"), (self.memory, "memory")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, n)| *n)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub(crate) fn parse(text: &str) -> Self {
        let has = |n: &str| text.split(',').any(|c| c.trim() == n);
        Self {
            disk: has("disk"),
            memory: has("memory"),
        }
    }
}

/// Keeps what is low. A low host is told by the enabled health job; without one, this job tells it
/// itself to its own destinations, once when it turns low and once when it clears, as before 0.2.11.
/// An alert 0.2.10 left open (`host`/`alert` = `1`) is closed once the host is fine.
fn evaluate(t: &mut Tick<'_>, p: &Pressure, s: &Sample, health: bool) {
    let was = t.memory.get("host", "low").map_or_default(Low::parse);
    let low = Low::of(s, p, was);
    if low.any() {
        t.memory.transition("host", "low", &low.name());
    } else {
        t.memory.clear("host", "low");
    }
    let told = t.memory.get("host", "alert") == Some("1");
    if health {
        if told {
            t.memory.clear("host", "alert");
            if !low.any() {
                t.emit(Emit::new(
                    EventKind::HostCleared,
                    Severity::Info,
                    false,
                    "host",
                ));
            }
        }
    } else if low.any() && !told {
        t.memory.transition("host", "alert", "1");
        t.emit(
            Emit::new(EventKind::HostLow, Severity::Warning, true, "host")
                .with("cause", low.name())
                .with("detail", super::health::host_detail(low, p)),
        );
    } else if !low.any() && told {
        t.memory.clear("host", "alert");
        t.emit(Emit::new(
            EventKind::HostCleared,
            Severity::Info,
            false,
            "host",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::memory::Memory;
    use crate::jobs::tests::ctx_with;

    fn limits() -> Pressure {
        Pressure {
            min_free_memory: 12,
            min_free_disk_gb: 30,
            disk_path: None,
        }
    }

    fn good() -> Sample {
        Sample {
            load_percent: Some(40.0),
            cpu_busy_percent: None,
            memory_free_percent: Some(60.0),
            headroom: Headroom::NoLimit,
            disk_free_gb: Some(200.0),
        }
    }

    fn tick_of<'a>(ctx: &'a crate::jobs::Ctx, job: &'a crate::config::Job) -> Tick<'a> {
        Tick {
            ctx,
            job,
            dry: false,
            scheduled: true,
            first: false,
            memory: Memory::new("host", false, Vec::new()),
            emits: Vec::new(),
            now: 0,
            soft_failure: None,
        }
    }

    fn sample_at(memory: f64, disk: f64) -> Sample {
        Sample {
            memory_free_percent: Some(memory),
            disk_free_gb: Some(disk),
            load_percent: Some(900.0),
            ..good()
        }
    }

    /// The job keeps what is low and clears it only a margin above the line; load is never judged,
    /// and with a health job to tell it the job emits nothing.
    #[tokio::test]
    async fn low_memory_and_disk_are_kept_with_a_margin() {
        let (ctx, _stop, dir) = ctx_with("[jobs.host]\nkind = \"pressure\"\n", "pressure-ctx");
        let job = ctx.config().jobs.get("host").cloned().unwrap();
        let mut t = tick_of(&ctx, &job);
        let at = |t: &mut Tick<'_>, memory: f64, disk: f64| {
            evaluate(t, &limits(), &sample_at(memory, disk), true);
            t.memory.get("host", "low").map(str::to_string)
        };
        let memory_clear = 12.0 + MEMORY_CLEAR_MARGIN;
        let disk_clear = 30.0 + DISK_CLEAR_MARGIN_GB;
        assert_eq!(at(&mut t, 60.0, 200.0), None, "a busy host is not low");
        assert_eq!(at(&mut t, 9.0, 200.0).as_deref(), Some("memory"));
        assert_eq!(
            at(&mut t, memory_clear - 1.0, 200.0).as_deref(),
            Some("memory"),
            "inside the margin stays low"
        );
        assert_eq!(at(&mut t, memory_clear, 29.0).as_deref(), Some("disk"));
        assert_eq!(
            at(&mut t, 9.0, disk_clear - 1.0).as_deref(),
            Some("disk,memory")
        );
        assert_eq!(at(&mut t, memory_clear, disk_clear), None);
        assert_eq!(at(&mut t, 13.0, 31.0), None, "above the lines is not low");
        assert!(t.emits.is_empty());
        let live = sample(&dir).await;
        assert!(live.disk_free_gb.is_some());
        assert!((0.0..=100.0).contains(&live.memory_free_percent.unwrap()));
        if cfg!(windows) {
            assert!(live.load_percent.is_none());
            assert!((0.0..=100.0).contains(&live.cpu_busy_percent.unwrap()));
        } else {
            assert!(live.load_percent.unwrap() >= 0.0);
            assert!(live.cpu_busy_percent.is_none());
        }
    }

    /// Without an enabled health job the pressure job tells a low host once, with its cause, and
    /// its end once, to its own destinations.
    #[tokio::test]
    async fn alone_it_tells_a_low_host_once_and_its_end_once() {
        let (ctx, _stop, _dir) = ctx_with("[jobs.host]\nkind = \"pressure\"\n", "pressure-alone");
        let job = ctx.config().jobs.get("host").cloned().unwrap();
        let mut t = tick_of(&ctx, &job);
        let kinds = |t: &Tick<'_>| t.emits.iter().map(|e| e.kind).collect::<Vec<_>>();
        evaluate(&mut t, &limits(), &sample_at(9.0, 200.0), false);
        evaluate(&mut t, &limits(), &sample_at(8.0, 200.0), false);
        assert_eq!(kinds(&t), [EventKind::HostLow]);
        let values: Vec<(&str, &str)> = t.emits[0]
            .values
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert_eq!(
            values,
            [("cause", "memory"), ("detail", "free memory below 12%")]
        );
        evaluate(&mut t, &limits(), &sample_at(60.0, 200.0), false);
        evaluate(&mut t, &limits(), &sample_at(60.0, 200.0), false);
        assert_eq!(kinds(&t), [EventKind::HostLow, EventKind::HostCleared]);
    }

    /// An alert 0.2.10's pressure job left open closes once the host is fine, even when the health
    /// job tells low hosts now.
    #[tokio::test]
    async fn an_alert_left_open_by_the_previous_version_closes() {
        let (ctx, _stop, _dir) = ctx_with("[jobs.host]\nkind = \"pressure\"\n", "pressure-left");
        let job = ctx.config().jobs.get("host").cloned().unwrap();
        let mut t = tick_of(&ctx, &job);
        t.memory.transition("host", "alert", "1");
        evaluate(&mut t, &limits(), &sample_at(60.0, 200.0), true);
        evaluate(&mut t, &limits(), &sample_at(60.0, 200.0), true);
        let kinds: Vec<_> = t.emits.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [EventKind::HostCleared]);
        assert_eq!(t.memory.get("host", "alert"), None);
    }

    /// A high memory floor still clears below 100%: the margin shrinks to half the room left.
    #[test]
    fn a_high_memory_floor_clears_below_one_hundred() {
        let p = Pressure {
            min_free_memory: 96,
            ..limits()
        };
        let was = Low {
            disk: false,
            memory: true,
        };
        let at = |m: f64| Low::of(&sample_at(m, 200.0), &p, was).memory;
        assert!(at(97.0), "still inside the margin");
        assert!(!at(98.0), "clears at 98%");
        assert!(!at(99.5));
    }

    #[test]
    fn unknown_values_count_as_low() {
        let unknown = Sample {
            memory_free_percent: None,
            disk_free_gb: None,
            ..good()
        };
        let low = Low::of(&unknown, &limits(), Low::default());
        assert_eq!(low.name(), "disk,memory");
        assert_eq!(Low::parse(&low.name()), low);
    }
}
