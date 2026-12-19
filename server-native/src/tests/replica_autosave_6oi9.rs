//! 6O-I9 PR-A: a replica counts what it applies, so it autosaves (D10a).
//!
//! Before, a replica applied its primary's writes without counting them as
//! changes: `dirty_count()` stayed 0 from one full sync to the next, its
//! autosave never fired, and its AOF grew until the next full sync. A
//! restart then had to replay that whole file in memory.
//!
//! - T-A1: every replicated record a replica applies and logs counts once.
//! - T-A2: the autosave fires on a streaming replica, truncates its AOF and
//!   leaves the link streaming (no full sync).
//! - T-A3: a checkpoint never falls inside a replicated group.
//! - T-A4: a replica of an `expirylog` primary saves what its primary holds,
//!   expired entries included, and restarts from its files to it.
//! - T-A5: a full sync waits for a checkpoint in progress.
//! - T-A6: a promoted replica saves its replicated changes without a client
//!   write.
//! - T-A7: a replica without an AOF saves no sooner than one interval after
//!   its full sync (A1-b).
//! - T-A8: a primary counts each write once.

use super::replica_expirylog_6oh::{Files, aof_words, files, replica_with_files};
use super::replication_dedup::{Node, follow, node, serve_replicas, wait_for};
use super::*;
use core_engine::cmd::{Command, SetOptions};
use core_engine::resp::Value;
use std::time::Duration;

fn bulk(s: &str) -> Value {
    Value::BulkString(Some(s.as_bytes().to_vec()))
}

fn set(key: &str, value: &str) -> Command {
    Command::Set(key.into(), value.as_bytes().to_vec(), SetOptions::default())
}

fn set_frame(key: &str, value: &str) -> Vec<u8> {
    resp_push(&[b"SET", key.as_bytes(), value.as_bytes()])
}

/// A write on `primary` through its ordered path, as a client's.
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

/// `EXEC` of `queue` on `primary`, as a connection runs it: under the
/// guards `EXEC` takes, through the shared transaction path.
async fn exec_on(primary: &Node, queue: Vec<Command>) {
    let _guards = primary
        .state
        .replicas
        .lock_transaction(&queue, std::iter::empty::<&str>())
        .await;
    let pubsub: SharedPubSub = Arc::new(tokio::sync::Mutex::new(PubSubHub::new()));
    let _ = run_transaction_queue(
        queue,
        core_engine::store::clock_ms(),
        &primary.tx,
        1,
        &primary.state,
        &primary.watches,
        &primary.store,
        &pubsub,
    )
    .await;
}

async fn exec(client: &mut WsClient, writes: &[Vec<String>]) {
    client.cmd(&["MULTI"]).await;
    for w in writes {
        let args: Vec<&str> = w.iter().map(String::as_str).collect();
        client.cmd(&args).await;
    }
    let reply = client.cmd(&["EXEC"]).await;
    assert!(matches!(reply, Value::Array(Some(_))), "{reply:?}");
}

fn conditions(spec: &str) -> Vec<SaveCondition> {
    parse_save_conditions(spec).unwrap()
}

async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Every entry of `store`, expired or not, as comparable tuples.
fn entries(store: &KeyValueStore) -> Vec<(String, Vec<u8>, Option<u64>)> {
    let mut out: Vec<_> = core_engine::store::without_expiry(|| store.snapshot())
        .into_iter()
        .map(|e| (e.key, rmp_serde::to_vec(&e.value).unwrap(), e.expires_at_ms))
        .collect();
    out.sort();
    out
}

/// A fresh store restarted from `dir`'s snapshot and AOF, as a restart of
/// the replica as a standalone node would load them.
async fn restart_from(dir: &Files) -> KeyValueStore {
    let store = KeyValueStore::new();
    let loaded = load_snapshot_checkpoint(&store, &dir.0.join("dump.rdb"))
        .await
        .unwrap();
    replay_aof_format(
        &store,
        &dir.0.join("append.aof"),
        loaded.aof_checkpoint,
        true,
    )
    .await
    .unwrap();
    store
}

fn aof_len(dir: &Files) -> u64 {
    std::fs::metadata(dir.0.join("append.aof")).map_or(0, |m| m.len())
}

