//! Host readers (HOST req. 101): memory, disk and the hub's own resident memory on Linux, macOS
//! and Windows. CPU figures are Unix load averages or Windows busy time. macOS memory and load
//! are read through `sysctl`; only the status page's own-RSS figure runs one bounded `ps` call.
//! Container headroom reads cgroups, so it and its parsers exist on Linux only.

use std::fmt;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

/// Host memory figures in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Memory {
    pub(crate) total: u64,
    pub(crate) available: u64,
    /// Tightest cgroup memory limit visible to this process (Linux).
    pub(crate) cgroup_limit: Option<u64>,
    /// Memory charged to that cgroup (Linux).
    pub(crate) cgroup_used: Option<u64>,
    /// Kernel memory level in percent (macOS `kern.memorystatus_level`).
    pub(crate) level_percent: Option<u8>,
}

/// Load averages and the number of usable cores.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct Load {
    pub(crate) one: f64,
    pub(crate) five: f64,
    pub(crate) fifteen: f64,
    pub(crate) cores: usize,
}

/// The native CPU metric. Busy time is a share of processor time, not a run-queue length.
pub(crate) struct Cpu {
    pub(crate) load: Option<Load>,
    pub(crate) busy_percent: Option<f64>,
}

/// Process memory in bytes. Private commit can include nonresident pages.
#[derive(Default)]
pub(crate) struct ProcessMemory {
    pub(crate) rss: Option<u64>,
    pub(crate) anon: Option<u64>,
    pub(crate) private_commit: Option<u64>,
}

/// Space on the file system holding a path, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Disk {
    pub(crate) total: u64,
    pub(crate) available: u64,
}

/// A host value could not be read.
#[derive(Debug)]
pub(crate) enum HostError {
    Read(String),
    Parse(&'static str),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "read failed: {e}"),
            Self::Parse(what) => write!(f, "unexpected {what} format"),
        }
    }
}

/// Bound for the macOS helper calls.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const HELPER_TIMEOUT: Duration = Duration::from_secs(2);

/// Space on the file system that holds `path`.
#[cfg(unix)]
pub(crate) fn disk(path: &Path) -> Result<Disk, HostError> {
    let s = rustix::fs::statvfs(path).map_err(|e| HostError::Read(e.to_string()))?;
    let unit = if s.f_frsize > 0 {
        s.f_frsize
    } else {
        s.f_bsize
    };
    Ok(Disk {
        total: s.f_blocks.saturating_mul(unit),
        available: s.f_bavail.saturating_mul(unit),
    })
}

#[cfg(unix)]
fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// Parses `/proc/meminfo`: `MemTotal` and `MemAvailable`, in KiB.
#[cfg(target_os = "linux")]
pub(crate) fn parse_meminfo(text: &str) -> Result<(u64, u64), HostError> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|rest| rest.trim_start_matches(':').split_whitespace().next())
            .and_then(|n| n.parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
    };
    match (field("MemTotal"), field("MemAvailable")) {
        (Some(total), Some(available)) => Ok((total, available)),
        _ => Err(HostError::Parse("meminfo")),
    }
}

/// Parses `/proc/loadavg`.
#[cfg(target_os = "linux")]
pub(crate) fn parse_loadavg(text: &str) -> Result<(f64, f64, f64), HostError> {
    let mut nums = text.split_whitespace().map(str::parse::<f64>);
    match (nums.next(), nums.next(), nums.next()) {
        (Some(Ok(a)), Some(Ok(b)), Some(Ok(c)))
            if a.is_finite() && b.is_finite() && c.is_finite() =>
        {
            Ok((a, b, c))
        }
        _ => Err(HostError::Parse("load average")),
    }
}

/// Parses the cgroup v2 path from `/proc/self/cgroup` (`0::/path`).
#[cfg(target_os = "linux")]
pub(crate) fn parse_cgroup_path(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix("0::"))
}

