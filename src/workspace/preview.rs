//! One permission covers one local fetch. Check headroom on the query worker,
//! after waiting for the connection, never on the UI thread.

use super::board_data::LIMIT;
use std::sync::atomic::{AtomicU64, Ordering};

const MIB: u64 = 1024 * 1024;
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

// Allow for the encoded data, driver buffers, offsets, both copies during
// capture and chart projections. This is a planning estimate, not a heap cap.
pub(super) fn estimate_mib(rows: usize) -> u64 {
    32 + (rows as u64).div_ceil(MIB / 2048)
}

pub(super) struct Reservation(u64);

impl Reservation {
    pub(super) fn try_new(rows: usize) -> Option<Self> {
        let bytes = estimate_mib(rows) * MIB;
        let available = available()?;
        // Concurrent read lanes must not each promise the same free memory.
        IN_FLIGHT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |other| {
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

// memory.current counts cached files too. Credit only half the inactive
// file pages after subtracting dirty pages and writeback. These counters
// are estimates taken at different instants. Never add credit for anonymous
// memory, active cache or missing counters. The host limit still applies.
#[cfg(target_os = "linux")]
fn cgroup_headroom(limit: u64, current: u64, stats: &str, v1: bool) -> u64 {
    let counter = |name: &str| {
        stats.lines().find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == name).then_some(value)?.trim().parse::<u64>().ok()
        })
    };
    let clean = if v1 {
        (
            counter("total_inactive_file"),
            counter("total_dirty"),
            counter("total_writeback"),
        )
    } else {
        (
            counter("inactive_file"),
            counter("file_dirty"),
            counter("file_writeback"),
        )
    };
    let credit = match clean {
        (Some(cache), Some(dirty), Some(writing)) if cache <= current => {
            cache.saturating_sub(dirty).saturating_sub(writing) / 2
        }
        _ => 0,
    };
    limit.saturating_sub(current - credit)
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
            let stats = fs::read_to_string(parent.join("memory.stat")).unwrap_or_default();
            bytes = bytes.min(cgroup_headroom(
                limit,
                current,
                &stats,
                !controllers.is_empty(),
            ));
        }
    }
    Some(bytes)
}

#[cfg(target_os = "macos")]
fn available() -> Option<u64> {
    // Retain one host send right for this process instead of leaking one per read.
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // Apple's HOST_VM_INFO64_REV0_COUNT (mach/host_info.h). Both page
    // counts are in this revision. The libc struct can include fields
    // newer than the running kernel, which returns a shorter count.
    const REV0: libc::mach_msg_type_number_t =
        (std::mem::offset_of!(libc::vm_statistics64, decompressions)
            / std::mem::size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    let mut count = REV0;
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    // SAFETY: the full buffer holds at least REV0 words. The unused tail
    // contains only zeroed integers. Read the prefix only on full success.
    unsafe {
        let host = *HOST.get_or_init(|| mach2::mach_init::mach_host_self());
        if libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        ) != libc::KERN_SUCCESS
            || count != REV0
        {
            return None;
        }
        let stats = stats.assume_init();
        let pages = u64::from(stats.free_count) + u64::from(stats.inactive_count) / 2;
        pages.checked_mul(u64::try_from(libc::sysconf(libc::_SC_PAGESIZE)).ok()?)
    }
}

// Unlike an agent request, a manual refresh has no fixed memory quota.
// Stop near actual pressure rather than deriving a row limit from an estimate.
pub(super) fn low_memory(limit: Option<usize>) -> bool {
    available().map_or_else(
        || limit.is_none_or(|n| n > LIMIT),
        |bytes| bytes < 256 * MIB,
    )
}

#[cfg(windows)]
fn available() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized structure and its size match the Windows API.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}

// The local MCP transport is Unix-only. Unknown capacity never grants an increase.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn available() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn preview_headroom_reads_the_running_macos_kernel() {
        assert!(available().is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn preview_headroom_only_credits_a_fraction_of_clean_inactive_cache() {
        let stats =
            "anon 100\ninactive_file 800\nfile_dirty 100\nfile_writeback 50\nactive_file 100";
        assert_eq!(cgroup_headroom(1000, 1000, stats, false), 325);
        assert_eq!(cgroup_headroom(1000, 1010, stats, false), 315);
        assert_eq!(
            cgroup_headroom(1000, 1000, &stats.replace("dirty 100", "dirty 900"), false),
            0
        );
        assert_eq!(cgroup_headroom(1000, 950, "inactive_file 900", false), 50);
        assert_eq!(cgroup_headroom(1000, 950, "", false), 50);
        assert_eq!(
            cgroup_headroom(
                1000,
                900,
                "total_inactive_file 500\ntotal_dirty 50\ntotal_writeback 50",
                true
            ),
            300
        );
        let stats = format!(
            "inactive_file {}\nfile_dirty 0\nfile_writeback 0",
            1024 * MIB
        );
        assert!(fits(
            cgroup_headroom(2048 * MIB, 2048 * MIB, &stats, false),
            0,
            estimate_mib(100_000) * MIB
        ));
    }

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
