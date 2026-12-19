//! 6O-I9 T-C9: a real server whose stdout stops being read keeps serving
//! through every checkpoint path (C-8a), with one and with two worker
//! threads.
//!
//! On 0.6 `dev` a checkpoint logged while it held the all-write barrier,
//! with a blocking `write(2)` to stdout: a log reader that stalled stopped
//! every write on the node for as long as it stalled. And a line written
//! after the barrier still blocks the worker that writes it, which on a
//! node with one worker thread is the whole node.
//!
//! Each case runs the real server as a child process (the
//! `aof_fail_stop` harness's child) with stdout and stderr on a pipe the
//! test holds. The test stops reading it and fills it, so every
//! synchronous log write in the child blocks, then drives one checkpoint
//! path while a client measures how long each command takes. A filler
//! thread still blocked at the end proves the pipe stayed full throughout.

use super::aof_fail_stop::{CHILD, CHILD_TEST};
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long stdout stays blocked while commands are measured.
const BLOCKED_FOR: Duration = Duration::from_secs(3);

/// The slowest command allowed while stdout is blocked. `dev` takes as
/// long as the block lasts (or never answers); a few milliseconds is the
/// expectation, and the margin is for a loaded CI runner.
const SLOWEST: Duration = Duration::from_millis(500);

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("recached-logstall-{name}-{nanos:x}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The child's stdout and stderr: read into `log` while `flowing`.
struct LogPipe {
    flowing: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<u8>>>,
    writer: PipeWriter,
    filler: Option<std::thread::JoinHandle<()>>,
}

impl LogPipe {
    fn new() -> (Self, PipeWriter) {
        let (reader, writer) = std::io::pipe().unwrap();
        let flowing = Arc::new(AtomicBool::new(true));
        let log = Arc::new(Mutex::new(Vec::new()));
        spawn_reader(reader, Arc::clone(&flowing), Arc::clone(&log));
        let child_end = writer.try_clone().unwrap();
        (
            LogPipe {
                flowing,
                log,
                writer,
                filler: None,
            },
            child_end,
        )
    }

    /// Stop reading, and fill the pipe so the child's next log write blocks.
    fn block(&mut self) {
        self.flowing.store(false, Ordering::SeqCst);
        let mut w = self.writer.try_clone().unwrap();
        self.filler = Some(std::thread::spawn(move || {
            // Far past the pipe's capacity: this blocks until the test
            // reads again.
            let filler = vec![b'#'; 4 << 20];
            let _ = w.write_all(&filler);
        }));
        // Let the filler reach the pipe's capacity.
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Whether the pipe is still full (the filler has not finished).
    fn still_blocked(&self) -> bool {
        self.filler.as_ref().is_some_and(|f| !f.is_finished())
    }

    fn unblock(&mut self) {
        self.flowing.store(true, Ordering::SeqCst);
        if let Some(filler) = self.filler.take() {
            let _ = filler.join();
        }
    }

    /// Wait up to 10 s for `needle` in the log: lines relayed while stdout
    /// was blocked are written once it flows again, by another thread, and
    /// a server killed before that loses them.
    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !self.text().contains(needle) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn text(&self) -> String {
        let log = self.log.lock().unwrap();
        String::from_utf8_lossy(&log)
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn spawn_reader(mut reader: PipeReader, flowing: Arc<AtomicBool>, log: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 << 10];
        loop {
            if !flowing.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    let chunk = &buf[..n];
                    // The filler's bytes are not the child's log.
                    let mut log = log.lock().unwrap();
                    log.extend(chunk.iter().copied().filter(|&b| b != b'#'));
                }
            }
        }
    });
}

struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the real server on `dir` with `workers` worker threads, its output
/// to `out`, and `env` on top of the harness's defaults.
fn start(
    dir: &Path,
    workers: usize,
    out: Stdio,
    err: Stdio,
    port: u16,
    env: &[(&str, String)],
) -> Server {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([CHILD_TEST, "--exact", "--ignored", "--nocapture"])
        .args(["--test-threads", "1"])
        .current_dir(dir)
        .env_clear()
        .env(CHILD, "1")
        .env("RECACHED_FAIL_STOP_WORKERS", workers.to_string())
        .env("RECACHED_BIND", "127.0.0.1")
        .env("RECACHED_PORT", port.to_string())
        .env("RECACHED_WS_PORT", free_port().to_string())
        .env("RECACHED_METRICS_PORT", "0")
        .env("RECACHED_SAVE_PATH", dir.join("dump.rdb"))
        .env("RECACHED_AOF_PATH", dir.join("append.aof"))
        .env("RECACHED_AOF_SYNC", "everysec")
        .env("RECACHED_SAVE_INTERVAL", "0")
        .env("RUST_LOG", "info")
        .stdout(out)
        .stderr(err);
    if let Ok(mode) = std::env::var("RECACHED_AOF_FANOUT") {
        cmd.env("RECACHED_AOF_FANOUT", mode);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut server = Server {
        child: cmd.spawn().expect("spawn the child server"),
        addr: format!("127.0.0.1:{port}"),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("child server exited before it was ready: {status}");
        }
        if let Ok(mut c) = TcpStream::connect(&server.addr) {
            c.set_read_timeout(Some(Duration::from_millis(500))).ok();
            if c.write_all(b"*1\r\n$4\r\nPING\r\n").is_ok()
                && matches!(c.read(&mut [0u8; 16]), Ok(n) if n > 0)
            {
                return server;
            }
        }
        assert!(Instant::now() < deadline, "child server did not start");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn frame(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    out
}

/// A RESP connection whose replies are read whole, with a timeout.
struct Conn(TcpStream);

impl Conn {
    fn open(addr: &str) -> Conn {
        let s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).ok();
        Conn(s)
    }

    /// One line of a reply, without its CRLF; `None` past `deadline`.
    fn line(&mut self, deadline: Instant) -> Option<String> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            let left = deadline.checked_duration_since(Instant::now())?;
            self.0
                .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .ok();
            match self.0.read(&mut byte) {
                Ok(1) => line.push(byte[0]),
                _ => return None,
            }
        }
        line.truncate(line.len() - 2);
        Some(String::from_utf8_lossy(&line).into_owned())
    }

    /// One command; its reply (a bulk string's body), or `None` after
    /// `limit`.
    fn cmd(&mut self, args: &[&str], limit: Duration) -> Option<String> {
        let deadline = Instant::now() + limit;
        self.0.write_all(&frame(args)).ok()?;
        let first = self.line(deadline)?;
        if first.starts_with('$') && first != "$-1" {
            return self.line(deadline);
        }
        Some(first)
    }
}

/// Send `args` every 10 ms for `span`; the slowest reply, or `None` if one
/// never came within `span`.
fn slowest_reply(addr: &str, args: &[&str], span: Duration) -> Option<Duration> {
    let mut c = Conn::open(addr);
    let end = Instant::now() + span;
    let mut slowest = Duration::ZERO;
    while Instant::now() < end {
        let started = Instant::now();
        c.cmd(args, span)?;
        slowest = slowest.max(started.elapsed());
        std::thread::sleep(Duration::from_millis(10));
    }
    Some(slowest)
}

fn preload(addr: &str, keys: usize) {
    let mut c = Conn::open(addr);
    let mut batch = Vec::new();
    for i in 0..keys {
        batch.extend(frame(&["SET", &format!("pre:{i}"), "0123456789abcdef"]));
    }
    c.0.write_all(&batch).unwrap();
    // The last reply arrives last.
    c.0.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut seen = 0usize;
    let mut buf = vec![0u8; 64 << 10];
    while seen < keys {
        let n = c.0.read(&mut buf).unwrap();
        seen += buf[..n].iter().filter(|&&b| b == b'\n').count();
    }
}

#[derive(Clone, Copy)]
enum Checkpoint {
    Save,
    Autosave,
    FailingSave,
}

