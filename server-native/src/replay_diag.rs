//! Startup diagnostics for AOF replay (6O-I9 PR-B1, D10b).
//!
//! Replay reads the whole AOF into memory, then applies it: the memory it
//! needs is the file's logical size on top of the dataset it builds. A node
//! started where that does not fit is killed by the kernel while it reads,
//! and logged nothing that named the AOF, its size or the memory it needed:
//! a service manager restarting it on failure restarted it into the same
//! kill, with the only clue in the kernel log.
//!
//! - **Preflight**, before the snapshot or the AOF is read: their sizes and
//!   the memory this process may use (its cgroup's `memory.max` less
//!   `memory.current`, and the host's `MemAvailable` plus free swap), and a
//!   warning, naming the remedies, when the files take more than 80% of it.
//!   A warning only: the estimate cannot see page cache, overcommit or what
//!   else will be freed, and refusing to start could make a node that would
//!   have started unbootable.
//! - **Progress**, at most every 10 s while the file is scanned and applied.
//! - **Summary**, when replay ends: records, bytes, time, peak RSS, and a
//!   reminder that a restart does not compact the AOF.

use std::time::{Duration, Instant};

/// How often replay reports its progress, at most.
pub(crate) const REPLAY_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// The share of the memory available that the files may take before the
/// preflight warns.
pub(crate) const PREFLIGHT_WARN_PERCENT: u64 = 80;

/// An AOF at least this large gets the summary's reminder to `SAVE`.
pub(crate) const SAVE_HINT_BYTES: u64 = 256 << 20;

/// Bytes of the file between two checks of the progress clock. The
/// caller compares its offset with a local threshold, so a record costs
/// one comparison; a per-record check of a record count slowed replay
/// measurably.
pub(crate) const PROGRESS_CHECK_BYTES: usize = 1 << 20;

/// Test builds: overrides [`REPLAY_PROGRESS_INTERVAL`], in milliseconds.
#[cfg(test)]
pub(crate) static TEST_PROGRESS_INTERVAL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Write one diagnostic line. Test builds also record it on this thread
/// when [`capture`] is on: the tests read the lines without depending on
/// `tracing`'s process-wide callsite state, which other tests running in
/// parallel share.
fn say(warning: bool, line: String) {
    #[cfg(test)]
    CAPTURED.with(|c| {
        if let Some(lines) = c.borrow_mut().as_mut() {
            lines.push((line.clone(), Instant::now()));
        }
    });
    if warning {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURED: std::cell::RefCell<Option<Vec<(String, Instant)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test builds: record this thread's diagnostic lines from now on.
#[cfg(test)]
pub(crate) fn capture() {
    CAPTURED.with(|c| *c.borrow_mut() = Some(Vec::new()));
}

/// Test builds: the lines recorded since [`capture`], and stop.
#[cfg(test)]
pub(crate) fn captured() -> Vec<(String, Instant)> {
    CAPTURED.with(|c| c.borrow_mut().take().unwrap_or_default())
}

/// What this process may use, as far as it can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MemoryLimit {
    /// Its cgroup v2 `memory.max`; `None` when unlimited or unknown.
    pub(crate) cgroup_max: Option<u64>,
    /// Its cgroup's `memory.current`.
    pub(crate) cgroup_current: Option<u64>,
    /// The host's `MemAvailable`, and `SwapFree`.
    pub(crate) mem_available: Option<u64>,
    pub(crate) swap_free: Option<u64>,
}

impl MemoryLimit {
    /// The least of the limits known: the cgroup's headroom, and the host's
    /// available memory plus free swap. `None` if neither is known.
    pub(crate) fn available(&self) -> Option<u64> {
        let cgroup = self
            .cgroup_max
            .map(|max| max.saturating_sub(self.cgroup_current.unwrap_or(0)));
        let host = self
            .mem_available
            .map(|avail| avail.saturating_add(self.swap_free.unwrap_or(0)));
        match (cgroup, host) {
            (Some(c), Some(h)) => Some(c.min(h)),
            (c, h) => c.or(h),
        }
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(max) = self.cgroup_max {
            parts.push(format!(
                "cgroup memory.max {} (in use {})",
                bytes(max),
                bytes(self.cgroup_current.unwrap_or(0))
            ));
        }
        if let Some(avail) = self.mem_available {
            parts.push(format!(
                "MemAvailable {} + SwapFree {}",
                bytes(avail),
                bytes(self.swap_free.unwrap_or(0))
            ));
        }
        if parts.is_empty() {
            "unknown".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// `n` bytes for a human, with the exact count.
fn bytes(n: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    let f = n as f64;
    if f >= GIB {
        format!("{:.2} GiB ({n} bytes)", f / GIB)
    } else {
        format!("{:.1} MiB ({n} bytes)", f / MIB)
    }
}

/// The unified (v2) cgroup path in `/proc/self/cgroup`: the `0::` line.
pub(crate) fn parse_cgroup_v2_path(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix("0::"))
}

/// A cgroup v2 `memory.max` or `memory.current`: bytes, or `None` for
/// `max` (no limit) or anything unreadable.
pub(crate) fn parse_cgroup_bytes(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// `MemAvailable` and `SwapFree` from `/proc/meminfo`, in bytes.
pub(crate) fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            let kib: u64 = rest.trim().strip_suffix("kB")?.trim().parse().ok()?;
            Some(kib.saturating_mul(1024))
        })
    };
    (field("MemAvailable"), field("SwapFree"))
}

