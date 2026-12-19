//! 6O-I9 PR-C1: classed reconnect back-off, autosave retry pacing and
//! promotion wake-up (D10c).
//!
//! Before, a replica reset its reconnect delay to 2 s on every TCP connect,
//! so any failure after the connect (a full sync whose checkpoint failed, a
//! refusal, a protocol error) retried every 2 s, indefinitely, each retry
//! that reached the full sync costing the primary a snapshot under its
//! all-write barrier. And a failed autosave was retried at the next 1 s
//! tick, on primaries too.
//!
//! - T-C1: each failure maps to its class.
//! - T-C2: each class's delays: bounds, growth, cap, reset; a connect no
//!   longer resets them.
//! - T-C3: a replica whose full-sync checkpoint keeps failing takes at most
//!   one full sync per first delay from its primary.
//! - T-C4: a failing autosave is retried at 5, 10, 20… s, not every
//!   second; `SAVE` is never paced.
//! - T-C5: `REPLICAOF NO ONE` during a long back-off takes effect at once.

use super::replica_expirylog_6oh::{files, replica_with_files};
use super::replication_dedup::{Node, node, serve_replicas, wait_for};
use super::*;
use core_engine::cmd::{Command, SetOptions};
use core_engine::resp::Value;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn bulk(s: &str) -> Value {
    Value::BulkString(Some(s.as_bytes().to_vec()))
}

fn set(key: &str, value: &str) -> Command {
    Command::Set(key.into(), value.as_bytes().to_vec(), SetOptions::default())
}

async fn write(primary: &Node, cmd: Command) -> Value {
    execute_ordered_write(
        &cmd,
        &primary.tx,
        0,
        &primary.state,
        &primary.watches,
        &primary.store,
    )
    .await
}

fn spawn_link(replica: &Node, primary: String) -> tokio::task::JoinHandle<()> {
    let (store, state, tx, watches) = (
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        replica.tx.clone(),
        Arc::clone(&replica.watches),
    );
    tokio::spawn(run_repl_client(
        primary, store, state, None, None, tx, watches, None,
    ))
}

async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

// ── T-C1 ─────────────────────────────────────────────────────────────────

#[test]
fn every_failure_maps_to_its_class() {
    use std::io::{Error, ErrorKind};
    let transport = [
        Error::new(
            ErrorKind::UnexpectedEof,
            "the primary closed the replication link",
        ),
        Error::new(ErrorKind::ConnectionRefused, "refused"),
        Error::new(ErrorKind::ConnectionReset, "reset"),
        Error::new(ErrorKind::ConnectionAborted, "aborted"),
        Error::new(ErrorKind::BrokenPipe, "pipe"),
        Error::new(ErrorKind::TimedOut, "TLS handshake with primary timed out"),
        Error::other("TLS handshake with primary failed: bad certificate"),
        Error::new(ErrorKind::Interrupted, "renegotiate"),
    ];
    for e in &transport {
        assert_eq!(classify_failure(e), ReconnectClass::Transport, "{e:?}");
    }
    let protocol = [
        Error::new(
            ErrorKind::PermissionDenied,
            "replication auth rejected by primary",
        ),
        Error::new(ErrorKind::Unsupported, "primary refused this replica: mode"),
        Error::new(ErrorKind::InvalidData, "unsupported replication protocol"),
        Error::new(
            ErrorKind::InvalidData,
            "replicated command failed: WRONGTYPE",
        ),
    ];
    for e in &protocol {
        assert_eq!(classify_failure(e), ReconnectClass::Protocol, "{e:?}");
    }
    let local = [
        local_failure(
            ErrorKind::Other,
            "checkpoint after a full synchronization failed".into(),
        ),
        local_failure(
            ErrorKind::InvalidData,
            "replicated command failed: x".into(),
        ),
    ];
    for e in &local {
        assert_eq!(classify_failure(e), ReconnectClass::Local, "{e:?}");
    }
    // A local failure keeps its kind: `InvalidData` still resets the resume
    // point in the reconnect loop.
    assert_eq!(local[1].kind(), ErrorKind::InvalidData);
    // The socket's own failures are transport, whatever their kind: an
    // operating-system error (EPERM from a firewall is `PermissionDenied`)
    // and the TLS layer's (a bad record mid-stream is `InvalidData`).
    let eperm = Error::from_raw_os_error(1);
    assert_eq!(eperm.kind(), ErrorKind::PermissionDenied);
    assert_eq!(classify_failure(&eperm), ReconnectClass::Transport);
    let tls = Error::new(
        ErrorKind::InvalidData,
        tokio_rustls::rustls::Error::DecryptError,
    );
    assert_eq!(classify_failure(&tls), ReconnectClass::Transport);
}

