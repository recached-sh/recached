//! 6O-I9 PR-C2: persistence and replica-link reporting (D10c).
//!
//! - T-C6: a failure that repeats per write is logged once per window per
//!   operation, with an exact summary and a recovery line; the metrics count
//!   every failure.
//! - T-C8: `INFO` reports a replica's link through its life, and a node's
//!   persistence status, with Redis's field names; nothing secret leaks.
//! - T-C9 (in-process half): no log call is made while the all-write
//!   barrier or `save_lock` is held, on any checkpoint path (C-8a). The
//!   other half, a real server with a blocked stdout, is `log_stall_6oi9`.

use super::replication_dedup::{Node, node, serve_replicas, wait_for};
use crate::oplog::{LOG_WINDOW, Level, UnderBarrier};
use crate::*;
use core_engine::cmd::{Command, SetOptions};
use core_engine::resp::Value;
use std::path::PathBuf;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "recached_6oi9_reports_{name}_{}_{}",
        std::process::id(),
        next_conn_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn snap_config(path: PathBuf) -> Arc<SnapshotConfig> {
    Arc::new(SnapshotConfig {
        path,
        last_save: AtomicI64::new(0),
        checkpoint_id: AtomicU64::new(0),
    })
}

async fn state_with_aof(dir: &std::path::Path, is_replica: bool) -> Arc<ServerState> {
    let aof = AofWriter::open(dir.join("append.aof"), AofSync::EverySec)
        .await
        .unwrap();
    let hub = ReplHub::new();
    hub.configure_dedup(true);
    ServerState::for_tests_with_aof(
        snap_config(dir.join("dump.rdb")),
        hub,
        is_replica,
        Some(Arc::new(aof)),
    )
}

fn efbig() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::FileTooLarge,
        "File too large (os error 27)",
    )
}

fn set(key: &str, value: &str) -> Command {
    Command::Set(key.into(), value.as_bytes().to_vec(), SetOptions::default())
}

fn bulk(s: &str) -> Value {
    Value::BulkString(Some(s.as_bytes().to_vec()))
}

fn info_fields(body: &str) -> HashMap<String, String> {
    body.split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn render(state: &ServerState, store: &KeyValueStore, section: &str) -> HashMap<String, String> {
    info_fields(&render_info(
        &[section.to_string()],
        server_facts(),
        store,
        store.keyspace_sample(),
        state.is_replica(),
        ReplInfo::default(),
        0,
        LiveQueryStats::default(),
        0,
        RouteStatsSnapshot::default(),
        &NodeStatus::of(state),
    ))
}

// ── T-C6 ─────────────────────────────────────────────────────────────────

/// 10,000 failing appends in one window: one full line, then one summary
/// with the exact count; the failure counter has all 10,000; the first
/// successful checkpoint after them logs the recovery.
#[tokio::test]
async fn a_burst_of_append_failures_logs_two_lines_and_counts_them_all() {
    let d = dir("burst");
    let state = state_with_aof(&d, false).await;
    let store = KeyValueStore::new();
    for _ in 0..10_000 {
        state.record_persistence_failure("aof_append", &efbig());
    }
    let lines = state.reports.limiter.emitted.lock().unwrap().clone();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, Level::Error);
    assert!(
        lines[0].1.starts_with(
            "persistence failure; client writes are disabled (operation aof_append: File too large"
        ),
        "{lines:?}"
    );
    assert_eq!(state.persistence_failures.load(Ordering::Relaxed), 10_000);
    assert!(!state.persistence_is_healthy());

    state.reports.limiter.tick_at(Instant::now() + LOG_WINDOW);
    let lines = state.reports.limiter.emitted.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1]
            .1
            .starts_with("aof_append: 9999 more failure(s) in the last"),
        "{lines:?}"
    );

    // Recovery: a successful checkpoint marks persistence healthy again,
    // and says after how many failures.
    let mut report = crate::oplog::Deferred::default();
    state.checkpoint_locked(&store, &mut report).await.unwrap();
    assert!(state.persistence_is_healthy());
    let said: Vec<&str> = report.lines().iter().map(|(_, _, l)| l.as_str()).collect();
    assert!(said[0].starts_with("Snapshot saved: 0 entries"), "{said:?}");
    assert_eq!(said[1], "AOF truncated after snapshot save", "{said:?}");
    assert!(
        said[2].starts_with("persistence healthy again after 10000 failure(s) over"),
        "{said:?}"
    );
    report.emit();
    let _ = std::fs::remove_dir_all(&d);
}