/// The memory limit as this process sees it now. Linux only; elsewhere
/// unknown.
pub(crate) fn read_memory_limit() -> MemoryLimit {
    #[cfg(test)]
    if let Some(avail) = std::env::var("RECACHED_TEST_MEMORY_AVAILABLE")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return MemoryLimit {
            mem_available: Some(avail),
            swap_free: Some(0),
            ..MemoryLimit::default()
        };
    }
    let mut limit = MemoryLimit::default();
    if cfg!(target_os = "linux") {
        if let Ok(cgroup) = std::fs::read_to_string("/proc/self/cgroup")
            && let Some(path) = parse_cgroup_v2_path(&cgroup)
        {
            let dir = std::path::Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
            limit.cgroup_max = std::fs::read_to_string(dir.join("memory.max"))
                .ok()
                .and_then(|t| parse_cgroup_bytes(&t));
            limit.cgroup_current = std::fs::read_to_string(dir.join("memory.current"))
                .ok()
                .and_then(|t| parse_cgroup_bytes(&t));
        }
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            (limit.mem_available, limit.swap_free) = parse_meminfo(&meminfo);
        }
    }
    limit
}

/// The preflight's lines for an AOF of `aof` bytes and a snapshot of
/// `snapshot` bytes under `limit`: always an information line, and a
/// warning when the files take more than [`PREFLIGHT_WARN_PERCENT`] of
/// what is available.
pub(crate) fn preflight_lines(
    aof: u64,
    snapshot: u64,
    limit: &MemoryLimit,
) -> (String, Option<String>) {
    let info = format!(
        "AOF replay preflight: AOF {} (logical size), snapshot {}; memory available to this \
         process: {}",
        bytes(aof),
        bytes(snapshot),
        limit.describe()
    );
    let need = aof.saturating_add(snapshot);
    let warning = limit.available().and_then(|available| {
        (need.saturating_mul(100) > available.saturating_mul(PREFLIGHT_WARN_PERCENT)).then(|| {
            format!(
                "AOF replay needs about {} (the AOF's size) plus the loaded dataset, and this \
                 process may use about {}. If it is killed while loading: give it more memory \
                 (a higher limit, or temporary swap), start it once and run SAVE so the next \
                 start replays less; or, on a replica whose primary is reachable, move its AOF \
                 and snapshot aside so it resynchronizes from the primary. See the operations \
                 guide, \"AOF replay memory\"",
                bytes(aof),
                bytes(available)
            )
        })
    });
    (info, warning)
}

/// Log the preflight for the files at `aof` and `snapshot` (missing files
/// count as empty). Called before either is read.
pub(crate) fn log_preflight(aof: &std::path::Path, snapshot: &std::path::Path) {
    let size = |p: &std::path::Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let (aof_bytes, snapshot_bytes) = (size(aof), size(snapshot));
    if aof_bytes == 0 {
        return;
    }
    let (line, warning) = preflight_lines(aof_bytes, snapshot_bytes, &read_memory_limit());
    say(false, line);
    if let Some(warning) = warning {
        say(true, warning);
    }
}

/// `VmRSS` and `VmHWM` of this process, in bytes; `None` where unknown.
pub(crate) fn rss() -> (Option<u64>, Option<u64>) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (None, None);
    };
    let field = |name: &str| {
        status.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            let kib: u64 = rest.trim().strip_suffix("kB")?.trim().parse().ok()?;
            Some(kib.saturating_mul(1024))
        })
    };
    (field("VmRSS"), field("VmHWM"))
}

fn rss_text(n: Option<u64>) -> String {
    n.map_or_else(|| "unknown".to_string(), bytes)
}

/// Replay's progress over one pass of the file, reported at most every
/// [`REPLAY_PROGRESS_INTERVAL`].
pub(crate) struct ReplayProgress {
    phase: &'static str,
    total: u64,
    started: Instant,
    last: Instant,
    interval: Duration,
}

impl ReplayProgress {
    pub(crate) fn new(phase: &'static str, total: u64) -> Self {
        #[cfg(test)]
        let interval = match TEST_PROGRESS_INTERVAL_MS.load(std::sync::atomic::Ordering::Relaxed) {
            0 => REPLAY_PROGRESS_INTERVAL,
            ms => Duration::from_millis(ms),
        };
        #[cfg(not(test))]
        let interval = REPLAY_PROGRESS_INTERVAL;
        let now = Instant::now();
        ReplayProgress {
            phase,
            total,
            started: now,
            last: now,
            interval,
        }
    }