/// The two local failures, as the sync really returns them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_full_sync_checkpoint_is_a_local_failure() {
    let dir = files("6oi9_c1_local");
    let primary = node(false, true).await;
    write(&primary, set("c1:a", "1")).await;
    let replica = replica_with_files(&dir).await;
    std::fs::create_dir_all(dir.0.join("dump.rdb")).unwrap(); // unwritable
    let addr = serve_replicas(&primary).await;
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let mut resume = ReplResume::default();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        sync_from_primary(
            &mut socket,
            &replica.store,
            None,
            &replica.tx,
            &replica.watches,
            &replica.state,
            &mut resume,
        ),
    )
    .await
    .expect("the sync ends")
    .expect_err("its checkpoint failed");
    assert_eq!(classify_failure(&error), ReconnectClass::Local, "{error}");
}

// ── T-C2 ─────────────────────────────────────────────────────────────────

fn delays(class: ReconnectClass, n: usize, jitter: f64) -> Vec<u64> {
    let mut b = ReconnectBackoff::default();
    (0..n)
        .map(|_| {
            b.failure(class, AttemptOutcome::default(), jitter)
                .as_millis() as u64
        })
        .collect()
}

fn outcome(synced: bool, streamed_s: u64, last_save: i64) -> AttemptOutcome {
    AttemptOutcome {
        synced,
        streamed: Duration::from_secs(streamed_s),
        last_save,
    }
}

#[test]
fn each_class_backs_off_from_its_first_delay_to_its_cap() {
    use ReconnectClass::*;
    // Upper and lower ends of the jitter.
    assert_eq!(
        delays(Transport, 7, 1.0),
        [2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]
    );
    assert_eq!(
        delays(Transport, 7, 0.0),
        [1_000, 2_000, 4_000, 8_000, 15_000, 15_000, 15_000]
    );
    for class in [Local, Protocol] {
        assert_eq!(
            delays(class, 8, 1.0),
            [
                10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000, 300_000
            ]
        );
        assert_eq!(delays(class, 2, 0.0), [5_000, 10_000]);
    }
    // Every draw stays in its band, whatever the jitter.
    for jitter in [0.0, 0.25, 0.5, 0.999] {
        let d = equal_jitter(Duration::from_secs(10), jitter);
        assert!(
            d >= Duration::from_secs(5) && d <= Duration::from_secs(10),
            "{d:?}"
        );
    }
    // Far past the cap, nothing overflows.
    let mut b = ReconnectBackoff::default();
    for _ in 0..100 {
        assert!(b.failure(Local, AttemptOutcome::default(), 1.0) <= Duration::from_secs(300));
    }
}

#[test]
fn each_class_resets_on_its_own_condition_only() {
    use ReconnectClass::*;
    let none = AttemptOutcome {
        last_save: 100,
        ..AttemptOutcome::default()
    };
    let mut b = ReconnectBackoff::default();
    b.observe_last_save(100);
    for _ in 0..3 {
        b.failure(Transport, none, 1.0);
        b.failure(Local, none, 1.0);
        b.failure(Protocol, none, 1.0);
    }
    // A link that synced and streamed less than a minute, then dropped:
    // the protocol run is over, the others are not.
    b.failure(Transport, outcome(true, 59, 100), 1.0);
    assert_eq!(
        (
            b.attempts(Transport),
            b.attempts(Local),
            b.attempts(Protocol)
        ),
        (4, 3, 0)
    );
    // A checkpoint that succeeded between attempts ends the local run.
    b.observe_last_save(101);
    assert_eq!(b.attempts(Local), 0);
    // The same `last_save` again ends nothing.
    b.failure(Local, outcome(false, 0, 101), 1.0);
    b.observe_last_save(101);
    assert_eq!(b.attempts(Local), 1);
    // A minute of streaming ends every run.
    b.failure(Transport, outcome(true, HEALTHY_LINK.as_secs(), 101), 1.0);
    assert_eq!(
        (
            b.attempts(Transport),
            b.attempts(Local),
            b.attempts(Protocol)
        ),
        (1, 0, 0)
    );
}