/// The AOF writer's own lines (a torn write cut back) are limited the same
/// way, and its first successful write after them is logged as a recovery.
/// `aof_last_write_status` follows the writes.
#[tokio::test]
async fn the_writers_torn_write_lines_are_limited_and_its_recovery_logged() {
    let d = dir("writer");
    let aof = AofWriter::open(d.join("append.aof"), AofSync::EverySec)
        .await
        .unwrap();
    let frame = resp_push(&[b"SET", b"k", b"v"]);
    for _ in 0..500 {
        aof.inject_fault(AofFault::TornThenFail(5, std::io::ErrorKind::StorageFull));
        assert!(aof.append(&frame).await.is_err());
    }
    assert!(!aof.last_write_ok());
    let lines = aof.reported_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0]
            .1
            .starts_with("AOF write failed after 5 byte(s); cut the torn frame back"),
        "{lines:?}"
    );
    aof.tick_reports_at(Instant::now() + LOG_WINDOW);
    let lines = aof.reported_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1]
            .1
            .starts_with("aof_write: 499 more failure(s) in the last"),
        "{lines:?}"
    );
    aof.append(&frame).await.unwrap();
    assert!(aof.last_write_ok());
    let lines = aof.reported_lines();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[2]
            .1
            .starts_with("aof_write: succeeded again after 500 failure(s)"),
        "{lines:?}"
    );
    // The file is whole: every torn fragment was cut, the last frame kept.
    let bytes = std::fs::read(d.join("append.aof")).unwrap();
    assert_eq!(bytes, frame);
    let _ = std::fs::remove_dir_all(&d);
}

// ── T-C8 ─────────────────────────────────────────────────────────────────

/// `INFO persistence`: Redis's `rdb_last_bgsave_status` and
/// `aof_last_write_status`, and the health latch, through a failing
/// append, a failing checkpoint, and the checkpoint that repairs both.
#[tokio::test]
async fn info_persistence_reports_write_checkpoint_and_health_status() {
    let d = dir("status");
    let state = state_with_aof(&d, false).await;
    let store = KeyValueStore::new();
    let fields = render(&state, &store, "persistence");
    assert_eq!(fields["aof_last_write_status"], "ok");
    assert_eq!(fields["rdb_last_bgsave_status"], "ok");
    assert_eq!(fields["recached_persistence_healthy"], "1");

    let aof = state.aof.as_ref().unwrap();
    aof.inject_fault(AofFault::Fail(std::io::ErrorKind::StorageFull));
    state.on_write(&resp_push(&[b"SET", b"a", b"1"])).await;
    let fields = render(&state, &store, "persistence");
    assert_eq!(fields["aof_last_write_status"], "err");
    assert_eq!(fields["recached_persistence_healthy"], "0");
    assert_eq!(fields["rdb_last_bgsave_status"], "ok");

    // A checkpoint that cannot write its snapshot.
    std::fs::create_dir_all(d.join("dump.rdb")).unwrap();
    assert!(state.save(&store).await.is_err());
    let fields = render(&state, &store, "persistence");
    assert_eq!(fields["rdb_last_bgsave_status"], "err");
    assert_eq!(fields["recached_persistence_healthy"], "0");

    std::fs::remove_dir_all(d.join("dump.rdb")).unwrap();
    state.save(&store).await.unwrap();
    let fields = render(&state, &store, "persistence");
    assert_eq!(fields["rdb_last_bgsave_status"], "ok");
    assert_eq!(
        fields["aof_last_write_status"], "ok",
        "the marker was written"
    );
    assert_eq!(fields["recached_persistence_healthy"], "1");
    let _ = std::fs::remove_dir_all(&d);
}