    /// `done` bytes of the pass and `records` records so far; returns the
    /// pass offset at which to call it next.
    #[cold]
    #[inline(never)]
    pub(crate) fn tick(&mut self, done: usize, records: usize) -> usize {
        let next = done.saturating_add(PROGRESS_CHECK_BYTES);
        if self.last.elapsed() < self.interval {
            return next;
        }
        self.last = Instant::now();
        let done = u64::try_from(done).unwrap_or(u64::MAX);
        let secs = self.started.elapsed().as_secs_f64().max(1e-9);
        say(
            false,
            format!(
                "AOF replay {}: {} of {} bytes ({:.0}%), {records} records, {:.1} MB/s, RSS {}",
                self.phase,
                done,
                self.total,
                done as f64 * 100.0 / self.total.max(1) as f64,
                done as f64 / secs / 1e6,
                rss_text(rss().0)
            ),
        );
        next
    }
}

/// The lines replay ends with: what it applied, from how many bytes, in how
/// long, at what peak RSS; and, after a large file, that a restart does not
/// compact it.
pub(crate) fn log_summary(
    path: &std::path::Path,
    replayed: usize,
    file_bytes: u64,
    took: Duration,
) {
    if file_bytes == 0 {
        return;
    }
    say(
        false,
        format!(
            "AOF replayed: {replayed} commands ← {path:?} ({} in {:.1} s, peak RSS {})",
            bytes(file_bytes),
            took.as_secs_f64(),
            rss_text(rss().1)
        ),
    );
    if file_bytes >= SAVE_HINT_BYTES {
        say(
            false,
            format!(
                "The AOF was {}: a restart does not compact it. Run SAVE, or let the next autosave \
             run, so the next start replays less",
                bytes(file_bytes)
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgroup_and_meminfo_parse() {
        assert_eq!(
            parse_cgroup_v2_path("0::/user.slice/app.scope\n"),
            Some("/user.slice/app.scope")
        );
        assert_eq!(
            parse_cgroup_v2_path("12:memory:/x\n0::/system.slice/recached.service\n"),
            Some("/system.slice/recached.service")
        );
        assert_eq!(parse_cgroup_v2_path("12:memory:/x\n"), None);
        assert_eq!(parse_cgroup_bytes("805306368\n"), Some(805_306_368));
        assert_eq!(parse_cgroup_bytes("max\n"), None);
        let meminfo = "MemTotal:       16300000 kB\nMemFree:  100 kB\nMemAvailable:   11000000 kB\nSwapTotal: 8 kB\nSwapFree:        7000000 kB\n";
        assert_eq!(
            parse_meminfo(meminfo),
            (Some(11_000_000 * 1024), Some(7_000_000 * 1024))
        );
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), (None, None));
    }

    #[test]
    fn available_is_the_least_known_limit() {
        let host_only = MemoryLimit {
            mem_available: Some(10 << 30),
            swap_free: Some(2 << 30),
            ..MemoryLimit::default()
        };
        assert_eq!(host_only.available(), Some(12 << 30));
        let both = MemoryLimit {
            cgroup_max: Some(1 << 30),
            cgroup_current: Some(256 << 20),
            ..host_only
        };
        assert_eq!(both.available(), Some((1 << 30) - (256 << 20)));
        assert_eq!(MemoryLimit::default().available(), None);
    }

    #[test]
    fn the_preflight_warns_past_80_percent_and_names_the_remedies() {
        let limit = MemoryLimit {
            cgroup_max: Some(768 << 20),
            cgroup_current: Some(0),
            ..MemoryLimit::default()
        };
        let (info, warning) = preflight_lines(1 << 30, 0, &limit);
        assert!(info.contains("AOF 1.00 GiB (1073741824 bytes)"), "{info}");
        assert!(info.contains("cgroup memory.max 768.0 MiB"), "{info}");
        let warning = warning.expect("1 GiB of AOF in 768 MiB");
        for needle in [
            "1.00 GiB (1073741824 bytes)",
            "768.0 MiB",
            "SAVE",
            "move its AOF",
            "AOF replay memory",
        ] {
            assert!(warning.contains(needle), "{needle}: {warning}");
        }
        // 80% exactly is not over.
        let (_, none) = preflight_lines(
            80,
            0,
            &MemoryLimit {
                mem_available: Some(100),
                ..MemoryLimit::default()
            },
        );
        assert!(none.is_none());
        let (_, some) = preflight_lines(
            80,
            1,
            &MemoryLimit {
                mem_available: Some(100),
                ..MemoryLimit::default()
            },
        );
        assert!(some.is_some());
        // Unknown limit: no warning, never a refusal.
        assert!(
            preflight_lines(u64::MAX, u64::MAX, &MemoryLimit::default())
                .1
                .is_none()
        );
    }
}