/// Review C1, F1: a failure whose own attempt met its class's reset
/// condition still backs off. A sync that completes and is then rejected the
/// same way, or an install whose checkpoint succeeds before a replicated
/// transaction fails, used to restart at the first delay every time: a full
/// sync every 5-10 s, forever.
#[test]
fn a_failure_after_its_own_reset_condition_still_backs_off() {
    use ReconnectClass::*;
    let mut b = ReconnectBackoff::default();
    let waits: Vec<u64> = (0..7)
        .map(|_| b.failure(Protocol, outcome(true, 3, 0), 1.0).as_secs())
        .collect();
    assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
    let mut b = ReconnectBackoff::default();
    b.observe_last_save(100);
    let waits: Vec<u64> = (0..6i64)
        .map(|i| {
            // Each install checkpoints (last_save moves) inside the attempt.
            b.failure(Local, outcome(true, 1, 101 + i), 1.0).as_secs()
        })
        .collect();
    assert_eq!(waits, [10, 20, 40, 80, 160, 300]);
}

/// A primary that accepts and closes at once: every attempt connects, and
/// fails. The delays grow (a connect no longer resets them), where they
/// stayed at 2 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connect_does_not_reset_the_back_off() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let replica = node(true, true).await;
    let link = spawn_link(&replica, addr.to_string());
    let mut accepted = Vec::new();
    while accepted.len() < 4 {
        let (sock, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
            .await
            .expect("the replica retries")
            .unwrap();
        accepted.push(Instant::now());
        drop(sock);
    }
    link.abort();
    let gaps: Vec<Duration> = accepted.windows(2).map(|w| w[1] - w[0]).collect();
    // Transport: [1, 2] s, then [2, 4] s, then [4, 8] s.
    assert!(gaps[2] >= Duration::from_millis(3_900), "{gaps:?}");
    assert!(gaps[2] > gaps[0], "{gaps:?}");
    let info = replica.state.replicas.retry.info();
    assert_eq!(info.last_class, "transport");
    assert!(info.attempts >= 3, "{info:?}");
}

// ── T-C3 ─────────────────────────────────────────────────────────────────

/// A replica whose every full-sync checkpoint fails (its snapshot path is a
/// directory) took a full sync from its primary every 2 s. Now at most one
/// per first local delay (5 s), and fewer as the delay grows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_full_sync_checkpoint_does_not_storm_the_primary() {
    let dir = files("6oi9_c3");
    let primary = node(false, true).await;
    write(&primary, set("c3:a", "1")).await;
    let replica = replica_with_files(&dir).await;
    std::fs::create_dir_all(dir.0.join("dump.rdb")).unwrap();
    let addr = serve_replicas(&primary).await;
    let started = Instant::now();
    let link = spawn_link(&replica, addr.to_string());
    let window = Duration::from_secs(12);
    tokio::time::sleep(window).await;
    link.abort();
    let (_, full) = primary.state.replicas.syncs();
    let bound = window.as_secs().div_ceil(5);
    assert!(
        full >= 1 && full <= bound,
        "{full} full syncs in {:?} (at most {bound})",
        started.elapsed()
    );
    let info = replica.state.replicas.retry.info();
    assert_eq!(info.last_class, "local", "{info:?}");
    // Repaired: the next attempt synchronizes.
    std::fs::remove_dir_all(dir.0.join("dump.rdb")).unwrap();
    let _link = spawn_link(&replica, addr.to_string());
    wait_for(&replica.store, "c3:a", bulk("1")).await;
}

// ── T-C4 ─────────────────────────────────────────────────────────────────

#[test]
fn a_failed_autosave_waits_longer_each_time_up_to_five_minutes() {
    let upper: Vec<u64> = (1..=8)
        .map(|k| autosave_retry_delay(k, 1.0).as_secs())
        .collect();
    assert_eq!(upper, [10, 20, 40, 80, 160, 300, 300, 300]);
    // The first retry is 5-10 s after the failure: Redis's 5 s is the floor.
    assert_eq!(autosave_retry_delay(1, 0.0), Duration::from_secs(5));
    let mut p = AutosavePacing::default();
    assert!(p.may_attempt(0, 1_000));
    let not_before = p.failed(1_000, 1.0);
    assert_eq!(not_before, 11_000);
    assert!(!p.may_attempt(10_999, 1_000));
    assert!(p.may_attempt(11_000, 1_000));
    assert_eq!(p.failed(11_000, 1.0), 31_000, "the second waits 20 s");
    // Any successful checkpoint meanwhile (an operator's SAVE) ends it.
    assert!(p.may_attempt(12_000, 1_001));
    assert_eq!(p.failed(12_000, 1.0), 22_000, "from 10 s again");
    p.succeeded(1_002);
    assert!(p.may_attempt(7_001, 1_002));
}