// ── T-A1 ─────────────────────────────────────────────────────────────────

/// Bare frames, DEDUP envelopes, a group's members, a DEDUP mark and a
/// refusal: each record a replica applies and logs is one change, and
/// `INFO persistence` reports them.
#[tokio::test]
async fn a_replica_counts_every_replicated_record_as_a_change() {
    let replica = node(true, true).await;
    let apply = |bytes: Vec<u8>| {
        let (store, state, tx, watches) = (
            Arc::clone(&replica.store),
            Arc::clone(&replica.state),
            replica.tx.clone(),
            Arc::clone(&replica.watches),
        );
        async move {
            apply_repl_frame_for_tests(&store, &state, &tx, &watches, &bytes)
                .await
                .unwrap()
        }
    };
    let n = 5;
    for i in 0..n {
        apply(set_frame(&format!("a1:bare:{i}"), "v")).await;
    }
    for i in 0..n {
        let frame = set_frame(&format!("a1:dedup:{i}"), "v");
        apply(dedup_wrap("a1-client", i as u64, &frame)).await;
    }
    let m = 7;
    let group: Vec<Vec<u8>> = (0..m)
        .map(|i| set_frame(&format!("a1:group:{i}"), "v"))
        .collect();
    apply_repl_group_for_tests(
        &replica.store,
        &replica.state,
        &replica.tx,
        &replica.watches,
        group,
    )
    .await
    .unwrap();
    apply(dedup_mark_frame("a1-client", 100)).await;
    apply(dedup_refusal_frame("a1-client", 101, "ERR refused")).await;
    let want = (2 * n + m + 2) as u64;
    assert_eq!(replica.store.dirty_count(), want);
    let body = render_info(
        &["persistence".to_string()],
        server_facts(),
        &replica.store,
        replica.store.keyspace_sample(),
        true,
        ReplInfo::default(),
        0,
        LiveQueryStats::default(),
        0,
        RouteStatsSnapshot::default(),
        &NodeStatus::default(),
    );
    assert!(
        body.contains(&format!("rdb_changes_since_last_save:{want}\r\n")),
        "{body}"
    );
    // A checkpoint compacts exactly those.
    replica.state.save(&replica.store).await.unwrap();
    assert_eq!(replica.store.dirty_count(), 0);
}

// ── T-A2 ─────────────────────────────────────────────────────────────────

/// A streaming replica with an AOF and `RECACHED_SAVE=1:1` autosaves on
/// its own: its AOF is truncated, it keeps streaming, and its primary
/// serves it no second full sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streaming_replica_autosaves_without_a_full_sync() {
    let dir = files("6oi9_a2");
    let primary = node(false, true).await;
    let replica = replica_with_files(&dir).await;
    follow(&replica, serve_replicas(&primary).await);
    let autosave = tokio::spawn(run_autosave(
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        conditions("1:1"),
    ));
    write(&primary, set("a2:first", "1")).await;
    wait_for(&replica.store, "a2:first", bulk("1")).await;
    // The key is visible once the install replaced the keyspace; the
    // install records its time after its checkpoint.
    until("the full sync to be recorded", 10, || {
        replica
            .state
            .replicas
            .last_full_sync
            .load(Ordering::Acquire)
            > 0
    })
    .await;
    let installed = replica
        .state
        .replicas
        .last_full_sync
        .load(Ordering::Acquire);
    for i in 0..200 {
        write(&primary, set(&format!("a2:{i}"), "x")).await;
    }
    wait_for(&replica.store, "a2:199", bulk("x")).await;
    assert!(replica.store.dirty_count() > 0, "the stream counted");
    // The autosave runs once a second has passed since the install.
    until("the replica to autosave", 10, || {
        replica.store.dirty_count() == 0
            && replica.state.snap.last_save.load(Ordering::Relaxed) >= installed
            && aof_words(&dir)
                .iter()
                .all(|(_, w)| !w.starts_with("SET a2:"))
    })
    .await;
    // Still streaming, on the same link.
    write(&primary, set("a2:after", "y")).await;
    wait_for(&replica.store, "a2:after", bulk("y")).await;
    let (partial, full) = primary.state.replicas.syncs();
    assert_eq!((partial, full), (0, 1), "no second synchronization");
    // Its files alone give the primary's keyspace.
    for _ in 0..100 {
        if aof_words(&dir).iter().any(|(_, w)| w == "SET a2:after y") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // No checkpoint between reading the snapshot and the AOF. A checkpoint in progress finishes first; none starts after.
    let _held = replica.state.save_lock.lock().await;
    autosave.abort();
    let restored = restart_from(&dir).await;
    assert_eq!(entries(&restored), entries(&primary.store));
}