/// One checkpoint path on a standalone node with blocked stdout.
fn standalone_case(workers: usize, path: Checkpoint) {
    let dir = scratch(&format!("w{workers}"));
    let (mut pipe, child_end) = LogPipe::new();
    let env: Vec<(&str, String)> = match path {
        // A change, and a second, are enough to save.
        Checkpoint::Autosave => vec![("RECACHED_SAVE", "1:1".into())],
        _ => vec![],
    };
    let server = start(
        &dir,
        workers,
        Stdio::from(child_end.try_clone().unwrap()),
        Stdio::from(child_end),
        free_port(),
        &env,
    );
    preload(&server.addr, 20_000);
    if let Checkpoint::FailingSave = path {
        // The snapshot cannot be renamed into place: the checkpoint fails
        // (and latches writes off, so the probe below is a read).
        let _ = std::fs::remove_file(dir.join("dump.rdb"));
        std::fs::create_dir_all(dir.join("dump.rdb")).unwrap();
    }
    let mut admin = Conn::open(&server.addr);
    let lastsave_before = admin.cmd(&["LASTSAVE"], Duration::from_secs(5));
    pipe.block();

    let addr = server.addr.clone();
    let probe: &[&str] = match path {
        Checkpoint::FailingSave => &["GET", "pre:1"],
        _ => &["SET", "probe", "1"],
    };
    let probe: Vec<String> = probe.iter().map(|s| s.to_string()).collect();
    let prober = std::thread::spawn(move || {
        let args: Vec<&str> = probe.iter().map(String::as_str).collect();
        slowest_reply(&addr, &args, BLOCKED_FOR)
    });
    std::thread::sleep(Duration::from_millis(200));
    let save = match path {
        Checkpoint::Save | Checkpoint::FailingSave => {
            let started = Instant::now();
            let reply = admin.cmd(&["SAVE"], BLOCKED_FOR);
            Some((reply, started.elapsed()))
        }
        Checkpoint::Autosave => None,
    };
    let slowest = prober.join().unwrap();
    let blocked = pipe.still_blocked();
    let lastsave_after = admin.cmd(&["LASTSAVE"], Duration::from_secs(1));
    pipe.unblock();
    pipe.wait_for(match path {
        Checkpoint::FailingSave => {
            "persistence failure; client writes are disabled (operation snapshot"
        }
        _ => "Snapshot saved",
    });
    drop(server);
    let log = pipe.text();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        blocked,
        "the pipe did not stay full; the case proves nothing"
    );
    match (path, save) {
        (Checkpoint::Save, Some((reply, took))) => {
            assert_eq!(
                reply.as_deref(),
                Some("+OK"),
                "SAVE with blocked stdout ({workers} worker(s)); log:\n{log}"
            );
            assert!(
                took < SLOWEST,
                "SAVE took {took:?} with blocked stdout ({workers} worker(s))"
            );
        }
        (Checkpoint::FailingSave, Some((reply, took))) => {
            assert!(
                reply.as_deref().is_some_and(|r| r.starts_with("-MISCONF")),
                "a failing SAVE answers MISCONF: {reply:?} ({workers} worker(s))"
            );
            assert!(
                took < SLOWEST,
                "failing SAVE took {took:?} ({workers} worker(s))"
            );
            assert!(
                log.contains("persistence failure; client writes are disabled (operation snapshot"),
                "the failure is logged once stdout flows again; log:\n{log}"
            );
        }
        (Checkpoint::Autosave, None) => {
            assert_ne!(
                lastsave_before, lastsave_after,
                "no autosave ran while stdout was blocked ({workers} worker(s))"
            );
        }
        _ => unreachable!(),
    }
    let slowest = slowest.unwrap_or_else(|| {
        panic!(
            "a command never completed while stdout was blocked ({workers} worker(s)); log:\n{log}"
        )
    });
    assert!(
        slowest < SLOWEST,
        "slowest command {slowest:?} while stdout was blocked ({workers} worker(s))"
    );
    if !matches!(path, Checkpoint::FailingSave) {
        assert!(
            log.contains("Snapshot saved"),
            "relayed lines are written once it flows; log:\n{log}"
        );
    }
}

