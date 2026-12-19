//! Operational log lines that must not stall the node (6O-I9, D10c).
//!
//! Two problems, both pre-existing in 0.6 `dev`:
//!
//! - **Volume (C-4, C-5).** A failing AOF logged an error, and a write that
//!   landed part-way a warning as well, for every write, until the disk
//!   filled. [`LogLimiter`] logs the first failure of a 10 s window in full,
//!   counts the rest, and logs one summary line when the window ends. The
//!   metrics still count every failure.
//! - **Blocking (C-8).** `tracing_subscriber::fmt` writes stdout with a
//!   blocking `write(2)` on the thread that logs. When stdout stops being
//!   read (a stalled log reader, a full pipe, a log file on a disk under
//!   writeback throttling), that thread stops. A checkpoint logged while it
//!   held the all-write barrier, so every write on the node waited on the
//!   log reader for as long as it was stalled. Moving the line after the
//!   barrier is not enough on its own: the line still blocks the worker
//!   thread that writes it, and with `RECACHED_WORKER_THREADS=1` that worker
//!   is the whole node. So the lines of these paths are handed to one relay
//!   thread through a bounded queue ([`emit`]) and never written by a
//!   worker. When the queue is full a line is dropped and counted
//!   (`recached_log_dropped_total`), and the relay reports the count with
//!   the next line it writes.
//!
//! Only the persistence and replica-link lines go through the relay. Every
//! other log call still writes synchronously on the thread that makes it; a
//! non-blocking writer for all of them is a separate change.

use metrics::counter;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// Severity of a relayed line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Error,
    Warn,
    Info,
}

/// The log target a relayed line is written under: the module that used to
/// write it, so a `RUST_LOG` filter on that module keeps working.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topic {
    Persistence,
    Replication,
    Server,
}

/// Lines the relay queue holds before it drops. A checkpoint reports about
/// three; a failing disk, two per operation per [`LOG_WINDOW`].
pub(crate) const RELAY_QUEUE_LINES: usize = 4096;

/// The window over which repeated failures of one operation are summarized.
pub(crate) const LOG_WINDOW: Duration = Duration::from_secs(10);

/// Longest error text kept for a summary line or `INFO`.
pub(crate) const REPORTED_ERROR_BYTES: usize = 256;

enum Item {
    Line(Level, Topic, String),
    Flush(mpsc::SyncSender<()>),
}

static RELAY: OnceLock<Option<mpsc::SyncSender<Item>>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// The relay's queue, started on first use. `None` if its thread could not
/// be spawned: lines are then written where they are emitted, as before.
fn relay() -> Option<&'static mpsc::SyncSender<Item>> {
    RELAY
        .get_or_init(|| {
            let (queue, received) = mpsc::sync_channel(RELAY_QUEUE_LINES);
            std::thread::Builder::new()
                .name("recached-log-relay".into())
                .spawn(move || relay_lines(received))
                .ok()
                .map(|_| queue)
        })
        .as_ref()
}