/// Accept one replication connection on `listener` and relay it to `to`
/// until either side closes, or until the returned handle is aborted.
async fn relay_one(
    listener: &TcpListener,
    to: std::net::SocketAddr,
) -> tokio::task::JoinHandle<()> {
    let (mut inbound, _) = listener.accept().await.unwrap();
    tokio::spawn(async move {
        let mut outbound = TcpStream::connect(to).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
    })
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn spawn_link(replica: &Node, primary: String, password: Option<String>) {
    let (store, state, tx, watches) = (
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        replica.tx.clone(),
        Arc::clone(&replica.watches),
    );
    tokio::spawn(run_repl_client(
        primary, store, state, password, None, tx, watches, None,
    ));
}

/// `INFO replication` on a replica: `master_*` through a link that fails
/// before it ever streamed, streams, then is cut by the primary's side.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_replication_follows_the_link_through_its_life() {
    let primary = node(false, true).await;
    let upstream = serve_replicas(&primary).await;
    execute_ordered_write(
        &set("life:a", "1"),
        &primary.tx,
        0,
        &primary.state,
        &primary.watches,
        &primary.store,
    )
    .await;
    let replica = node(true, true).await;
    // Every connection to `front` is the test's to answer.
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_addr = front.local_addr().unwrap();
    spawn_link(&replica, front_addr.to_string(), None);

    // 1. The first connection is closed at once: down, never up.
    let (first, _) = front.accept().await.unwrap();
    drop(first);
    until("the first attempt to end", || {
        !replica
            .state
            .replicas
            .link
            .info()
            .unwrap()
            .last_error
            .is_empty()
    })
    .await;
    let f = render(&replica.state, &replica.store, "replication");
    assert_eq!(f["role"], "slave");
    assert_eq!(f["master_host"], "127.0.0.1");
    assert_eq!(f["master_port"], front_addr.port().to_string());
    assert_eq!(f["master_link_status"], "down");
    assert_eq!(f["master_sync_in_progress"], "0");
    assert_eq!(f["master_link_down_since_seconds"], "-1", "never up");
    assert_eq!(f["master_last_io_seconds_ago"], "-1", "nothing read yet");
    assert!(!f["recached_replica_last_error"].is_empty(), "{f:?}");

    // 2. The retry is relayed to the real primary: a full sync, then up.
    let relay = relay_one(&front, upstream).await;
    wait_for(&replica.store, "life:a", bulk("1")).await;
    until("the link to stream", || {
        replica.state.replicas.link.info().unwrap().up
    })
    .await;
    let f = render(&replica.state, &replica.store, "replication");
    assert_eq!(f["master_link_status"], "up");
    assert_eq!(f["master_sync_in_progress"], "0");
    assert_eq!(f["master_last_io_seconds_ago"], "0");
    assert!(!f.contains_key("master_link_down_since_seconds"), "{f:?}");

    // 3. The link is cut: down since now, with why.
    relay.abort();
    until("the link to drop", || {
        !replica.state.replicas.link.info().unwrap().up
    })
    .await;
    let f = render(&replica.state, &replica.store, "replication");
    assert_eq!(f["master_link_status"], "down");
    assert_eq!(f["master_link_down_since_seconds"], "0");
    assert!(f["recached_replica_last_error"].contains("closed"), "{f:?}");

    // A primary shows none of it.
    let f = render(&primary.state, &primary.store, "replication");
    assert_eq!(f["role"], "master");
    assert!(!f.contains_key("master_link_status"), "{f:?}");
}

/// The link's error is sanitized: the replication password never appears
/// in `INFO`, and a primary's error text cannot inject a field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_never_shows_the_replication_password_or_injected_fields() {
    let replica = node(true, true).await;
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = front.local_addr().unwrap();
    spawn_link(&replica, addr.to_string(), Some("s3cret-pass".into()));
    // Read the password line, refuse it.
    let (mut sock, _) = front.accept().await.unwrap();
    let mut buf = vec![0u8; 64];
    let _ = sock.read(&mut buf).await.unwrap();
    sock.write_all(b"-NO\n").await.unwrap();
    until("the refusal to be recorded", || {
        !replica
            .state
            .replicas
            .link
            .info()
            .unwrap()
            .last_error
            .is_empty()
    })
    .await;
    let body = render_info(
        &["replication".to_string()],
        server_facts(),
        &replica.store,
        replica.store.keyspace_sample(),
        true,
        ReplInfo::default(),
        0,
        LiveQueryStats::default(),
        0,
        RouteStatsSnapshot::default(),
        &NodeStatus::of(&replica.state),
    );
    assert!(!body.contains("s3cret"), "{body}");
    assert!(
        body.contains("recached_replica_last_error:replication auth rejected"),
        "{body}"
    );

    // An error text with CR/LF stays on its own line.
    replica.state.replicas.link.down(&"bad\r\nrole:master\r\nx");
    let body = render_info(
        &["replication".to_string()],
        server_facts(),
        &replica.store,
        replica.store.keyspace_sample(),
        true,
        ReplInfo::default(),
        0,
        LiveQueryStats::default(),
        0,
        RouteStatsSnapshot::default(),
        &NodeStatus::of(&replica.state),
    );
    assert_eq!(
        body.split("\r\n")
            .filter(|l| l.starts_with("role:"))
            .count(),
        1,
        "{body}"
    );
}