// ── T-A3 ─────────────────────────────────────────────────────────────────

/// Checkpoints run back to back on the replica while 2,000-member
/// transaction groups stream: every group is in the AOF whole, before or
/// after a checkpoint, and the files alone give the primary's keyspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_checkpoint_never_splits_a_replicated_group() {
    let dir = files("6oi9_a3");
    let primary = node(false, true).await;
    let replica = replica_with_files(&dir).await;
    follow(&replica, serve_replicas(&primary).await);
    write(&primary, set("a3:start", "1")).await;
    wait_for(&replica.store, "a3:start", bulk("1")).await;

    let saving = Arc::new(AtomicBool::new(true));
    let saves = Arc::new(AtomicU64::new(0));
    let saver = {
        let (store, state) = (Arc::clone(&replica.store), Arc::clone(&replica.state));
        let (saving, saves) = (Arc::clone(&saving), Arc::clone(&saves));
        tokio::spawn(async move {
            while saving.load(Ordering::Relaxed) {
                state.save(&store).await.unwrap();
                saves.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };
    let group = |round: usize| -> Vec<Command> {
        (0..2_000)
            .map(|i| set(&format!("a3:{}", i % 500), &format!("{round}:{i}")))
            .collect()
    };
    for round in 0..12 {
        exec_on(&primary, group(round)).await;
    }
    // Wait for those groups, stop checkpointing, then stream more: the
    // groups since the last checkpoint stay in the AOF to inspect.
    write(&primary, set("a3:mid", "1")).await;
    wait_for(&replica.store, "a3:mid", bulk("1")).await;
    saving.store(false, Ordering::Relaxed);
    saver.await.unwrap();
    assert!(
        saves.load(Ordering::Relaxed) > 1,
        "checkpoints ran meanwhile"
    );
    for round in 12..15 {
        exec_on(&primary, group(round)).await;
    }
    write(&primary, set("a3:end", "1")).await;
    wait_for(&replica.store, "a3:end", bulk("1")).await;
    // The AOF's groups are whole: each TXN-BEGIN is followed by exactly its
    // members and TXN-COMMIT, with no checkpoint marker or other record in
    // between.
    for _ in 0..100 {
        if aof_words(&dir).iter().any(|(_, w)| w == "SET a3:end 1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let words: Vec<String> = aof_words(&dir).into_iter().map(|(_, w)| w).collect();
    let begin = format!(
        "RECACHED-CHECKPOINT {}",
        Control::TxnBegin { count: 2_000 }.id()
    );
    let commit = format!(
        "RECACHED-CHECKPOINT {}",
        Control::TxnCommit { count: 2_000 }.id()
    );
    let mut at = 0;
    let mut groups = 0;
    while at < words.len() {
        if words[at] == begin {
            assert!(
                at + 2_001 < words.len(),
                "group at record {at} is cut short"
            );
            assert_eq!(words[at + 2_001], commit, "group at record {at} is split");
            assert!(
                words[at + 1..at + 2_001]
                    .iter()
                    .all(|w| w.starts_with("SET a3:")),
                "group at record {at} holds a foreign record"
            );
            groups += 1;
            at += 2_002;
        } else {
            assert_ne!(words[at], commit, "a commit without its begin at {at}");
            at += 1;
        }
    }
    assert!(groups >= 3, "the streamed groups are in the AOF: {groups}");
    // Restarted from its files alone (no shutdown checkpoint), it has the
    // primary's keyspace.
    let restored = restart_from(&dir).await;
    assert_eq!(entries(&restored), entries(&primary.store));
}

// ── T-A4 ─────────────────────────────────────────────────────────────────

/// A replica of a primary that logs its expirations holds entries past
/// their deadline until the primary's `DEL`. Its autosave keeps them, with
/// their deadlines, its new AOF begins with `FORMAT`, and a restart from
/// its files has exactly the primary's entries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expirylog_replicas_autosave_keeps_what_its_primary_holds() {
    let dir = files("6oi9_a4");
    let primary = node(false, true).await;
    let replica = replica_with_files(&dir).await;
    follow(&replica, serve_replicas(&primary).await);
    let mut client = WsClient::connect(primary.ws).await;
    // Streamed after the full sync, so only an autosave can compact them.
    client.cmd(&["SET", "a4:synced", "1"]).await;
    wait_for(&replica.store, "a4:synced", bulk("1")).await;
    until("the full sync to be recorded", 10, || {
        replica
            .state
            .replicas
            .last_full_sync
            .load(Ordering::Acquire)
            > 0
    })
    .await;
    let installed = replica
        .state
        .replicas
        .last_full_sync
        .load(Ordering::Acquire);
    client.cmd(&["SET", "a4:soon", "1", "PX", "50"]).await;
    client.cmd(&["SET", "a4:later", "2", "EX", "3600"]).await;
    client.cmd(&["SET", "a4:plain", "3"]).await;
    wait_for(&replica.store, "a4:plain", bulk("3")).await;
    // Past its deadline; no sweeper runs in this harness, so the primary
    // still holds it, and has sent no DEL.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        replica.state.writes_expiry_log(),
        "the replica follows the expiry log"
    );
    let autosave = tokio::spawn(run_autosave(
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        conditions("1:1"),
    ));
    until("the replica to autosave", 10, || {
        replica.store.dirty_count() == 0
            && replica.state.snap.last_save.load(Ordering::Relaxed) > installed
    })
    .await;
    // A checkpoint in progress finishes first; none starts after.
    let _held = replica.state.save_lock.lock().await;
    autosave.abort();
    let words = aof_words(&dir);
    assert!(
        words.iter().all(|(_, w)| !w.starts_with("SET a4:")),
        "the autosave compacted the streamed writes: {words:?}"
    );
    assert_eq!(
        words.first().map(|(_, w)| w.clone()),
        Some(format!(
            "RECACHED-CHECKPOINT {}",
            Control::Format {
                features: FORMAT_FEATURES
            }
            .id()
        )),
        "the new AOF begins with FORMAT: {words:?}"
    );
    let restored = restart_from(&dir).await;
    let want = entries(&primary.store);
    assert!(want.iter().any(|(k, _, _)| k == "a4:soon"));
    assert_eq!(entries(&restored), want, "deadlines included");
}

// ── T-A5 ─────────────────────────────────────────────────────────────────

/// A full sync that arrives while a checkpoint holds `save_lock` waits for
/// it; both then complete, and files and memory agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_sync_waits_for_a_checkpoint_in_progress() {
    let dir = files("6oi9_a5");
    let primary = node(false, true).await;
    write(&primary, set("a5:k", "1")).await;
    let replica = replica_with_files(&dir).await;
    // A checkpoint in progress, as far as the install can tell.
    let held = replica.state.save_lock.lock().await;
    follow(&replica, serve_replicas(&primary).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        replica.store.execute(Command::Get("a5:k".into())),
        Value::BulkString(None),
        "the install waited for save_lock"
    );
    drop(held);
    wait_for(&replica.store, "a5:k", bulk("1")).await;
    replica.state.save(&replica.store).await.unwrap();
    let restored = restart_from(&dir).await;
    assert_eq!(entries(&restored), entries(&replica.store));
    assert_eq!(entries(&restored), entries(&primary.store));
}

// ── T-A6 ─────────────────────────────────────────────────────────────────

/// After `REPLICAOF NO ONE`, the replicated writes since the last
/// checkpoint are already counted: the next autosave runs with no client
/// write, and compacts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promoted_replica_saves_its_replicated_changes_without_a_client_write() {
    let dir = files("6oi9_a6");
    let primary = node(false, true).await;
    let replica = replica_with_files(&dir).await;
    follow(&replica, serve_replicas(&primary).await);
    // Streamed, not carried by the full sync: wait for the sync first.
    write(&primary, set("a6:synced", "1")).await;
    wait_for(&replica.store, "a6:synced", bulk("1")).await;
    for i in 0..50 {
        write(&primary, set(&format!("a6:{i}"), "v")).await;
    }
    // Counted once logged, just after it is visible.
    until("the replica to count the stream", 5, || {
        replica.store.dirty_count() >= 50
    })
    .await;
    replica.state.promote_to_primary(&replica.store).await;
    let before = aof_len(&dir);
    tokio::spawn(run_autosave(
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        conditions("1:1"),
    ));
    until("the promoted node to autosave", 10, || {
        replica.store.dirty_count() == 0
    })
    .await;
    assert!(aof_len(&dir) < before, "its AOF was compacted");
}