fn relay_lines(received: mpsc::Receiver<Item>) {
    for item in received {
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            write_line(
                Level::Warn,
                Topic::Server,
                &format!(
                    "{dropped} log line(s) dropped: log output was blocked and the report queue \
                     was full (recached_log_dropped_total counts them)"
                ),
            );
        }
        match item {
            Item::Line(level, topic, line) => write_line(level, topic, &line),
            Item::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

fn write_line(level: Level, topic: Topic, line: &str) {
    use tracing::{error, info, warn};
    match (topic, level) {
        (Topic::Persistence, Level::Error) => {
            error!(target: "recached_server::persistence", "{line}")
        }
        (Topic::Persistence, Level::Warn) => {
            warn!(target: "recached_server::persistence", "{line}")
        }
        (Topic::Persistence, Level::Info) => {
            info!(target: "recached_server::persistence", "{line}")
        }
        (Topic::Replication, Level::Error) => {
            error!(target: "recached_server::replication", "{line}")
        }
        (Topic::Replication, Level::Warn) => {
            warn!(target: "recached_server::replication", "{line}")
        }
        (Topic::Replication, Level::Info) => {
            info!(target: "recached_server::replication", "{line}")
        }
        (Topic::Server, Level::Error) => error!(target: "recached_server", "{line}"),
        (Topic::Server, Level::Warn) => warn!(target: "recached_server", "{line}"),
        (Topic::Server, Level::Info) => info!(target: "recached_server", "{line}"),
    }
}

/// Hand `line` to the relay thread. Never blocks: when the queue is full
/// the line is dropped and counted.
pub(crate) fn emit(level: Level, topic: Topic, line: String) {
    match relay() {
        Some(queue) => match queue.try_send(Item::Line(level, topic, line)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
                counter!("recached_log_dropped_total").increment(1);
            }
            Err(mpsc::TrySendError::Disconnected(Item::Line(level, topic, line))) => {
                write_line(level, topic, &line)
            }
            Err(mpsc::TrySendError::Disconnected(Item::Flush(_))) => {}
        },
        None => write_line(level, topic, &line),
    }
}

/// Wait up to `timeout` for the relay to write every line emitted before
/// this call. For shutdown: the process must not end with its last lines
/// still queued, nor wait forever on a log reader that stopped. Returns
/// whether the relay caught up.
pub(crate) fn flush(timeout: Duration) -> bool {
    let Some(queue) = RELAY.get().and_then(Option::as_ref) else {
        return true;
    };
    let deadline = Instant::now() + timeout;
    let (done, finished) = mpsc::sync_channel(1);
    let mut item = Item::Flush(done);
    loop {
        match queue.try_send(item) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Full(back)) => {
                if Instant::now() >= deadline {
                    return false;
                }
                item = back;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return true,
        }
    }
    finished
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_ok()
}

