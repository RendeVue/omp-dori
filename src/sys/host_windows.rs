//! Native Windows pressure metrics.

use std::path::Path;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use winsafe::{GetDiskFreeSpaceEx, GetSystemTimes, GlobalMemoryStatusEx, HPROCESS};

use super::{Cpu, Disk, HostError, Memory, ProcessMemory};

pub(crate) async fn memory() -> Result<Memory, HostError> {
    let status = GlobalMemoryStatusEx()
        .map_err(|e| HostError::Read(format!("GlobalMemoryStatusEx: {e}")))?;
    Ok(Memory {
        total: status.ullTotalPhys,
        available: status.ullAvailPhys,
        ..Memory::default()
    })
}

/// Cumulative processor times in 100 ns ticks. On machines with more than 64 logical processors
/// Windows reports the calling thread's primary processor group.
struct Times {
    idle: u64,
    kernel: u64,
    user: u64,
}

impl Times {
    fn read() -> Option<Self> {
        let (idle, kernel, user) = GetSystemTimes().ok()?;
        Some(Self {
            idle: idle.into(),
            kernel: kernel.into(),
            user: user.into(),
        })
    }

    fn busy_since(&self, start: &Self) -> Option<f64> {
        // Windows includes idle time in kernel time. Subtract counters before converting to
        // floating point, and leave stalled or inconsistent counters unknown.
        let idle = self.idle.checked_sub(start.idle)?;
        let kernel = self.kernel.checked_sub(start.kernel)?;
        let user = self.user.checked_sub(start.user)?;
        let total = kernel.checked_add(user)?;
        let busy = kernel.checked_sub(idle)?.checked_add(user)?;
        let elapsed = Duration::from_nanos(total.checked_mul(100)?);
        let working = Duration::from_nanos(busy.checked_mul(100)?);
        (!elapsed.is_zero()).then(|| working.div_duration_f64(elapsed) * 100.0)
    }
}

/// Sample only on demand. A burst of status requests shares a single short interval, including
/// the first request after startup; there is no background poll or lifetime average.
pub(crate) async fn cpu() -> Cpu {
    static LAST: Mutex<Option<(Instant, Option<f64>)>> = Mutex::const_new(None);
    let mut last = LAST.lock().await;
    let busy_percent = match *last {
        Some((at, value)) if at.elapsed() < Duration::from_secs(1) => value,
        _ => {
            // Keep both reads on one native thread so they cover the same processor group,
            // without holding up an async executor thread during the measurement.
            let value = tokio::task::spawn_blocking(|| {
                let start = Times::read()?;
                std::thread::sleep(Duration::from_millis(100));
                Times::read()?.busy_since(&start)
            })
            .await
            .ok()
            .flatten();
            *last = Some((Instant::now(), value));
            value
        }
    };
    Cpu {
        load: None,
        busy_percent,
    }
}

/// Working set and private commit from the same snapshot. Only the former is resident memory.
pub(crate) async fn process_memory() -> ProcessMemory {
    let Ok(counters) = HPROCESS::GetCurrentProcess().GetProcessMemoryInfo() else {
        return ProcessMemory::default();
    };
    ProcessMemory {
        rss: u64::try_from(counters.WorkingSetSize).ok(),
        anon: None,
        private_commit: u64::try_from(counters.PrivateUsage).ok(),
    }
}

/// Available and total space on the volume of an existing directory or file, at caller quotas.
pub(crate) fn disk(path: &Path) -> Result<Disk, HostError> {
    let path = std::fs::canonicalize(path)
        .map_err(|e| HostError::Read(format!("{}: {e}", path.display())))?;
    let info = std::fs::metadata(&path)
        .map_err(|e| HostError::Read(format!("{}: {e}", path.display())))?;
    let dir = if info.is_dir() {
        path.as_path()
    } else {
        path.parent()
            .ok_or_else(|| HostError::Read("disk path has no parent".into()))?
    };
    let dir = dir
        .to_str()
        .ok_or_else(|| HostError::Read("disk path is not valid Unicode".into()))?;
    let mut total = 0;
    let mut available = 0;
    GetDiskFreeSpaceEx(Some(dir), Some(&mut available), Some(&mut total), None)
        .map_err(|e| HostError::Read(format!("GetDiskFreeSpaceEx({dir}): {e}")))?;
    Ok(Disk { total, available })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_time_counts_idle_once_and_rejects_invalid_intervals() {
        let start = Times {
            idle: 300,
            kernel: 400,
            user: 100,
        };
        let busy = |idle, kernel, user| Times { idle, kernel, user }.busy_since(&start);
        assert_eq!(busy(340, 460, 120), Some(50.0));
        assert_eq!(busy(380, 480, 100), Some(0.0));
        assert_eq!(busy(300, 400, 180), Some(100.0));
        assert_eq!(busy(300, 400, 100), None);
        assert_eq!(busy(299, 460, 120), None);
        assert_eq!(busy(370, 460, 120), None);
    }

    #[tokio::test]
    async fn reports_native_cpu_memory_and_disk_space() {
        let memory = memory().await.unwrap();
        assert!(memory.total > 0 && memory.available <= memory.total);
        let process = process_memory().await;
        assert!(process.rss.unwrap() > 0);
        assert!(process.private_commit.unwrap() > 0);
        assert_eq!(process.anon, None);
        let (first, second) = tokio::join!(cpu(), cpu());
        assert_eq!(first.load, None);
        assert!((0.0..=100.0).contains(&first.busy_percent.unwrap()));
        assert_eq!(first.busy_percent, second.busy_percent);
        let dir = crate::sys::fs::tests::scratch("windows-host");
        let file = dir.join("space");
        std::fs::write(&file, "test").unwrap();
        let on_dir = disk(&dir).unwrap();
        let on_file = disk(&file).unwrap();
        assert_eq!(on_dir.total, on_file.total);
        assert!(on_file.total > 0 && on_file.available <= on_file.total);
        assert!(disk(&dir.join("missing")).is_err());
    }
}
