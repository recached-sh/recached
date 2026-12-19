//! 6O-I9 PR-B1: AOF replay preflight, progress and summary (D10b).
//!
//! - T-B1: a start whose AOF does not fit the memory it may use logs the
//!   preflight warning, naming the file's size, the limit and the remedies,
//!   before it reads the file, and starts anyway.
//! - T-B2: replay reports its progress at most once per interval, with bytes
//!   and records, and ends with a summary.

use super::aof_fail_stop::{CHILD, CHILD_TEST};
use super::*;
use crate::replay_diag::TEST_PROGRESS_INTERVAL_MS;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn aof_of(records: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..records {
        out.extend(resp_push(&[
            b"SET",
            format!("rd:{}", i % 10_000).as_bytes(),
            b"0123456789abcdef0123456789abcdef",
        ]));
    }
    out
}

// ── T-B2 ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn replay_reports_progress_at_most_once_per_interval_and_a_summary() {
    let dir = std::env::temp_dir().join(format!(
        "recached_6oi9_replay_diag_{}_{}",
        std::process::id(),
        next_conn_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("append.aof");
    let records = 300_000;
    let file = aof_of(records);
    std::fs::write(&path, &file).unwrap();
    let interval = Duration::from_millis(20);
    TEST_PROGRESS_INTERVAL_MS.store(interval.as_millis() as u64, Ordering::Relaxed);
    let store = KeyValueStore::new();
    crate::replay_diag::capture();
    replay_aof_format(&store, &path, 0, false).await.unwrap();
    let lines = crate::replay_diag::captured();
    TEST_PROGRESS_INTERVAL_MS.store(0, Ordering::Relaxed);
    let progress: Vec<_> = lines
        .iter()
        .filter(|(l, _)| {
            l.starts_with("AOF replay scanning:") || l.starts_with("AOF replay applying:")
        })
        .collect();
    assert!(!progress.is_empty(), "no progress line: {lines:?}");
    for (line, _) in &progress {
        assert!(line.contains(" bytes ("), "{line}");
        assert!(line.contains(" records, "), "{line}");
        assert!(
            line.contains(&format!("of {}", file.len())) || line.starts_with("AOF replay applying"),
            "{line}"
        );
    }
    // At most one per interval within each pass: never two closer than it.
    for pass in ["AOF replay scanning:", "AOF replay applying:"] {
        let at: Vec<Instant> = progress
            .iter()
            .filter(|(l, _)| l.starts_with(pass))
            .map(|(_, t)| *t)
            .collect();
        for w in at.windows(2) {
            assert!(
                w[1] - w[0] >= interval,
                "{pass} lines {:?} apart",
                w[1] - w[0]
            );
        }
    }
    let summary = lines
        .iter()
        .find(|(l, _)| l.starts_with("AOF replayed: "))
        .expect("a summary line");
    assert!(
        summary
            .0
            .starts_with(&format!("AOF replayed: {records} commands")),
        "{}",
        summary.0
    );
    assert!(
        summary.0.contains(&format!("({} bytes) in ", file.len())),
        "{}",
        summary.0
    );
    assert!(summary.0.contains("peak RSS"), "{}", summary.0);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── T-B1 ─────────────────────────────────────────────────────────────────

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The real server on an 8 MB AOF, told it may use 4 MiB: it warns before
/// it reads the file, replays it anyway, and serves.
#[test]
fn a_start_that_may_not_fit_warns_before_reading_and_starts() {
    let dir = std::env::temp_dir().join(format!(
        "recached-6oi9-preflight-{}-{}",
        std::process::id(),
        next_conn_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = aof_of(200_000);
    std::fs::write(dir.join("append.aof"), &file).unwrap();
    let log = dir.join("server.log");
    let out = std::fs::File::create(&log).unwrap();
    let port = free_port();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--exact", "--ignored", "--nocapture"])
        .args(["--test-threads", "1"])
        .current_dir(&dir)
        .env_clear()
        .env(CHILD, "1")
        .env("RECACHED_FAIL_STOP_WORKERS", "1")
        .env("RECACHED_BIND", "127.0.0.1")
        .env("RECACHED_PORT", port.to_string())
        .env("RECACHED_WS_PORT", free_port().to_string())
        .env("RECACHED_METRICS_PORT", "0")
        .env("RECACHED_SAVE_PATH", dir.join("dump.rdb"))
        .env("RECACHED_AOF_PATH", dir.join("append.aof"))
        .env("RECACHED_SAVE_INTERVAL", "0")
        .env("RECACHED_TEST_MEMORY_AVAILABLE", (4u64 << 20).to_string())
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdout(std::process::Stdio::from(out.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(out))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut served = None;
    while Instant::now() < deadline {
        if let Ok(mut c) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            c.set_read_timeout(Some(Duration::from_secs(2))).ok();
            c.write_all(b"*2\r\n$3\r\nGET\r\n$7\r\nrd:9999\r\n")
                .unwrap();
            let mut buf = [0u8; 64];
            if let Ok(n) = c.read(&mut buf) {
                served = Some(String::from_utf8_lossy(&buf[..n]).into_owned());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        served.as_deref(),
        Some("$32\r\n0123456789abcdef0123456789abcdef\r\n"),
        "the server replayed the AOF and serves; log:\n{text}"
    );
    let warned = text
        .find("AOF replay needs about")
        .unwrap_or_else(|| panic!("no preflight warning; log:\n{text}"));
    let warning = &text[warned..text[warned..].find('\n').map_or(text.len(), |e| warned + e)];
    assert!(
        warning.contains(&format!("({} bytes)", file.len())),
        "{warning}"
    );
    assert!(warning.contains("4.0 MiB"), "{warning}");
    assert!(
        warning.contains("SAVE") && warning.contains("move its AOF"),
        "{warning}"
    );
    let preflight = text.find("AOF replay preflight:").expect("preflight line");
    let replayed = text.find("AOF replayed: ").expect("summary line");
    let snapshot = text.find("No snapshot at").expect("snapshot line");
    assert!(
        preflight < snapshot && warned < snapshot && snapshot < replayed,
        "the preflight comes before anything is read; log:\n{text}"
    );
}