/// `error` as one bounded line: control characters (a CR or LF would end an
/// `INFO` field) become spaces, and it is cut to
/// [`REPORTED_ERROR_BYTES`] on a character boundary.
pub(crate) fn one_line(error: &dyn Display) -> String {
    let mut text: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.len() > REPORTED_ERROR_BYTES {
        let mut end = REPORTED_ERROR_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Lines collected while a lock that must not wait on log output is held
/// (the all-write barrier, `save_lock`), to be emitted once it is released.
#[must_use = "emit the report once the lock is released"]
#[derive(Default)]
pub(crate) struct Deferred {
    lines: Vec<(Level, Topic, String)>,
}

impl Deferred {
    pub(crate) fn push(&mut self, level: Level, topic: Topic, line: String) {
        self.lines.push((level, topic, line));
    }

    #[cfg(test)]
    pub(crate) fn lines(&self) -> &[(Level, Topic, String)] {
        &self.lines
    }

    pub(crate) fn emit(self) {
        for (level, topic, line) in self.lines {
            emit(level, topic, line);
        }
    }
}

/// One operation's failures, for [`LogLimiter`].
struct OpWindow {
    op: &'static str,
    level: Level,
    /// When the current window began; `None` once it has been summarized,
    /// so the next failure opens a window with a full line.
    window_start: Option<Instant>,
    /// Failures in the current window not logged in full.
    suppressed: u64,
    /// Failures since the last success, and when the first of them came.
    failures: u64,
    since: Instant,
    last_error: String,
}

impl OpWindow {
    fn summary(&mut self, now: Instant) -> Option<(Level, String)> {
        let start = self.window_start?;
        if self.suppressed == 0 {
            return None;
        }
        let line = format!(
            "{}: {} more failure(s) in the last {} s (last error: {})",
            self.op,
            self.suppressed,
            now.duration_since(start).as_secs().max(1),
            self.last_error
        );
        self.suppressed = 0;
        Some((self.level, line))
    }
}

/// Rate limit for a failure that repeats per write (6O-I9 C-4, C-5).
///
/// Per operation: the first failure of a [`LOG_WINDOW`] is logged in full;
/// later ones in the window are counted (`recached_log_suppressed_total`)
/// and summarized in one line when the window ends, at the next failure or
/// at the next [`tick`](Self::tick), whichever comes first. The first
/// success after failures is logged too. Every line goes through the relay.
pub(crate) struct LogLimiter {
    topic: Topic,
    window: Duration,
    /// Set while an operation has failures not yet followed by a success:
    /// while it is clear, [`succeeded`](Self::succeeded) costs one load.
    failing: AtomicBool,
    ops: Mutex<Vec<OpWindow>>,
    /// Every line this limiter emitted, for tests.
    #[cfg(test)]
    pub(crate) emitted: Mutex<Vec<(Level, String)>>,
}

impl LogLimiter {
    pub(crate) fn new(topic: Topic) -> Self {
        Self::with_window(topic, LOG_WINDOW)
    }

    pub(crate) fn with_window(topic: Topic, window: Duration) -> Self {
        LogLimiter {
            topic,
            window,
            failing: AtomicBool::new(false),
            ops: Mutex::new(Vec::new()),
            #[cfg(test)]
            emitted: Mutex::new(Vec::new()),
        }
    }

    fn ops(&self) -> std::sync::MutexGuard<'_, Vec<OpWindow>> {
        self.ops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(&self, lines: impl IntoIterator<Item = (Level, String)>) {
        for (level, line) in lines {
            #[cfg(test)]
            self.emitted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((level, line.clone()));
            emit(level, self.topic, line);
        }
    }

    /// Record a failure of `op`; `line` builds its full line, called only
    /// when the failure opens a window.
    pub(crate) fn failure(
        &self,
        op: &'static str,
        level: Level,
        error: &dyn Display,
        line: impl FnOnce() -> String,
    ) {
        self.failure_at(Instant::now(), op, level, error, line);
    }

    pub(crate) fn failure_at(
        &self,
        now: Instant,
        op: &'static str,
        level: Level,
        error: &dyn Display,
        line: impl FnOnce() -> String,
    ) {
        let mut out: Vec<(Level, String)> = Vec::new();
        {
            let mut ops = self.ops();
            let at = match ops.iter().position(|w| w.op == op) {
                Some(at) => at,
                None => {
                    ops.push(OpWindow {
                        op,
                        level,
                        window_start: None,
                        suppressed: 0,
                        failures: 0,
                        since: now,
                        last_error: String::new(),
                    });
                    ops.len() - 1
                }
            };
            let entry = &mut ops[at];
            entry.failures = entry.failures.saturating_add(1);
            entry.level = level;
            match entry.window_start {
                Some(start) if now.saturating_duration_since(start) < self.window => {
                    entry.suppressed = entry.suppressed.saturating_add(1);
                    entry.last_error = one_line(error);
                    counter!("recached_log_suppressed_total", "operation" => op).increment(1);
                }
                _ => {
                    out.extend(entry.summary(now));
                    entry.window_start = Some(now);
                    entry.last_error = one_line(error);
                    out.push((level, line()));
                }
            }
            self.failing.store(true, Ordering::Release);
        }
        self.send(out);
    }

    /// `op` succeeded. After failures, summarizes the open window and logs
    /// the recovery; otherwise costs one atomic load.
    pub(crate) fn succeeded(&self, op: &'static str) {
        if self.failing.load(Ordering::Acquire) {
            self.succeeded_at(Instant::now(), op);
        }
    }

    pub(crate) fn succeeded_at(&self, now: Instant, op: &'static str) {
        let mut out: Vec<(Level, String)> = Vec::new();
        {
            let mut ops = self.ops();
            if let Some(at) = ops.iter().position(|w| w.op == op) {
                let mut entry = ops.swap_remove(at);
                out.extend(entry.summary(now));
                out.push((
                    Level::Info,
                    format!(
                        "{op}: succeeded again after {} failure(s) over {:.1} s",
                        entry.failures,
                        now.saturating_duration_since(entry.since).as_secs_f64()
                    ),
                ));
            }
            self.failing.store(!ops.is_empty(), Ordering::Release);
        }
        self.send(out);
    }

    /// Summarize every window that has ended: a burst that stops is still
    /// reported, without waiting for the next failure. Called by the
    /// metrics task every few seconds.
    pub(crate) fn tick(&self) {
        if self.failing.load(Ordering::Acquire) {
            self.tick_at(Instant::now());
        }
    }

    pub(crate) fn tick_at(&self, now: Instant) {
        let mut out: Vec<(Level, String)> = Vec::new();
        {
            let mut ops = self.ops();
            for entry in ops.iter_mut() {
                if let Some(start) = entry.window_start
                    && now.saturating_duration_since(start) >= self.window
                {
                    out.extend(entry.summary(now));
                    entry.window_start = None;
                }
            }
        }
        self.send(out);
    }

    /// Whether `op` has failed since its last success.
    #[cfg(test)]
    pub(crate) fn is_failing(&self, op: &'static str) -> bool {
        self.failing.load(Ordering::Acquire) && self.ops().iter().any(|w| w.op == op)
    }
}

/// Test builds only: whether the current thread's task holds the all-write
/// barrier or `save_lock` (6O-I9 C-8a). The marks are per thread, so the
/// check is exact on a current-thread runtime, which is what the tests that
/// use [`UnderBarrier`] run on.
#[cfg(test)]
mod barrier_marks {
    use std::cell::Cell;

    thread_local! {
        static DEPTH: Cell<i64> = const { Cell::new(0) };
    }

    /// Held with the all-write barrier or `save_lock`.
    pub(crate) struct BarrierMark(());

    impl BarrierMark {
        pub(crate) fn new() -> Self {
            DEPTH.with(|depth| depth.set(depth.get() + 1));
            BarrierMark(())
        }
    }

    impl Drop for BarrierMark {
        fn drop(&mut self) {
            DEPTH.with(|depth| depth.set(depth.get() - 1));
        }
    }

    pub(crate) fn under_barrier() -> bool {
        DEPTH.with(|depth| depth.get() > 0)
    }
}

#[cfg(test)]
pub(crate) use barrier_marks::{BarrierMark, under_barrier};

/// Test builds only: a subscriber that records every event logged while
/// the barrier is held on its thread. Installed with
/// `tracing::subscriber::set_default` by the tests that drive each
/// checkpoint path, so a log call added under the barrier fails them.
#[cfg(test)]
pub(crate) struct UnderBarrier {
    pub(crate) events: std::sync::Arc<Mutex<Vec<String>>>,
}

#[cfg(test)]
impl tracing::Subscriber for UnderBarrier {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if under_barrier() {
            let meta = event.metadata();
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(format!(
                    "{} at {}:{}",
                    meta.target(),
                    meta.file().unwrap_or("?"),
                    meta.line().unwrap_or(0)
                ));
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(limiter: &LogLimiter) -> Vec<(Level, String)> {
        limiter.emitted.lock().unwrap().clone()
    }

    #[test]
    fn a_burst_in_one_window_logs_one_full_line_and_one_summary() {
        let limiter = LogLimiter::new(Topic::Persistence);
        let t0 = Instant::now();
        for i in 0..10_000u64 {
            limiter.failure_at(
                t0 + Duration::from_micros(i),
                "aof_append",
                Level::Error,
                &"File too large (os error 27)",
                || "persistence failure (aof_append)".to_string(),
            );
        }
        assert_eq!(
            lines(&limiter),
            vec![(Level::Error, "persistence failure (aof_append)".to_string())],
            "only the window's first failure is logged while it is open"
        );
        limiter.tick_at(t0 + Duration::from_secs(5));
        assert_eq!(lines(&limiter).len(), 1, "the window has not ended yet");
        limiter.tick_at(t0 + LOG_WINDOW);
        let got = lines(&limiter);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[1].0, Level::Error);
        assert!(
            got[1]
                .1
                .starts_with("aof_append: 9999 more failure(s) in the last 10 s"),
            "{got:?}"
        );
        assert!(got[1].1.contains("File too large (os error 27)"), "{got:?}");
        // Summarized once: another tick says nothing more.
        limiter.tick_at(t0 + 2 * LOG_WINDOW);
        assert_eq!(lines(&limiter).len(), 2);
        // The first success after them is logged, once.
        limiter.succeeded_at(t0 + Duration::from_secs(30), "aof_append");
        let got = lines(&limiter);
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(
            got[2],
            (
                Level::Info,
                "aof_append: succeeded again after 10000 failure(s) over 30.0 s".to_string()
            )
        );
        limiter.succeeded_at(t0 + Duration::from_secs(31), "aof_append");
        assert_eq!(lines(&limiter).len(), 3, "a second success says nothing");
        assert!(!limiter.is_failing("aof_append"));
    }

    #[test]
    fn a_steady_failure_logs_at_most_two_lines_per_window_per_operation() {
        let limiter = LogLimiter::new(Topic::Persistence);
        let t0 = Instant::now();
        // 200 failures a second for 60 s, on two operations.
        for i in 0..12_000u64 {
            let now = t0 + Duration::from_millis(i * 5);
            for op in ["aof_append", "aof_fsync"] {
                limiter.failure_at(now, op, Level::Error, &"EFBIG", || format!("{op} failed"));
            }
            if i % 1_000 == 0 {
                limiter.tick_at(now);
            }
        }
        let got = lines(&limiter);
        for op in ["aof_append", "aof_fsync"] {
            let mine = got.iter().filter(|(_, l)| l.starts_with(op)).count();
            // Six windows in 60 s: a full line and a summary each.
            assert!(mine <= 12, "{op}: {mine} lines in 60 s: {got:?}");
            assert!(mine >= 11, "{op}: {mine} lines in 60 s: {got:?}");
        }
        // Every failure is accounted for: full lines plus summarized counts.
        let full = got.iter().filter(|(_, l)| l == "aof_append failed").count() as u64;
        let summarized: u64 = got
            .iter()
            .filter_map(|(_, l)| l.strip_prefix("aof_append: "))
            .filter_map(|l| l.split(' ').next()?.parse::<u64>().ok())
            .sum();
        let pending = limiter
            .ops()
            .iter()
            .find(|w| w.op == "aof_append")
            .map_or(0, |w| w.suppressed);
        assert_eq!(full + summarized + pending, 12_000);
    }

    #[test]
    fn operations_are_limited_separately() {
        let limiter = LogLimiter::new(Topic::Persistence);
        let t0 = Instant::now();
        limiter.failure_at(t0, "aof_append", Level::Error, &"x", || "a".into());
        limiter.failure_at(t0, "aof_fsync", Level::Error, &"y", || "f".into());
        limiter.failure_at(t0, "aof_append", Level::Error, &"x", || "a".into());
        assert_eq!(
            lines(&limiter)
                .into_iter()
                .map(|(_, l)| l)
                .collect::<Vec<_>>(),
            vec!["a".to_string(), "f".to_string()]
        );
        assert!(limiter.is_failing("aof_fsync"));
        limiter.succeeded_at(t0, "aof_append");
        assert!(!limiter.is_failing("aof_append"));
        assert!(
            limiter.is_failing("aof_fsync"),
            "the other is still failing"
        );
    }

    #[test]
    fn reported_errors_are_one_bounded_line() {
        assert_eq!(one_line(&"a\r\nb\tc"), "a  b c");
        let long = "é".repeat(400);
        let cut = one_line(&long);
        assert!(cut.len() <= REPORTED_ERROR_BYTES);
        assert!(cut.chars().all(|c| c == 'é'));
    }

    #[test]
    fn emit_never_blocks_and_flush_returns() {
        // The relay writes through the global subscriber, which this test
        // binary leaves unset: the lines go nowhere, quickly.
        for i in 0..(RELAY_QUEUE_LINES * 2) {
            emit(Level::Info, Topic::Server, format!("line {i}"));
        }
        assert!(flush(Duration::from_secs(10)));
    }
}