/// Parses `memory.max`; `max` means no limit.
#[cfg(target_os = "linux")]
pub(crate) fn parse_cgroup_limit(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// v1 limits at or above this mean "no limit".
#[cfg(target_os = "linux")]
const V1_UNLIMITED: u64 = 1 << 60;

/// Headroom in per cent of `limit` (LANE req. 19): limit minus usage plus clean reclaimable page
/// cache. Reclaimable is file cache minus shared, mapped, dirty and writeback pages, never below zero
/// or above usage. `v2` selects the `memory.stat` field names.
#[cfg(target_os = "linux")]
#[allow(clippy::cast_precision_loss)]
pub(crate) fn headroom_percent(limit: u64, usage: u64, stat: &str, v2: bool) -> f64 {
    let field = |name: &str| {
        stat.lines()
            .find_map(|l| {
                l.strip_prefix(name)?
                    .strip_prefix(' ')?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
    };
    let (file, shared, mapped) = if v2 {
        (field("file"), field("shmem"), field("file_mapped"))
    } else {
        (field("cache"), field("shmem"), field("mapped_file"))
    };
    let (dirty, writeback) = if v2 {
        (field("file_dirty"), field("file_writeback"))
    } else {
        (field("dirty"), field("writeback"))
    };
    let reclaimable = file
        .saturating_sub(shared)
        .saturating_sub(mapped)
        .saturating_sub(dirty)
        .saturating_sub(writeback)
        .min(usage);
    let free = limit.saturating_sub(usage - reclaimable);
    if limit == 0 {
        return 0.0;
    }
    free as f64 / limit as f64 * 100.0
}

/// A cgroup limit value; `max` and v1's huge sentinel mean no limit.
#[cfg(target_os = "linux")]
fn limit_value(text: &str) -> Option<u64> {
    parse_cgroup_limit(text).filter(|n| *n < V1_UNLIMITED)
}

/// Container memory headroom in per cent: the smallest over every visible cgroup level, hard and
/// soft (high) limits alike. `Ok(None)` when no limit applies; an error when a path contains `..`
/// or a control file cannot be read. Linux only: cgroups do not exist elsewhere.
#[cfg(target_os = "linux")]
pub(crate) fn headroom() -> Result<Option<f64>, HostError> {
    let text = std::fs::read_to_string("/proc/self/cgroup")
        .map_err(|e| HostError::Read(format!("/proc/self/cgroup: {e}")))?;
    let (root, rel, v2) = match parse_cgroup_path(&text) {
        Some(rel) => ("/sys/fs/cgroup".to_string(), rel.to_string(), true),
        None => match text.lines().find_map(|l| {
            let mut parts = l.splitn(3, ':');
            let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
            controllers
                .split(',')
                .any(|c| c == "memory")
                .then(|| path.to_string())
        }) {
            Some(rel) => ("/sys/fs/cgroup/memory".to_string(), rel, false),
            None => return Ok(None),
        },
    };
    if rel.split('/').any(|p| p == "..") {
        return Err(HostError::Parse("cgroup path"));
    }
    cgroup_headroom(Path::new(&root), &rel, v2)
}

#[cfg(target_os = "linux")]
fn cgroup_headroom(root: &Path, rel: &str, v2: bool) -> Result<Option<f64>, HostError> {
    let (limits, usage_file): (&[&str], &str) = if v2 {
        (&["memory.max", "memory.high"], "memory.current")
    } else {
        (
            &["memory.limit_in_bytes", "memory.soft_limit_in_bytes"],
            "memory.usage_in_bytes",
        )
    };
    let read = |p: &std::path::Path| match std::fs::read_to_string(p) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(HostError::Read(format!("{}: {e}", p.display()))),
    };
    let mut dir = Some(root.join(rel.trim_start_matches('/')));
    let mut lowest: Option<f64> = None;
    while let Some(d) = dir.filter(|d| d.starts_with(root)) {
        // Only read usage and stat for a finite limit, then share that sample at this level.
        let mut sample = None;
        for name in limits {
            let Some(limit) = read(&d.join(name))?.as_deref().and_then(limit_value) else {
                continue;
            };
            let (usage, stat) = if let Some(value) = &sample {
                value
            } else {
                let usage = read(&d.join(usage_file))?
                    .and_then(|t| t.trim().parse::<u64>().ok())
                    .ok_or(HostError::Parse("cgroup usage"))?;
                let stat =
                    read(&d.join("memory.stat"))?.ok_or(HostError::Parse("cgroup memory.stat"))?;
                &*sample.insert((usage, stat))
            };
            let share = headroom_percent(limit, *usage, stat, v2);
            lowest = Some(lowest.map_or(share, |l: f64| l.min(share)));
        }
        dir = d.parent().map(std::path::Path::to_path_buf);
    }
    Ok(lowest)
}

/// Parses `ps -o rss=` output in KiB.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_ps_rss(text: &str) -> Result<u64, HostError> {
    text.trim()
        .parse::<u64>()
        .map(|k| k.saturating_mul(1024))
        .map_err(|_| HostError::Parse("ps rss"))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{
        HostError, Load, Memory, cores, parse_cgroup_limit, parse_cgroup_path, parse_loadavg,
        parse_meminfo,
    };
    use std::path::PathBuf;

    fn read(path: &str) -> Result<String, HostError> {
        std::fs::read_to_string(path).map_err(|e| HostError::Read(format!("{path}: {e}")))
    }

    pub(crate) async fn memory() -> Result<Memory, HostError> {
        let (total, available) = parse_meminfo(&read("/proc/meminfo")?)?;
        let mut memory = Memory {
            total,
            available,
            ..Memory::default()
        };
        if let Ok(text) = read("/proc/self/cgroup")
            && let Some(rel) = parse_cgroup_path(&text)
        {
            let own = PathBuf::from("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
            memory.cgroup_used = std::fs::read_to_string(own.join("memory.current"))
                .ok()
                .and_then(|t| t.trim().parse().ok());
            let mut dir = Some(own.as_path());
            while let Some(d) = dir.filter(|d| d.starts_with("/sys/fs/cgroup")) {
                if let Some(limit) = std::fs::read_to_string(d.join("memory.max"))
                    .ok()
                    .as_deref()
                    .and_then(parse_cgroup_limit)
                {
                    memory.cgroup_limit =
                        Some(memory.cgroup_limit.map_or(limit, |l: u64| l.min(limit)));
                }
                dir = d.parent();
            }
        }
        Ok(memory)
    }

    pub(super) fn load() -> Result<Load, HostError> {
        let (one, five, fifteen) = parse_loadavg(&read("/proc/loadavg")?)?;
        Ok(Load {
            one,
            five,
            fifteen,
            cores: cores(),
        })
    }

    /// One `kB` figure of `/proc/self/status`, in bytes.
    fn own(field: &'static str) -> Result<u64, HostError> {
        read("/proc/self/status")?
            .lines()
            .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kib| kib.parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
            .ok_or(HostError::Parse(field))
    }

    pub(crate) fn process_memory() -> std::future::Ready<super::ProcessMemory> {
        std::future::ready(super::ProcessMemory {
            rss: own("VmRSS").ok(),
            anon: own("RssAnon").ok(),
            private_commit: None,
        })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{HELPER_TIMEOUT, HostError, Load, Memory, cores, parse_ps_rss};
    use crate::sys::command::{KILL_GRACE, Output, Spec, run};
    use sysctl::{Ctl, CtlValue, Sysctl};

    async fn helper(argv: &[&str]) -> Result<String, HostError> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_string()).collect();
        let spec = Spec {
            argv: &argv,
            cwd: None,
            env: &[],
            timeout: HELPER_TIMEOUT,
            kill_grace: KILL_GRACE,
            output_cap: 4096,
            output: Output::Capture,
        };
        let done = run(&spec)
            .await
            .map_err(|e| HostError::Read(e.to_string()))?;
        if !done.success() {
            return Err(HostError::Read(format!("{} failed", argv.join(" "))));
        }
        String::from_utf8(done.stdout).map_err(|_| HostError::Parse("helper output"))
    }

    fn ctl(name: &str) -> Result<CtlValue, HostError> {
        Ctl::new(name)
            .and_then(|c| c.value())
            .map_err(|e| HostError::Read(format!("sysctl {name}: {e}")))
    }

    /// One integer sysctl, whatever width the kernel declares for it.
    pub(super) fn number(name: &str) -> Result<u64, HostError> {
        match ctl(name)? {
            CtlValue::Int(n) | CtlValue::S32(n) => u64::try_from(n).ok(),
            CtlValue::Uint(n) | CtlValue::U32(n) => Some(u64::from(n)),
            CtlValue::Long(n) | CtlValue::S64(n) => u64::try_from(n).ok(),
            CtlValue::Ulong(n) | CtlValue::U64(n) => Some(n),
            _ => None,
        }
        .ok_or(HostError::Parse("sysctl number"))
    }

    /// Decodes `struct loadavg { fixpt_t ldavg[3]; long fscale; }`: three `u32` fixed-point values,
    /// then the 64-bit scale at byte 16 on both 64-bit macOS targets.
    pub(super) fn loadavg(raw: &[u8]) -> Result<(f64, f64, f64), HostError> {
        let word = |at: usize| {
            raw.get(at..at + 4)
                .and_then(|b| b.try_into().ok())
                .map(|b| f64::from(u32::from_ne_bytes(b)))
        };
        let scale = raw
            .get(16..24)
            .and_then(|b| b.try_into().ok())
            .and_then(|b| u32::try_from(i64::from_ne_bytes(b)).ok())
            .filter(|s| *s > 0)
            .map(f64::from);
        match (word(0), word(4), word(8), scale) {
            (Some(a), Some(b), Some(c), Some(s)) => Ok((a / s, b / s, c / s)),
            _ => Err(HostError::Parse("vm.loadavg")),
        }
    }

    /// Free memory follows the kernel's memory level, falling back to free pages.
    pub(crate) async fn memory() -> Result<Memory, HostError> {
        let total = number("hw.memsize")?;
        let level = number("kern.memorystatus_level")
            .ok()
            .and_then(|l| u8::try_from(l).ok())
            .filter(|l| *l <= 100);
        let available = match level {
            Some(pct) => total / 100 * u64::from(pct),
            None => number("vm.page_free_count")?.saturating_mul(number("vm.pagesize")?),
        };
        Ok(Memory {
            total,
            available,
            level_percent: level,
            ..Memory::default()
        })
    }

    pub(super) fn load() -> Result<Load, HostError> {
        let CtlValue::Struct(raw) = ctl("vm.loadavg")? else {
            return Err(HostError::Parse("vm.loadavg"));
        };
        let (one, five, fifteen) = loadavg(&raw)?;
        Ok(Load {
            one,
            five,
            fifteen,
            cores: cores(),
        })
    }

    /// macOS does not tell the two parts of the resident memory apart through `ps`.
    pub(crate) async fn process_memory() -> super::ProcessMemory {
        let pid = std::process::id().to_string();
        let rss = helper(&["/bin/ps", "-o", "rss=", "-p", &pid])
            .await
            .and_then(|raw| parse_ps_rss(&raw))
            .ok();
        super::ProcessMemory {
            rss,
            ..Default::default()
        }
    }
}

#[cfg(windows)]
#[path = "host_windows.rs"]
mod platform;
#[cfg(windows)]
pub(crate) use platform::{cpu, disk};
pub(crate) use platform::{memory, process_memory};

#[cfg(unix)]
pub(crate) fn cpu() -> std::future::Ready<Cpu> {
    std::future::ready(Cpu {
        load: platform::load().ok(),
        busy_percent: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_linux_formats() {
        let meminfo = "MemTotal:       16000000 kB\nMemFree:  1 kB\nMemAvailable:    8000000 kB\n";
        assert_eq!(
            parse_meminfo(meminfo).unwrap(),
            (16_000_000 * 1024, 8_000_000 * 1024)
        );
        assert!(parse_meminfo("MemTotal: 1 kB\n").is_err());
        assert_eq!(
            parse_cgroup_path("0::/user.slice/x.scope\n"),
            Some("/user.slice/x.scope")
        );
        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("1048576\n"), Some(1_048_576));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_checks_each_limit_and_level() {
        use std::fs;

        for (v2, hard, soft, usage, cache, unlimited) in [
            (
                true,
                "memory.max",
                "memory.high",
                "memory.current",
                "file",
                "max",
            ),
            (
                false,
                "memory.limit_in_bytes",
                "memory.soft_limit_in_bytes",
                "memory.usage_in_bytes",
                "cache",
                "9223372036854771712",
            ),
        ] {
            let root = crate::sys::fs::tests::scratch("headroom");
            let child = root.join("child");
            fs::create_dir(&child).unwrap();
            let headroom = || cgroup_headroom(&root, "/child", v2);
            fs::write(child.join(hard), unlimited).unwrap();
            fs::write(child.join(soft), unlimited).unwrap();
            assert_eq!(headroom().unwrap(), None);

            fs::write(child.join(hard), "1000").unwrap();
            fs::remove_file(child.join(soft)).unwrap();
            fs::create_dir(child.join(soft)).unwrap();
            // The hard limit requires a sample before the unreadable soft limit is encountered.
            assert!(matches!(headroom(), Err(HostError::Parse("cgroup usage"))));
            fs::write(child.join(usage), "1200").unwrap();
            assert!(matches!(
                headroom(),
                Err(HostError::Parse("cgroup memory.stat"))
            ));
            fs::write(child.join("memory.stat"), format!("{cache} 250\n")).unwrap();
            assert!(matches!(headroom(), Err(HostError::Read(_))));

            fs::remove_dir(child.join(soft)).unwrap();
            fs::write(child.join(soft), "500").unwrap();
            fs::write(child.join(usage), "400").unwrap();
            assert_eq!(headroom().unwrap(), Some(70.0));
            fs::write(child.join(usage), "500").unwrap();
            fs::write(child.join("memory.stat"), format!("{cache} 0\n")).unwrap();
            assert_eq!(headroom().unwrap(), Some(0.0));

            fs::write(child.join(hard), unlimited).unwrap();
            fs::write(child.join(usage), "250").unwrap();
            assert_eq!(headroom().unwrap(), Some(50.0));
            fs::write(root.join(hard), "1000").unwrap();
            fs::write(root.join(usage), "1000").unwrap();
            fs::write(root.join("memory.stat"), format!("{cache} 0\n")).unwrap();
            assert_eq!(headroom().unwrap(), Some(0.0));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_load_averages() {
        assert_eq!(
            parse_loadavg("0.50 1.25 2.00 1/300 4242\n").unwrap(),
            (0.5, 1.25, 2.0)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reclaimable_cache_must_first_cover_usage_above_the_limit() {
        for (v2, stat) in [(true, "file 250\n"), (false, "cache 250\n")] {
            assert_eq!(headroom_percent(1000, 1200, stat, v2), 5.0);
            assert_eq!(headroom_percent(500, 1200, stat, v2), 0.0);
        }
    }

    #[test]
    fn parses_ps_rss() {
        assert_eq!(parse_ps_rss("  2048\n").unwrap(), 2048 * 1024);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn decodes_macos_loadavg() {
        let mut raw = Vec::new();
        for word in [2048_u32, 3072, 1024, 0] {
            raw.extend_from_slice(&word.to_ne_bytes());
        }
        raw.extend_from_slice(&2048_i64.to_ne_bytes());
        assert_eq!(platform::loadavg(&raw).unwrap(), (1.0, 1.5, 0.5));
        assert!(platform::loadavg(&raw[..20]).is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_kernel_reads_are_sane() {
        let m = memory().await.unwrap();
        assert!(m.total > 0 && m.available <= m.total);
        assert!(m.level_percent.is_some_and(|l| l <= 100));
        assert!(platform::number("vm.pagesize").unwrap() > 0);
        assert!(platform::number("vm.page_free_count").is_ok());
        let l = cpu().await.load.unwrap();
        assert!(
            [l.one, l.five, l.fifteen]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.0)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_readers_answer() {
        let m = memory().await.unwrap();
        assert!(m.total > 0 && m.available <= m.total);
        let cpu = cpu().await;
        assert!(cpu.load.unwrap().cores >= 1);
        assert!(cpu.busy_percent.is_none());
        let process = process_memory().await;
        let resident = process.rss.unwrap();
        assert!(resident > 0);
        assert!(process.private_commit.is_none());
        if cfg!(target_os = "linux") {
            // A running program always has pages of its own file resident beside its data.
            let anon = process.anon.unwrap();
            assert!(anon > 0 && anon < resident, "{anon} of {resident}");
        }
        assert!(disk(Path::new("/")).unwrap().total > 0);
    }
}
