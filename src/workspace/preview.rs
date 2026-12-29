//! One permission covers one local fetch. Check headroom on the query worker,
//! after waiting for the connection, never on the UI thread.

use super::board_data::LIMIT;
use std::sync::atomic::{AtomicU64, Ordering};

const MIB: u64 = 1024 * 1024;
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

// Allow for the encoded data, driver buffers, offsets, both copies during
// capture and chart projections. This is a planning estimate, not a heap cap.
pub(super) fn estimate_mib(rows: usize) -> u64 {
    32 + (rows as u64 * 2048).div_ceil(MIB)
}

pub(super) struct Reservation(u64);

impl Reservation {
    pub(super) fn try_new(rows: usize) -> Option<Self> {
        let bytes = estimate_mib(rows) * MIB;
        let available = available()?;
        // Concurrent read lanes must not each promise the same free memory.
        IN_FLIGHT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |other| {
                fits(available, other, bytes).then(|| other + bytes)
            })
            .ok()?;
        Some(Self(bytes))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(self.0, Ordering::Relaxed);
    }
}

fn fits(available: u64, other: u64, bytes: u64) -> bool {
    // Leave the larger of half the available memory and 256 MiB for the
    // rest of the application, other programs and in-flight driver batches.
    available.saturating_sub(other).saturating_sub(bytes) >= (256 * MIB).max(available / 2)
}

pub(super) fn limit(requested: usize, reserved: bool) -> usize {
    if reserved {
        requested
    } else {
        requested.min(LIMIT)
    }
}

#[cfg(target_os = "linux")]
fn available() -> Option<u64> {
    use std::{fs, path::Path};
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let mut bytes = meminfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })?
        .checked_mul(1024)?;
    // The host figure can substantially exceed a container's allowance.
    let root = Path::new("/sys/fs/cgroup");
    let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':');
        let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        let (base, cap, used) = if controllers.is_empty() {
            (root.to_owned(), "memory.max", "memory.current")
        } else if controllers.split(',').any(|c| c == "memory") {
            (
                root.join("memory"),
                "memory.limit_in_bytes",
                "memory.usage_in_bytes",
            )
        } else {
            continue;
        };
        let path = path.trim_start_matches('/');
        let dir = if path.split('/').any(|p| p == "..") {
            base.clone()
        } else {
            base.join(path)
        };
        for parent in dir.ancestors().take_while(|p| p.starts_with(&base)) {
            let limit = match fs::read_to_string(parent.join(cap)) {
                Ok(s) if s.trim() == "max" => continue,
                Ok(s) => s.trim().parse::<u64>().ok()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            let current = fs::read_to_string(parent.join(used))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            bytes = bytes.min(limit.saturating_sub(current));
        }
    }
    Some(bytes)
}

#[cfg(target_os = "macos")]
fn available() -> Option<u64> {
    // Retain one host send right for this process instead of leaking one per read.
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::uninit();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the count describes this exact buffer. Only read it on full success.
    unsafe {
        let host = *HOST.get_or_init(|| libc::mach_host_self());
        if libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        ) != libc::KERN_SUCCESS
            || count != libc::HOST_VM_INFO64_COUNT
        {
            return None;
        }
        let stats = stats.assume_init();
        let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count) / 2;
        pages.checked_mul(u64::try_from(libc::sysconf(libc::_SC_PAGESIZE)).ok()?)
    }
}

// The local MCP transport is Unix-only. Unknown capacity never grants an increase.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn available() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_headroom_accounts_for_concurrent_reads_and_unknown_capacity() {
        let need = estimate_mib(100_000) * MIB;
        assert!(fits(512 * MIB, 0, need));
        assert!(!fits(512 * MIB, need, need));
        assert!(!fits(256 * MIB, 0, need));
        assert_eq!(limit(100_000, false), LIMIT);
        assert_eq!(limit(100_000, true), 100_000);
        assert_eq!(limit(50, false), 50);
    }
}