#[test]
fn save_with_blocked_stdout_one_worker() {
    standalone_case(1, Checkpoint::Save);
}

#[test]
fn save_with_blocked_stdout_two_workers() {
    standalone_case(2, Checkpoint::Save);
}

#[test]
fn autosave_with_blocked_stdout_one_worker() {
    standalone_case(1, Checkpoint::Autosave);
}

#[test]
fn autosave_with_blocked_stdout_two_workers() {
    standalone_case(2, Checkpoint::Autosave);
}

#[test]
fn failing_save_with_blocked_stdout_one_worker() {
    standalone_case(1, Checkpoint::FailingSave);
}

#[test]
fn failing_save_with_blocked_stdout_two_workers() {
    standalone_case(2, Checkpoint::FailingSave);
}

/// A replica whose stdout is blocked takes its first full sync, installs
/// and checkpoints it (AOF on), and streams: its reads keep answering and
/// the primary's writes arrive.
fn replica_case(workers: usize) {
    let pdir = scratch(&format!("primary-w{workers}"));
    let rdir = scratch(&format!("replica-w{workers}"));
    let repl_port = free_port();
    let (mut pipe, child_end) = LogPipe::new();
    // The replica starts first, while its primary is still down: it waits
    // in its reconnect loop.
    let replica = start(
        &rdir,
        workers,
        Stdio::from(child_end.try_clone().unwrap()),
        Stdio::from(child_end),
        free_port(),
        &[("RECACHED_REPLICAOF", format!("127.0.0.1:{repl_port}"))],
    );
    pipe.block();
    let plog = std::fs::File::create(pdir.join("server.log")).unwrap();
    let primary = start(
        &pdir,
        2,
        Stdio::from(plog.try_clone().unwrap()),
        Stdio::from(plog),
        free_port(),
        &[
            ("RECACHED_REPL_ENABLE", "1".into()),
            ("RECACHED_REPL_PORT", repl_port.to_string()),
        ],
    );
    preload(&primary.addr, 20_000);
    let mut p = Conn::open(&primary.addr);
    assert_eq!(
        p.cmd(&["SET", "after", "2"], Duration::from_secs(5))
            .as_deref(),
        Some("+OK")
    );

    // The replica connects (its first retry is at most 2 s away), installs
    // the full sync, then streams `after`, all with stdout blocked.
    let mut r = Conn::open(&replica.addr);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut slowest = Duration::ZERO;
    let mut arrived = false;
    while Instant::now() < deadline {
        let started = Instant::now();
        let reply = r.cmd(&["GET", "after"], Duration::from_secs(5));
        let took = started.elapsed();
        slowest = slowest.max(took);
        if reply.as_deref().is_some_and(|r| r.ends_with('2')) {
            arrived = true;
            break;
        }
        if reply.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let blocked = pipe.still_blocked();
    pipe.unblock();
    pipe.wait_for("Snapshot saved from a full synchronization");
    drop(replica);
    drop(primary);
    let log = pipe.text();
    let _ = std::fs::remove_dir_all(&pdir);
    let _ = std::fs::remove_dir_all(&rdir);
    assert!(
        blocked,
        "the pipe did not stay full; the case proves nothing"
    );
    assert!(
        arrived,
        "the replica never synchronized while its stdout was blocked ({workers} worker(s)); log:\n{log}"
    );
    assert!(
        slowest < SLOWEST,
        "slowest replica read {slowest:?} while stdout was blocked ({workers} worker(s))"
    );
    assert!(
        log.contains("Snapshot saved from a full synchronization"),
        "the install checkpointed and said so once stdout flowed; log:\n{log}"
    );
}

#[test]
fn replica_full_sync_with_blocked_stdout_one_worker() {
    replica_case(1);
}

#[test]
fn replica_full_sync_with_blocked_stdout_two_workers() {
    replica_case(2);
}
