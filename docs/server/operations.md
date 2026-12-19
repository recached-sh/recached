# Operations

Running Recached in production: what it exports, what to alert on, and which limits fail closed.

## Metrics endpoint

Recached serves Prometheus metrics on a separate port from the cache itself, so you can expose it to
your monitoring network without exposing the data plane.

```bash
RECACHED_METRICS_PORT=9090 recached-server
curl http://127.0.0.1:9090/metrics
```

The port is set by [`RECACHED_METRICS_PORT`](/server/configuration#environment-variable-reference)
and binds to the same host as `RECACHED_BIND`.

::: warning The metrics port has no authentication
It inherits `RECACHED_BIND` but not `RECACHED_PASSWORD`. Anything that can reach the port can read
your metrics — including key hit/miss volume and per-command traffic. Bind it to a private interface
or firewall it.
:::

## What is exported

Traffic metrics are event-driven:

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `recached_commands_total` | counter | `command` | Commands executed, by command name. |
| `recached_command_errors_total` | counter | `command` | Commands that returned an error, by command name. |
| `recached_connections_total` | counter | `type` = `tcp` \| `ws` | Connections accepted since start, split by transport. |
| `recached_connections_active` | gauge | — | Connections currently open (TCP and WebSocket combined). |
| `recached_keyspace_hits_total` | counter | — | Reads that found a live key. |
| `recached_keyspace_misses_total` | counter | — | Reads that found nothing or an expired key. |
| `recached_command_duration_seconds` | histogram | `command` | End-to-end store execution time by command. |

### Persistence and queue health

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `recached_persistence_healthy` | gauge | — | `1` while persistence is healthy; `0` after an AOF or checkpoint failure. Writes then return `MISCONF` until `SAVE` succeeds. |
| `recached_persistence_errors_total` | counter | `operation` | Persistence failures by operation; `operation="all"` is the aggregate. |
| `recached_snapshot_saves_total` | counter | `status` | Completed and failed checkpoints. |
| `recached_snapshot_duration_seconds` | histogram | — | Time a checkpoint holds the save and all-write barriers. |
| `recached_last_successful_save_timestamp_seconds` | gauge | — | Unix timestamp of the last successful checkpoint. |
| `recached_last_save_age_seconds` | gauge | — | Seconds since the last successful checkpoint. |
| `recached_aof_bytes` | gauge | — | Current AOF file size when AOF is enabled. A restart needs at least this much memory on top of the dataset; see [AOF replay memory](#aof-replay-memory). |
| `recached_log_suppressed_total` | counter | `operation` | Repeated failure lines not written because the first one of their 10-second window was *(0.6)*. The failure itself is still counted in `recached_persistence_errors_total`; see [Log output](#log-output). |
| `recached_log_dropped_total` | counter | — | Persistence and replica-link log lines dropped because log output was blocked and their queue (4,096 lines) was full *(0.6)*. Anything above zero means stdout stopped being read. |
| `recached_replica_link_up` | gauge | — | On a replica: `1` while its link to the primary streams, `0` while it is down or synchronizing *(0.6)*. |
| `recached_replica_backoff_seconds` | gauge | — | On a replica waiting to reconnect: the delay it is waiting out; `0` otherwise *(0.6)*. |
| `recached_replica_reconnects_total` | counter | `class` | A replica's failed attempts to follow its primary, by class: `transport`, `local`, `protocol` *(0.6)*. See [Replica reconnects and retries](#replica-reconnects-and-retries). |
| `recached_notification_overflows_total` | counter | — | WebSocket WATCH/QSUB clients disconnected because their bounded notification queue filled. A TCP `WATCH` never overflows *(0.6)*. |
| `recached_replica_full_resync_total` | counter | — | Full snapshots this replica installed (its first sync included). Each one closes its WebSocket clients with `4001` so they rebuild from the new keyspace; partial resynchronisations are not counted. |
| `recached_sync_lag_disconnects_total` | counter | — | WebSocket sync clients closed (code `4001`) because they fell behind the mutation fan-out far enough to miss frames, or because their replica fully resynchronised. They reconnect and resynchronise via `qstate`, so this is a backpressure signal, not data loss — but a sustained rate means clients cannot drain as fast as you are writing. |
| `recached_pubsub_overflows_total` | counter | — | Pub/sub clients disconnected because their bounded delivery queue filled. |
| `recached_dedup_replays_total` | counter | `outcome` | `DEDUP` writes answered from the duplicate-suppression record instead of being run: `duplicate` (`+DUP`, already applied) or `refused` (a remembered permanent refusal, answered again). A steady `duplicate` rate is normal — every reconnect after a lost reply produces some. |
| `recached_sync_write_refusals_total` | counter | `class` | `DEDUP` writes the server refused: `transient` (memory, persistence, read-only replica — the client keeps them queued) or `permanent` (wrong type, bad argument — the client drops them and tells the application). |
| `recached_dedup_barrier_deferrals_total` | counter | — | Writes deferred only because an earlier write from the same client was deferred on the same connection (`CLIENT DEDUPBARRIER ON`). Follows the transient refusals that cause it. |
| `recached_qsub_snapshots_total` | counter | `outcome` | Live-query snapshots: `sent`, or `too_large` — refused for exceeding `RECACHED_MAX_QSUB_INITIAL_KEYS`, so that client's live query is not syncing. |
| `recached_qsub_snapshot_duration_seconds` | histogram | — | Time to build a live-query snapshot. It is taken under every write barrier, so this is also how long writers waited for it. |
| `recached_qsub_snapshot_keys_examined` | histogram | — | Keys a live-query snapshot examined to find its matches. A pattern with a literal prefix (`tenant:a:*`) examines only keys sharing that prefix; one beginning with `*` or `?` examines the whole keyspace, under the write barrier — prefer patterns with a literal prefix. |
| `recached_scope_denials_total` | counter | `reason` | Commands refused on scope-limited WebSocket connections. A misconfigured scope fails silently from the server's side — the page just stops working — so this is the signal that it happened. `reason="admin"` is refused by design and is normally non-zero; the other three mean something is wrong. `read_only` is a grant that is too narrow (the key is granted `r=`, the command writes), `out_of_scope` a grant that is missing entirely, and `no_token` a client issuing commands before `SYNC TOKEN`. A rising `read_only` after a deploy usually means a page was given a write it was never granted. |

### Capacity and sync

Sampled every 5 seconds, because these are levels rather than events.

| Metric | Type | Meaning |
|---|---|---|
| `recached_memory_bytes` | gauge | Incremental logical bytes for stored keys and values. This is not process RSS. Compare it with `RECACHED_MAX_MEMORY`. |
| `recached_keys` | gauge | Maintained stored-key count. Expired entries remain until bounded active expiry removes them. Compare it with `RECACHED_MAX_KEYS`. |
| `recached_evictions_total` | counter | Keys evicted since start. A rising rate means the cache is working at its cap. |
| `recached_replicas_connected` | gauge | Replicas currently attached to this primary. |
| `recached_live_queries` | gauge | Registered `QSUB` patterns across all connections. |
| `recached_watched_keys` | gauge | Keys under `WATCH`. |
| `recached_dedup_clients_tracked` | gauge | Clients with duplicate-suppression high-water marks in memory. |
| `recached_replication_queue_depth` | gauge | Deepest replica send queue, in frames — work the primary has not yet put on the wire. |
| `recached_replication_queue_bytes` | gauge | Bytes charged to the deepest replica send queue against `RECACHED_REPL_BUFFER_BYTES`: each queued frame's encoded size plus 128 (0.6; before, the encoded size alone). |
| `recached_replication_lag_frames` | gauge | Frames the furthest-behind replica has been sent but has not acknowledged applying. Zero means every replica is caught up. |
| `recached_replication_backlog_bytes` | gauge | Bytes retained for partial replica resynchronization. |
| `recached_replication_syncs_total` | counter | Full and partial synchronizations, labeled by `type`. |
| `recached_replication_sync_duration_seconds` | histogram | Initial full or partial synchronization time, labeled by `type`. |
| `recached_replication_disconnects_total` | counter | Replica disconnects caused by the frame or byte queue limit, labeled by `reason`. |

Recached does not implement `SLOWLOG`. The command histogram identifies which command class is slow; use client-side tracing when you need individual request attribution. Process RSS remains the capacity metric for allocator overhead, network buffers, and fragmentation.

### Reading the two replication gauges

They fail differently, which is why both exist:

- **Queue depth high, lag high** — the primary cannot hand frames off fast enough. The replica's
  channel is backing up, usually a slow or saturated network link. A replica whose queue fills is
  disconnected outright. It resumes from the retained backlog when possible and otherwise receives a fresh snapshot.
- **Queue depth zero, lag high** — everything was written to the socket and the replica is not
  acknowledging it. The frames are in flight, or the replica is applying them slowly, or it is
  wedged. This is the case queue depth alone cannot see, and it is the one worth alerting on.

Lag is measured in frames, not bytes or seconds: one frame is one replicated write command. The
`RCP1` replication handshake rejects incompatible peers; upgrade primary and replicas together.

### What is still not exported

- **Client outbox depth.** That state lives in the browser — read it there with
  `cache.pendingWrites()`.

## Useful queries

```promql
# Command throughput by command
rate(recached_commands_total[1m])

# Error ratio — the single most useful health signal
sum(rate(recached_command_errors_total[5m]))
  / sum(rate(recached_commands_total[5m]))

# Cache hit ratio
sum(rate(recached_keyspace_hits_total[5m]))
  / (sum(rate(recached_keyspace_hits_total[5m])) + sum(rate(recached_keyspace_misses_total[5m])))

# Connection headroom against RECACHED_MAX_CONNECTIONS (default 1024)
recached_connections_active

# WebSocket sync clients specifically
rate(recached_connections_total{type="ws"}[5m])
```

## Suggested alerts

Thresholds are starting points — tune to your traffic.

| Alert | Condition | Why it matters |
|---|---|---|
| Error-rate spike | error ratio > 1% for 5m | Usually a client sending unsupported commands or malformed args after a deploy. |
| Connection saturation | `recached_connections_active` > 80% of `RECACHED_MAX_CONNECTIONS` | New connections are rejected once the semaphore is exhausted — this fails hard, not gracefully. |
| Hit ratio collapse | hit ratio drops sharply vs baseline | Keys expiring faster than expected, an eviction storm, or a cold restart. |
| Traffic flatline | `rate(recached_commands_total[5m]) == 0` while clients are up | The process is alive enough to scrape but not serving. |
| Memory pressure | `recached_memory_bytes` > 80% of `RECACHED_MAX_MEMORY` | Eviction is about to start, or already has. |
| Eviction churn | `rate(recached_evictions_total[5m])` climbing | The working set no longer fits; results will start missing. |
| Replica lost | `recached_replicas_connected` drops | Failover risk — the standby is no longer following. |
| Replica falling behind | `recached_replication_lag_frames` > 1000 for 5m | The standby is not keeping up; a failover now would lose those writes. |
| Persistence unhealthy | `recached_persistence_healthy == 0` | Writes are being refused after an AOF or checkpoint failure. Fix storage, then run `SAVE`. |
| Save stalled | high `recached_snapshot_duration_seconds` or rising `recached_last_save_age_seconds` | Checkpoints pause writers and may be blocked on storage. |
| Replica link down | `recached_replica_link_up == 0` for 1m on a replica | The replica is not following; `INFO replication` says why (`recached_replica_last_error`, `_last_error_class`). |
| Replica failing locally | increase in `recached_replica_reconnects_total{class="local"}` | The replica's own disk or files are failing its full syncs; it retries every 5–300 s until they are fixed. |
| Restart would not fit | `recached_aof_bytes` + process RSS > 80% of the memory limit | The next unclean restart may be killed while it replays the AOF. Run `SAVE`, or tighten `RECACHED_SAVE`. |
| Log output blocked | increase in `recached_log_dropped_total` | Nothing is reading stdout. Lines are being dropped, and other log calls may be stalling the threads that make them. |
| Slow consumers | increase in either overflow counter | A pub/sub, WATCH, or QSUB client cannot drain its bounded queue. |

## Health checking

There is no dedicated HTTP health endpoint. Use the protocol itself:

```bash
# Liveness — is the cache answering?
redis-cli -p 6379 ping        # → PONG

# With auth enabled
redis-cli -p 6379 -a "$RECACHED_PASSWORD" ping
```

For container orchestration:

```yaml
livenessProbe:
  exec:
    command: ["redis-cli", "-p", "6379", "ping"]
  initialDelaySeconds: 5
  periodSeconds: 10
```

The `/metrics` endpoint returning 200 proves the metrics listener is up, **not** that the cache is
healthy — they are separate listeners. Probe the cache port for liveness and require
`recached_persistence_healthy == 1` for write readiness when persistence is enabled.

For a human-readable snapshot at a terminal — uptime, connected clients, keyspace size, replication
role — use [`INFO`](/server/commands#info):

```bash
redis-cli -p 6379 INFO              # all default sections
redis-cli -p 6379 INFO replication  # just the topology
```

`INFO` and Prometheus serve different jobs and neither replaces the other: `INFO` is a point-in-time
snapshot for an operator or a client's ready-check, while `/metrics` carries the per-command
counters, error counts, and history that dashboards and alerts need. Alert on the metrics, not on
scraped `INFO` output.

## Capacity limits

Hard limits compiled into the server. Exceeding them produces errors rather than degradation, so it
is worth knowing where the walls are:

| Limit | Default | Configurable |
|---|---|---|
| Max connections | 1024 | `RECACHED_MAX_CONNECTIONS` |
| Consecutive auth failures before disconnect | 5 | No |
| Read buffer per TCP connection | 64 MB | No |
| Queued commands per `MULTI` | 10,000 | `RECACHED_MAX_MULTI_QUEUE` |
| `WATCH`ed keys per connection | 1,024 | `RECACHED_MAX_WATCHES_PER_CONN` |
| Live queries (`QSUB`) per connection | 64 | `RECACHED_MAX_LIVE_QUERIES` |
| Pub/sub channel and pattern subscriptions per connection | 1,024 | `RECACHED_MAX_PUBSUB_SUBSCRIPTIONS` |
| Keys allowed in a complete live-query initial state | 10,000 | `RECACHED_MAX_QSUB_INITIAL_KEYS` |
| Keys sampled per eviction pass | 10 | `RECACHED_EVICTION_SAMPLE` |
| Replication frame | 512 MB | No |
| WATCH/QSUB delivery queue | 256 messages and 8 MiB per connection | No |
| Pub/sub delivery queue | 256 messages and 8 MiB per connection | No |
| Replica delivery queue | 8 MiB per replica, each frame charged its size plus 128 bytes (65,536 frames at most by default) | `RECACHED_REPL_BUFFER_BYTES` / `RECACHED_REPL_BUFFER` |
| Partial-resync backlog | 16 MiB per primary | `RECACHED_REPL_BACKLOG_BYTES` |
| Glob pattern length (`KEYS`, `SCAN MATCH`, `PSUBSCRIBE`, sync scopes) | 1,024 bytes | No |
| Elements reserved up front for an aggregate | 1,024 | No |
| Client outbox (browser, offline writes) | 10,000 writes | via `sync-client` |

The keyspace cap (`RECACHED_MAX_KEYS`) and memory cap (`RECACHED_MAX_MEMORY`) are configured rather
than compiled — see [Configuration](/server/configuration#environment-variable-reference).

## Backup and restore

Snapshots are MessagePack files at `RECACHED_SAVE_PATH`, written atomically (temp file, fsync,
rename, and directory fsync). A single snapshot read therefore sees a complete old or new file, but
a durable deployment is a checkpoint set: snapshot, `.dedup` and `.dedup-refusals` sidecars, and—when enabled—AOF. Do not
copy those files one by one while writes or another save can run; that can combine files from
different checkpoints.

```bash
# Take a snapshot on demand, then confirm it completed
redis-cli -p 6379 BGSAVE
redis-cli -p 6379 LASTSAVE     # timestamp advances when the save lands

# Stop the server after SAVE, then copy the snapshot, its .dedup and
# .dedup-refusals sidecars,
# and the AOF (when configured), or capture them with one atomic filesystem
# snapshot while the server is paused.
```

Two sidecar files sit next to the snapshot: `.dedup` holds duplicate-suppression high-water marks,
and `.dedup-refusals` (since 0.5) the recent permanent refusals per client. Back them up as part of
the same checkpoint set: without them a restarted server can re-apply a write a client replays, or
answer a refused one as applied. A missing sidecar is a clean first boot; a present but corrupt one is
a startup error. A checkpoint writes them before the snapshot, never after; with an AOF, the AOF also
carries the marks of every write since the checkpoint, inside each write's own record. What that
does and does not guarantee is set out in the [protocol spec](/server/protocol#crash-consistency).

To restore, stop the server, put the snapshot (and its `.dedup` sidecar) at `RECACHED_SAVE_PATH`, and
start it — both load at boot. There is **no import path from a Redis RDB file**; the formats are unrelated.

If AOF is enabled, the AOF replays on top of the snapshot. Losing the AOF while keeping the snapshot
costs you every write since the last save.

## Persistence on replicas

*(0.6)* A replica counts every write it applies from its primary as a change, so it autosaves under
its own `RECACHED_SAVE` / `RECACHED_SAVE_INTERVAL`, as a primary does, and its AOF stays bounded by its
save interval. Before, a replica never counted those writes: its autosave never ran, and its AOF grew
until the next full synchronization, which a crash or a stop that timed out then had to replay
whole. `INFO persistence rdb_changes_since_last_save` now reports the replicated writes since the
replica's last checkpoint.

- The autosave clock starts at the later of the last checkpoint and the last full synchronization
  the replica installed: a replica without an AOF writes no files when it synchronizes, so it saves
  one interval after its first replicated write, not at once.
- A checkpoint on a replica pauses the applying of its primary's writes for as long as the
  checkpoint takes (reads continue). The replica keeps reading its link meanwhile, up to 64 MiB, so a
  short pause does not reach the primary. Watch `recached_snapshot_duration_seconds` at your dataset
  size, and choose the interval accordingly: each checkpoint is one such pause.
- A checkpoint also needs memory: a copy of the keyspace and its serialized form, on top of the
  dataset. Budget at least 2.25 × the process's steady RSS on any node that saves (see the guideline
  below).
- Every restart of a replica whose primary is reachable takes a full synchronization (its resume
  point is held in memory only). Its own files matter before that first synchronization, or when its
  primary is gone and it must be promoted from them.
- `SAVE` and `BGSAVE` work on a replica and write the same checkpoint.
- A replicated transaction that fails part-way on a replica leaves a prefix in its memory that its
  primary's other copies do not have; the replica then resynchronizes in full. Until that full
  synchronization replaces its keyspace, its autosave does not run, so the torn state is never
  written as a checkpoint.

## AOF replay memory

At startup the snapshot is loaded first, then the AOF is replayed on top of it. Replay reads the
whole file into memory before it applies it, so a restart needs memory for **the AOF's logical size
plus the loaded dataset**. A node started where that does not fit is killed by the kernel while it
reads the file.

For every node with an AOF, primary or replica, size the memory available to the process as:

```
memory ≥ max( AOF logical size + RSS,
              1.9 × RSS   if it has a snapshot,
              2.25 × RSS  if it saves )
         + 10% + 256 MiB
```

- **AOF logical size** is the file's size in bytes (`stat -c %s`, `ls -l`), not its usage on disk
  (`du`): a compressing filesystem can store it several times smaller. Its worst case is its size
  just before a checkpoint, about the AOF write rate × the longest save interval that applies at that
  rate.
- **RSS** is the process's resident size with the dataset loaded, after a restart or while running.
  It is not `INFO memory used_memory`, which leaves out table and allocator overhead and can be well
  under half of it for many small keys.
- The 1.9 × (loading a snapshot) and 2.25 × (a checkpoint while running) factors were measured with
  millions of small keys. Measure them on your own dataset before you rely on them: larger values make
  the snapshot a larger share of RSS.

Example: a node writing 14 MB of AOF a second (about 1,800 transactions of 100 `SET`s each) holds
12.6 GB of AOF after the default 900 s interval, so its restart needs about 13 GB for a dataset of a
few tens of megabytes. With `RECACHED_SAVE=900:1,300:100,60:10000` the AOF stays near 0.85 GB.

What the log shows *(0.6)*:

- **Before** the snapshot or the AOF is read: `AOF replay preflight:` with both files' sizes and the
  memory this process may use (its cgroup's `memory.max` less what it uses, and the host's
  `MemAvailable` plus free swap). When the files take more than 80% of it, a warning,
  `AOF replay needs about …`, names the remedies below. It is a warning only: the server still
  starts, because the estimate cannot see page cache or overcommit.
- **During** replay, at most every 10 s: `AOF replay scanning:` / `AOF replay applying:` with bytes and
  records done, the rate and the RSS.
- **After** it: `AOF replayed: N commands ← … (size in seconds, peak RSS …)`, and, after a large file,
  a reminder that a restart does not compact it.

If the process is killed while it loads, its exit status is 137 (`SIGKILL`) and the kernel log has
the reason (`Memory cgroup out of memory: Killed process …`). The preflight warning is the server's
last line. A service manager that restarts on failure restarts it into the same kill every time:
use one of the procedures below.

### Recovering from a large AOF

- **A replica whose primary is reachable:** stop it, move its AOF, snapshot and the snapshot's
  `.dedup` sidecars aside, and start it again as a replica. It takes a full synchronization from its
  primary, which it would have taken anyway, and needs only the memory of a full synchronization.
- **Any node that must recover from its own AOF** (a primary, or a replica whose primary is gone):
  start it once where it has enough memory (a higher memory limit, a larger host, or temporary swap:
  replay is sequential, so swap is slow but works), then run `SAVE` at once. The AOF is truncated,
  and the next start needs only the snapshot.
- **Never truncate or edit the AOF by hand.** That loses writes that were acknowledged.

### Save intervals and stop timeouts

- **Size the save interval for restart memory.** On a node that writes fast, add a short clause so
  the AOF between checkpoints stays inside the memory budget, for example
  `RECACHED_SAVE=900:1,300:100,60:10000`. Each checkpoint pauses writes on a primary, and applying on
  a replica, for its duration.
- **Give a stop enough time for the final save.** `SIGTERM` (and Ctrl-C) runs a last checkpoint,
  which truncates the AOF. A stop that is cut short ends in `SIGKILL` and leaves the whole AOF for the
  next start. Allow for the checkpoint's duration at your dataset size: systemd `TimeoutStopSec`,
  `docker stop -t` or Compose `stop_grace_period` (10 s by default), Kubernetes
  `terminationGracePeriodSeconds`.

## Log output

Recached logs to stdout. Two kinds of line behave differently *(0.6)*:

- **Persistence and replica-link lines** (checkpoint results, AOF write failures, a replica's
  connections, full syncs and errors) are handed to a dedicated thread and are never written while a
  checkpoint holds the write barrier. If stdout stops being read, they queue (up to 4,096 lines),
  then are dropped and counted in `recached_log_dropped_total`; the next line written says how many.
  A shutdown waits up to 5 s for them.
- **Every other line** is still written by the thread that logs it, and waits for stdout like any
  write. Send stdout to a reader that keeps up (journald, the container runtime's log driver). Do not
  send it to a file on the data disk, or to a pipe that can stop being read: on a node with one
  worker thread, one blocked line stops it.

A failure that repeats per write (a full disk failing every AOF append) is logged once per
operation per 10 s: the first in full, then `<operation>: N more failure(s) in the last 10 s (last
error: …)`, and `<operation>: succeeded again after N failure(s) over T s` once it recovers. The
failure counters still count every failure; `recached_log_suppressed_total` counts the lines not
written. A checkpoint's result and the `appendfsync always` stop are never limited.

## Replica reconnects and retries

*(0.6)* A replica waits before it reconnects, for a time set by why the last attempt failed:

| Class | Causes | First wait | Then | Ends when |
|---|---|---|---|---|
| `transport` | the link: refused, reset, closed, timed out, TLS, the primary's queue limit | 1–2 s | doubles, up to 30 s | a link streams for 60 s |
| `local` | this replica's own persistence: its full sync's checkpoint failed, or a replicated transaction failed to apply | 5–10 s | doubles, up to 300 s | any checkpoint succeeds |
| `protocol` | the primary refused this replica (password, mode), or sent what it cannot follow | 5–10 s | doubles, up to 300 s | a synchronization completes |

Each wait is drawn at random from the upper half of its value, so replicas that failed together do
not retry in lock step. A replica whose disk keeps failing therefore asks its primary for a full
synchronization (a snapshot taken under the primary's write barrier) at most every few minutes,
not every 2 s as before. An isolated disconnect of a healthy link still reconnects within 2 s.
`REPLICAOF NO ONE` takes effect at once, also during a long wait.

A failed autosave, on any node, is retried after 5–10 s, then 10–20 s, doubling up to 300 s,
jittered the same way; before, it was retried every second, each time pausing writes for a whole
checkpoint. Any successful checkpoint ends the wait. `SAVE`, `BGSAVE` and the shutdown save are never
delayed. A failed checkpoint refuses writes with `MISCONF` until one succeeds: once storage is fixed,
run `SAVE` to recover at once rather than wait for the paced autosave
(`recached_autosave_next_attempt_s` says how long that is).

A failure that the next attempt would repeat backs off even when the attempt got far: a replica whose
synchronizations complete and are then rejected the same way, or whose install checkpoints before a
replicated transaction fails, still waits longer each time. Errors from the operating system or the
TLS layer count as `transport`, whatever they say.

`INFO replication` on a replica shows the link and the wait: `master_link_status`,
`master_last_io_seconds_ago`, `master_sync_in_progress`, `master_link_down_since_seconds`,
`recached_replica_last_error`, `recached_replica_last_error_class`, `recached_replica_sync_attempts`
and `recached_replica_next_retry_ms`. `INFO persistence` shows `recached_autosave_next_attempt_s` while
a failed autosave waits, and Redis's `rdb_last_bgsave_status` and `aof_last_write_status`.

## Upgrades

Recached is pre-1.0 and the wire protocol is not frozen — see the
[protocol spec](/server/protocol). Read the [changelog](https://github.com/recached-sh/recached/blob/main/CHANGELOG.md)
before upgrading a minor version, and upgrade server and browser SDK together. The replication
protocol identifies itself as `RCP1`; mixed replication protocol versions fail explicitly and are
not supported.

The current versioned snapshot envelope accepts legacy bare-entry snapshots. The reverse is not
guaranteed, so keep a complete copy of the pre-upgrade checkpoint set if you may need to roll back.

**0.4 → 0.5.** The snapshot and `.dedup` formats are unchanged. The AOF gains records a 0.4 server
cannot replay (`DEDUP`-wrapped writes, `RECACHED-DEDUP`, `RECACHED-DEDUP-REFUSED`): to roll back,
run `SAVE` on 0.5 first — it truncates the AOF — then start 0.4. Replicas keep receiving bare
mutations, so a mixed-version primary and replica still replicate; a promoted replica has no
duplicate-suppression marks for the writes it replicated. Upgrade the server before or together with
the browser SDK: writes after `subscribe()` and binary writes reach only a 0.5 server, and against a
0.4 server a 0.5 client silently lacks deferred-write ordering and remembered refusals — see
[version compatibility](/guide/client-support#version-compatibility). A 0.4 server given a 0.5 AOF
without the `SAVE` refuses to start rather than skip the records it cannot read.

**0.5.0 → 0.5.1.** No format changes: snapshots, the AOF and both dedup sidecars are read and
written as by 0.5.0, so either version can follow the other. On startup 0.5.1 truncates an
incomplete record at the end of the AOF (left by a crash mid-append) instead of only skipping it;
0.5.0 left it in place, which made the following restart fail.

**0.5.1 → 0.6.** Snapshot and AOF formats are unchanged; replicas must be upgraded before the
primary, and tokens with claims are refused by 0.5 servers. The full procedure, including rollback,
is in [Upgrading to 0.6](/server/upgrading-0.6).
