//! A replica's apply path, in process (6O-I9 PR-A): what one replicated
//! record costs a replica, bare and in transaction groups, with an AOF.
//!
//! PR-A counts every applied record as a change (one relaxed atomic add
//! each). This measures the apply path it adds to, so the cost can be
//! compared between builds with and without the count:
//!
//! ```text
//! cargo test --release -p recached --bin recached-server bench_replica_apply -- --ignored --nocapture
//! ```
//!
//! Prints one line per shape: records, wall and process CPU nanoseconds
//! per record. One current-thread runtime, so the applier runs alone.

use super::replication_dedup::node;
use super::*;

/// User + system CPU seconds of this process.
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = stat.rsplit_once(')').map_or("", |(_, r)| r);
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|f| f.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (ticks(11) + ticks(12)) / 100.0
}

#[test]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
fn bench_replica_apply() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir =
            std::env::temp_dir().join(format!("recached_6oi9_apply_bench_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = node(true, true).await;
        let aof = AofWriter::open(dir.join("append.aof"), AofSync::EverySec)
            .await
            .unwrap();
        let hub = ReplHub::new();
        hub.configure_dedup(true);
        let state = ServerState::for_tests_with_aof(
            Arc::new(SnapshotConfig {
                path: dir.join("dump.rdb"),
                last_save: AtomicI64::new(0),
                checkpoint_id: AtomicU64::new(0),
            }),
            hub,
            true,
            Some(Arc::new(aof)),
        );
        let (store, tx, watches) = (base.store, base.tx, base.watches);
        let records: usize = std::env::var("BENCH_RECORDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(400_000);
        let value = vec![b'x'; 32];
        let frame =
            |i: usize| resp_push(&[b"SET", format!("k:{}", i % 100_000).as_bytes(), &value]);
        for (shape, group) in [("bare", 1usize), ("group100", 100), ("group10000", 10_000)] {
            // Fresh files per shape: the AOF is truncated by a checkpoint.
            state.save(&store).await.unwrap();
            let (wall0, cpu0) = (std::time::Instant::now(), cpu_seconds());
            let mut i = 0;
            while i < records {
                if group == 1 {
                    apply_repl_frame_for_tests(&store, &state, &tx, &watches, &frame(i))
                        .await
                        .unwrap();
                    i += 1;
                } else {
                    let frames: Vec<Vec<u8>> = (i..i + group).map(frame).collect();
                    apply_repl_group_for_tests(&store, &state, &tx, &watches, frames)
                        .await
                        .unwrap();
                    i += group;
                }
            }
            state.aof.as_ref().unwrap().flush().await.unwrap();
            let wall = wall0.elapsed().as_secs_f64();
            let cpu = cpu_seconds() - cpu0;
            println!(
                "BENCH_REPLICA_APPLY shape={shape} records={i} wall_ns_per_record={:.1} \
                 cpu_ns_per_record={:.1} dirty={}",
                wall * 1e9 / i as f64,
                cpu * 1e9 / i as f64,
                store.dirty_count()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}