// ── T-A7 ─────────────────────────────────────────────────────────────────

/// The autosave clock counts from the later of the last checkpoint and the
/// last full sync.
#[test]
fn the_autosave_clock_starts_at_the_later_of_save_and_full_sync() {
    let c = conditions("60:1");
    // No full sync: as before.
    assert!(!autosave_due(1_059, 1_000, 0, 1, &c));
    assert!(autosave_due(1_060, 1_000, 0, 1, &c));
    assert!(!autosave_due(1_060, 1_000, 0, 0, &c), "nothing changed");
    // A full sync at 2,000 on a node whose last save was at 1,000.
    assert!(!autosave_due(2_001, 1_000, 2_000, 5, &c));
    assert!(!autosave_due(2_059, 1_000, 2_000, 5, &c));
    assert!(autosave_due(2_060, 1_000, 2_000, 5, &c));
    // A later save moves it on again.
    assert!(!autosave_due(2_100, 2_090, 2_000, 5, &c));
    // A clock that went backwards saves nothing early.
    assert!(!autosave_due(900, 1_000, 0, 5, &c));
}

/// A replica without an AOF writes no files at its full sync: it does not
/// save at its first replicated write after it, but one interval later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_without_an_aof_saves_one_interval_after_its_full_sync() {
    let d = files("6oi9_a7");
    let primary = node(false, true).await;
    write(&primary, set("a7:k", "1")).await;
    let base = node(true, true).await;
    let hub = ReplHub::new();
    hub.configure_dedup(true);
    hub.configure_backlog(1 << 20);
    let state = ServerState::for_tests(
        Arc::new(SnapshotConfig {
            path: d.0.join("dump.rdb"),
            // An old save: without A1-b, the first write after the full
            // sync would be due at once.
            last_save: AtomicI64::new(1),
            checkpoint_id: AtomicU64::new(0),
        }),
        hub,
        true,
    );
    let replica = Node { state, ..base };
    follow(&replica, serve_replicas(&primary).await);
    wait_for(&replica.store, "a7:k", bulk("1")).await;
    // The full sync is installed: the clock starts no later than now.
    let synced = std::time::Instant::now();
    tokio::spawn(run_autosave(
        Arc::clone(&replica.store),
        Arc::clone(&replica.state),
        conditions("5:1"),
    ));
    write(&primary, set("a7:w", "1")).await;
    wait_for(&replica.store, "a7:w", bulk("1")).await;
    // Without A1-b the old `last_save` makes this write due at once: the
    // autosave would run within about a second.
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    assert!(
        std::fs::metadata(d.0.join("dump.rdb")).is_err(),
        "saved sooner than one interval after the full sync"
    );
    until("the replica to save", 15, || {
        std::fs::metadata(d.0.join("dump.rdb")).is_ok()
    })
    .await;
    // Whole seconds: an interval of 5 s can end 4 s after the install.
    assert!(
        synced.elapsed() >= Duration::from_secs(3),
        "saved {:?} after the full sync",
        synced.elapsed()
    );
    let store = KeyValueStore::new();
    load_snapshot_checkpoint(&store, &d.0.join("dump.rdb"))
        .await
        .unwrap();
    assert_eq!(store.execute(Command::Get("a7:w".into())), bulk("1"));
}