// ── T-C9, in process ─────────────────────────────────────────────────────

/// Run `body` with a subscriber that records every log call made on this
/// thread while the barrier or `save_lock` is held. The tests are
/// current-thread, so every task they spawn runs on this thread.
async fn logged_under_barrier<F: std::future::Future<Output = ()>>(body: F) -> Vec<String> {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _guard = tracing::subscriber::set_default(UnderBarrier {
        events: Arc::clone(&events),
    });
    body.await;
    events.lock().unwrap().clone()
}

#[tokio::test]
async fn no_log_call_under_the_barrier_in_save_or_a_failing_save() {
    let d = dir("c8a-save");
    let state = state_with_aof(&d, false).await;
    let store = KeyValueStore::new();
    store.execute(set("k", "v"));
    let events = logged_under_barrier(async {
        state.save(&store).await.unwrap();
        std::fs::remove_file(d.join("dump.rdb")).unwrap();
        std::fs::create_dir_all(d.join("dump.rdb")).unwrap();
        assert!(state.save(&store).await.is_err());
        std::fs::remove_dir_all(d.join("dump.rdb")).unwrap();
        state.save(&store).await.unwrap();
    })
    .await;
    assert!(events.is_empty(), "logged under the barrier: {events:?}");
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test]
async fn no_log_call_under_the_barrier_when_a_replica_is_promoted() {
    let d = dir("c8a-promote");
    let state = state_with_aof(&d, true).await;
    let store = KeyValueStore::new();
    store.set_follower(true);
    let events = logged_under_barrier(state.promote_to_primary(&store)).await;
    assert!(events.is_empty(), "logged under the barrier: {events:?}");
    assert!(!state.is_replica());
    let _ = std::fs::remove_dir_all(&d);
}

/// A replica's full-sync install runs its checkpoint under `save_lock` and
/// the barrier, with an AOF, a sub-replica link to close and a WebSocket
/// client to invalidate: nothing it says is logged before it releases them.
#[tokio::test]
async fn no_log_call_under_the_barrier_in_a_full_sync_install() {
    let primary = node(false, true).await;
    let upstream = serve_replicas(&primary).await;
    for i in 0..100 {
        execute_ordered_write(
            &set(&format!("inst:{i}"), "v"),
            &primary.tx,
            0,
            &primary.state,
            &primary.watches,
            &primary.store,
        )
        .await;
    }
    let d = dir("c8a-install");
    let base = node(true, true).await;
    let state = state_with_aof(&d, true).await;
    state.replicas.configure_backlog(1 << 20);
    let replica = Node { state, ..base };
    let events = logged_under_barrier(async {
        let mut resume = ReplResume::default();
        let mut socket = TcpStream::connect(upstream).await.unwrap();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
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
        .await;
    })
    .await;
    assert_eq!(
        replica.store.execute(Command::Get("inst:99".into())),
        bulk("v"),
        "the install ran"
    );
    assert!(
        std::fs::metadata(d.join("dump.rdb")).is_ok(),
        "and checkpointed the replica's files"
    );
    assert!(events.is_empty(), "logged under the barrier: {events:?}");
    let _ = std::fs::remove_dir_all(&d);
}

/// The detector itself: a log call under the barrier is caught.
#[tokio::test]
async fn the_barrier_check_catches_a_log_call_under_the_barrier() {
    let hub = ReplHub::new();
    let events = logged_under_barrier(async {
        let _all = hub.lock_all_writes().await;
        tracing::info!("under the barrier");
    })
    .await;
    assert_eq!(events.len(), 1, "{events:?}");
    let events = logged_under_barrier(async {
        drop(hub.lock_all_writes().await);
        tracing::info!("after it");
    })
    .await;
    assert!(events.is_empty(), "{events:?}");
}