/// A node whose snapshot cannot be written: the autosave is retried after
/// 5-10 s, not every second; `SAVE` still runs at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_autosave_is_paced_and_save_is_not() {
    let dir = files("6oi9_c4");
    let base = node(false, true).await;
    let aof = AofWriter::open(dir.0.join("append.aof"), AofSync::EverySec)
        .await
        .unwrap();
    let state = ServerState::for_tests_with_aof(
        Arc::new(SnapshotConfig {
            path: dir.0.join("dump.rdb"),
            last_save: AtomicI64::new(0),
            checkpoint_id: AtomicU64::new(0),
        }),
        ReplHub::new(),
        false,
        Some(Arc::new(aof)),
    );
    let node = Node { state, ..base };
    std::fs::create_dir_all(dir.0.join("dump.rdb")).unwrap();
    node.store.execute(set("c4:k", "v"));
    node.store.mark_dirty();
    let failures = || node.state.persistence_failures.load(Ordering::Relaxed);
    let autosave = tokio::spawn(run_autosave(
        Arc::clone(&node.store),
        Arc::clone(&node.state),
        parse_save_conditions("1:1").unwrap(),
    ));
    until("the first autosave", 5, || failures() >= 1).await;
    let first = Instant::now();
    let info = node.state.replicas.retry.info();
    assert!(
        (1..=10).contains(&info.autosave_next_attempt_s),
        "paced, and INFO says for how long: {info:?}"
    );
    // An operator's SAVE is never paced.
    let before = failures();
    assert!(node.state.save(&node.store).await.is_err());
    assert_eq!(failures(), before + 1);
    // No paced retry before 5 s after the first failure (it used to come
    // after 1 s). Checked from the first failure, whatever the SAVE took.
    while first.elapsed() < Duration::from_millis(4_800) {
        assert_eq!(
            failures(),
            before + 1,
            "retried {:?} after the first failure",
            first.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    until("the paced retry", 8, || failures() >= before + 2).await;
    autosave.abort();
}

// ── T-C5 ─────────────────────────────────────────────────────────────────

/// A primary that speaks another protocol: a protocol failure, so the
/// replica waits 5–10 s. Promoted meanwhile, it stops at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promotion_during_a_long_back_off_takes_effect_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = sock.write_all(b"NOPE").await;
            let _ = sock.read(&mut [0u8; 16]).await;
        }
    });
    let replica = node(true, true).await;
    let link = spawn_link(&replica, addr.to_string());
    until("the protocol failure", 5, || {
        replica.state.replicas.retry.info().last_class == "protocol"
    })
    .await;
    let info = replica.state.replicas.retry.info();
    assert!(info.next_retry_ms >= 4_000, "a long wait: {info:?}");
    let promoted = Instant::now();
    replica.state.promote_to_primary(&replica.store).await;
    tokio::time::timeout(Duration::from_secs(1), link)
        .await
        .expect("the link task ended at once")
        .unwrap();
    assert!(promoted.elapsed() < Duration::from_secs(1));
}

/// `INFO replication` on a replica reports the back-off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_reports_the_replicas_back_off() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = sock.write_all(b"NOPE").await;
        }
    });
    let replica = node(true, true).await;
    let link = spawn_link(&replica, addr.to_string());
    until("the protocol failure", 5, || {
        replica.state.replicas.retry.info().attempts >= 1
    })
    .await;
    let body = render_info(
        &["replication".to_string()],
        server_facts(),
        &replica.store,
        replica.store.keyspace_sample(),
        true,
        replica.state.replicas.info().await,
        0,
        LiveQueryStats::default(),
        0,
        RouteStatsSnapshot::default(),
        &NodeStatus::of(&replica.state),
    );
    link.abort();
    assert!(
        body.contains("recached_replica_sync_attempts:1\r\n"),
        "{body}"
    );
    assert!(
        body.contains("recached_replica_last_error_class:protocol\r\n"),
        "{body}"
    );
    let next: u64 = body
        .split("recached_replica_next_retry_ms:")
        .nth(1)
        .and_then(|r| r.split("\r\n").next())
        .and_then(|v| v.parse().ok())
        .expect("next retry");
    assert!((1..=10_000).contains(&next), "{body}");
}