// ── T-A8 ─────────────────────────────────────────────────────────────────

/// A primary with replicas counts each client write once (through its
/// command metrics); fanning it out counts nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_counts_each_write_once() {
    let primary = node(false, true).await;
    let replica = node(true, true).await;
    follow(&replica, serve_replicas(&primary).await);
    let mut client = WsClient::connect(primary.ws).await;
    client.cmd(&["SET", "a8:warm", "1"]).await;
    wait_for(&replica.store, "a8:warm", bulk("1")).await;
    let before = primary.store.dirty_count();
    for i in 0..10 {
        client.cmd(&["SET", &format!("a8:{i}"), "v"]).await;
    }
    exec(
        &mut client,
        &[
            vec!["SET".into(), "a8:t1".into(), "v".into()],
            vec!["SET".into(), "a8:t2".into(), "v".into()],
        ],
    )
    .await;
    wait_for(&replica.store, "a8:t2", bulk("v")).await;
    assert_eq!(primary.store.dirty_count() - before, 12);
}

// ── Review A ─────────────────────────────────────────────────────────────

/// The autosave checks its condition again once `save_lock` is held: a
/// full sync installed while it waited has checkpointed already.
#[tokio::test]
async fn the_autosave_rechecks_once_it_holds_save_lock() {
    let dir = files("6oi9_recheck");
    let replica = replica_with_files(&dir).await;
    let still_due = Arc::new(AtomicBool::new(true));
    let held = replica.state.save_lock.lock().await;
    let waiting = {
        let (store, state, due) = (
            Arc::clone(&replica.store),
            Arc::clone(&replica.state),
            Arc::clone(&still_due),
        );
        tokio::spawn(async move {
            state
                .save_if(&store, || due.load(Ordering::Relaxed))
                .await
                .map(|r| r.is_ok())
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    // What the lock's holder did made the save unnecessary.
    still_due.store(false, Ordering::Relaxed);
    drop(held);
    assert_eq!(waiting.await.unwrap(), None, "no checkpoint ran");
    assert!(std::fs::metadata(dir.0.join("dump.rdb")).is_err());
    assert_eq!(
        replica
            .state
            .save_if(&replica.store, || true)
            .await
            .map(|r| r.is_ok()),
        Some(true)
    );
}

/// A replicated transaction that fails part-way leaves its prefix in the
/// replica's memory only. The replica's autosave must not write that as a
/// checkpoint; its next full sync replaces it. Once promoted, the node
/// serves that memory, and saving it is consistent with what it serves.
#[tokio::test]
async fn a_replica_torn_by_a_failed_group_does_not_autosave_until_resynchronized() {
    let dir = files("6oi9_diverged");
    let replica = replica_with_files(&dir).await;
    let c = conditions("1:1");
    apply_repl_frame_for_tests(
        &replica.store,
        &replica.state,
        &replica.tx,
        &replica.watches,
        &set_frame("dv:k", "not-a-number"),
    )
    .await
    .unwrap();
    // Due, a second after the last save.
    replica.state.snap.last_save.store(1, Ordering::Relaxed);
    assert!(autosave_due_now(&replica.state, &replica.store, &c));
    let failed = apply_repl_group_for_tests(
        &replica.store,
        &replica.state,
        &replica.tx,
        &replica.watches,
        vec![set_frame("dv:a", "1"), resp_push(&[b"INCR", b"dv:k"])],
    )
    .await;
    assert!(failed.is_err(), "the second member fails");
    assert_eq!(
        replica.store.execute(Command::Get("dv:a".into())),
        bulk("1")
    );
    assert!(
        !autosave_due_now(&replica.state, &replica.store, &c),
        "a torn replica does not autosave"
    );
    // A full sync replaces the keyspace and lifts it.
    let primary = node(false, true).await;
    write(&primary, set("dv:fresh", "1")).await;
    follow(&replica, serve_replicas(&primary).await);
    wait_for(&replica.store, "dv:fresh", bulk("1")).await;
    until("the install to finish", 10, || {
        !replica.state.replicas.diverged.load(Ordering::Acquire)
    })
    .await;
    // And promotion lifts it too.
    replica
        .state
        .replicas
        .diverged
        .store(true, Ordering::Release);
    replica.store.mark_dirty();
    replica.state.snap.last_save.store(1, Ordering::Relaxed);
    replica
        .state
        .replicas
        .last_full_sync
        .store(1, Ordering::Relaxed);
    assert!(!autosave_due_now(&replica.state, &replica.store, &c));
    replica.state.promote_to_primary(&replica.store).await;
    assert!(autosave_due_now(&replica.state, &replica.store, &c));
}
