# Changelog

All notable changes to Recached are documented here.

## [Unreleased] — 0.6.0

### Security — multi-tenant sync
- **Token expiry is enforced on live connections.** A WebSocket whose sync token expires is closed with code `4002` unless it presented a fresh `SYNC TOKEN` first; before, expiry was checked only when a token was presented and a connection kept its scopes, and its pushes, for its lifetime
- **A replacement token can no longer leave a connection holding the old scope.** Presenting a token that does not cover a held live query, watched key or channel subscription — or that names a different subject — answers the `SYNC TOKEN`, then closes the socket with code `4003`. Before, a user switching from tenant A to tenant B kept receiving tenant A's keychanges, values included
- **`EXEC` re-checks queued commands against the token in force.** A command queued under one token could be executed after swapping to another
- **Pub/sub is scoped on strict connections.** Channels need `chr=` (subscribe) or `chrw=` (subscribe and publish) grants in the token; before, any strict-mode socket — including one that never presented a token — could subscribe to any channel, `PSUBSCRIBE *`, and publish anywhere
- **`DEDUP` state is namespaced by the token's `sub` claim.** Client ids are client-chosen; a second principal reusing one could read the first's remembered refusals (which name keys) or raise its mark so its writes were answered `+DUP` and dropped. Client ids starting with `~` are now reserved on strict connections
- **`SCAN` cursors hold a bounded amount of memory.** Each session keeps a few upcoming keys per index shard, and a key deleted after it was buffered stays allocated until the session moves past it, outside `maxmemory` accounting. With very large keys, 4,096 abandoned sessions could pin tens of GiB. The sessions together now hold at most 256 MiB of key bytes; past that, the sessions idle longest are dropped, as at the 4,096-session cap. Found in the 0.6 review; the sharded index made it 16× worse than the one key per cursor 0.5 held
- **The sync fan-out fails closed.** A mutation that names no keys reaches a scoped connection only when it is keyspace-wide (`FLUSHDB`); before, any write missing from the key extractor would have been pushed to every tenant. `RLCHECK` was such a write — it is never broadcast, so nothing leaked — and is now listed
- Five refused `SYNC TOKEN`s close the socket, as five refused passwords do
- **A push names only keys its receiver may read.** `COPY src dst` and `SINTERSTORE`/`SUNIONSTORE`/`SDIFFSTORE` were pushed to every socket that could read the destination, but the frame names the sources too, so a socket scoped to the destination tenant learned another tenant's key names (and got a frame it could not apply). A multi-key push now reaches a scoped socket only when it may read every key the frame names; live queries and watches on the destination still receive the new value. The `*STORE` case predates 0.6
- **A WebSocket that has not authenticated is pushed nothing.** With `RECACHED_PASSWORD` set and no sync secret, a socket that never sent `AUTH` was refused every command with `NOAUTH` but still received every mutation push — keys and values. Already fixed in [0.5.2](#052-2026-11-17--security-fix) ([GHSA-3f7f-vqch-f76m](https://github.com/recached-sh/recached/security/advisories/GHSA-3f7f-vqch-f76m)) and carried into 0.6: pushes start only once `AUTH` succeeds
- **A push stops at its token's expiry.** Pushes could still be forwarded in the moment between a token's deadline and the connection closing with `4002`
- **An empty `RECACHED_PASSWORD` or `RECACHED_REPL_PASSWORD` is treated as unset.** It was a password that `AUTH ""` matched, while the multitenant profile and the public-replication-bind check both counted it as configured

### Correctness — multi-key atomicity
- **`MSET` and every multi-key write are atomic to readers, as in Redis.** A reader could see part of a multi-key write: an `MGET` answered some keys new and others old, and `GET a` answered new while a later `GET b` answered old. That applied to `MSET`, `DEL k1 k2`, `RENAME`, `RENAMENX`, `COPY`, `SMOVE` and the `*STORE` commands, and also to one-key writes that change their key in several steps (`MSET k 1 k 2`, `RENAME k k`, a pop that empties a collection, a capped write rolled back with `OOM`). It was documented as a limitation of the multi-threaded store. Each write-order stripe now carries a sequence word that only its holder writes. A single-key read waits only behind a multi-key write of its stripe, checked with one load before and one after the read. `MGET`, `EXISTS`, `SINTER`, `SUNION` and `SDIFF` validate their stripes around the read, and fall back to the stripes' locks after four attempts. `MGET` also evaluates every key's expiry at one time, as Redis 7 does. A single-key read also checks a second, multi-step-only word after reading, and reads again if such a write overlapped it. `FLUSHDB` and eviction are not covered ([Concurrency model](docs/server/commands.md#concurrency-model))
- **A transaction's queued commands see one state, as in Redis.** `MULTI GET a GET b EXEC` could answer `a` before and `b` after another connection's `MSET a … b …`, a combination no instant had. `EXEC` reserved the keys of its queued writes and its watched keys, but not the keys its queued reads named, so a write to those keys could land between two queued commands. `EXEC` now reserves, in the same order and under the same closed fast-path gate, every key any queued command reads or writes; a queued `KEYS`, `SCAN` or `DBSIZE` reserves the whole keyspace. Every queued command also runs at the instant `EXEC` began, as in Redis 7, so a key cannot be live to one queued read and expired to the next, and a relative deadline counts from that instant. ([Concurrency model](docs/server/commands.md#concurrency-model))
- **A transaction's writes are atomic to readers outside it, as in Redis.** `MULTI SET a new SET b new EXEC` could be read by another connection's `MGET a b` as `[new, old]`. `EXEC` now applies its queued commands in two phases: first every store change, back to back, with the keyspace stripes of its writes held and marked as one `MSET` marks its keys, so readers wait for that span or see none of it; then, in command order, the AOF (the transaction's frames as one batch), replication, `WATCH`/live-query notifications and WebSocket pushes. No lock a reader waits on is held across a disk or network wait. A key written several times in one transaction is announced once, as its final value. On a capped store, or with `FLUSHDB` in the queue, every reader waits for the span: a 10,000-command transaction there stalls readers for its length. This is visibility on the primary only; replicas and AOF replay still apply a transaction's writes one at a time ([Concurrency model](docs/server/commands.md#concurrency-model))
- **`WATCH` follows Redis 7.2 on expiry and on keys that were absent.** A watched key that was live at `WATCH` and expired before `EXEC` without being touched let the transaction commit; Redis aborts it. `EXEC` now checks, at the transaction's instant and under its guards, every key that was live when watched. Conversely, `DEL` or `FLUSHDB` of a key that was absent at `WATCH`, or the sweeper removing a key that had already expired by then, aborted the transaction; Redis treats both as no change. Each `WATCH` registration now remembers whether its key was live
- **A large change to a key watched over TCP aborts `EXEC` instead of disconnecting the client.** A TCP `WATCH` is compare-and-set only, but each change was queued for it as a copy of the whole value, charged against the connection's 8 MiB notification budget and 256-item queue. A value over the budget, or more than 256 changes before `EXEC`, disconnected the client rather than aborting its transaction (since #157 it could no longer commit). A TCP watcher's notification now only sets the connection's invalidated flag, which `EXEC` reads under its guards. Nothing is copied, charged or queued, so nothing can overflow. A WebSocket watcher is still pushed each change and keeps its queue limits. `WATCH k`, a change, then `UNWATCH` and a transaction in one batch now commits, as in Redis
- `HINCRBYFLOAT` with an infinite increment is refused with `ERR value is NaN or Infinity` before the hash is created, as in Redis 7.2. It used to create an empty hash and then remove it. A library call of `LPUSH`/`RPUSH`/`SADD`/`HSET` with nothing to add is refused, instead of creating an empty key

### Performance — keyspace
- **Creating keys scales with workers.** The ordered key index behind `SCAN` is split into 16 shards by key hash; every key creation used to take one store-wide lock. In process (A/B through the production store, laptop, indicative): new keys at 8 threads 151k → 715k/s, and 109k → 588k/s on a capped store with reservations; one thread unchanged. `SCAN` keeps its contract — byte order, every key present for the whole iteration exactly once, bounded work per call — by merging the shards through a per-cursor frontier: a full `COUNT 10` traversal of 1M keys took 1.03 s against 1.23 s before. **Cost:** live-query (`QSUB`) prefix snapshots take ~1.3× as long (1,000-key prefix 163 → 237 µs; 111,000 keys 38 → 50 ms), and `DBSIZE`/`INFO keyspace` read while keys are being created or evicted can be off by the writes in flight (the key count is now a sum over the shards; capacity admission still reads it exactly)

### Performance — experimental
- **Capped writes can run concurrently** with `RECACHED_CAPPED_RESERVATIONS=on` (off by default). On a store with `RECACHED_MAX_KEYS` or `RECACHED_MAX_MEMORY`, every write took one store-wide lock, so capped `SET` did not scale past one worker. A write that provably fits now reserves its worst-case growth (and a key slot if it creates one) with atomic counters, and runs while other such writes do. A write that may evict, be refused or has no growth bound takes the lock exclusively, as before, so eviction never overlaps a reserved write. Caps hold under 8-thread races to the key and memory limits
- The capacity lock is now a read/write lock: reserved writes share it, everything else holds it exclusively

### Performance — memory
- **A keyspace loaded at once has a tighter key index.** A restart from a snapshot, a replica's full sync and a restore rebuild the index from the keyspace; each shard's ordered set is now built in one pass from a sorted run instead of key by key in hash order, which left its nodes about 70% full. Live heap of 1M restored 32-byte strings: 175.6 → 166.7 bytes per key (−5%); with a TTL 244.8 → 235.9. Keyspaces built by writes are unchanged (182.7)
- **About two thirds less memory per small key than 0.5.1.** Linux RSS per key at 1M keys, 32-byte values (median of 3, fresh process each, Redis 7.2.5 and Valkey 9.1.0 measured alongside): strings 558.6 → 196.1 bytes (Redis 103.6, Valkey 81.7); with a TTL 642.4 → 265.4; three-field hashes 1,102.3 → 369.0. At 1 KiB and 4 KiB values Recached now uses less than either. How:
  - every key is one allocation, shared by the map and its secondary indexes (it was four copies; six with a TTL), and the all-keys index exists only under `allkeys-*` eviction
  - the keyspace table holds 24-byte pointer slots instead of 80-byte inline entries, so its unavoidable empty capacity costs a third as much
  - string values up to 46 bytes are stored inside their 64-byte entry, as Redis's `EMBSTR` does for 44
  - hashes of up to 32 fields, each field and value up to 64 bytes, are packed into one buffer, as Redis's listpack does (`HGET`/`HSET` measured as fast or faster at those sizes)
  - still about 1.9× Redis for small keys: the largest remaining cost is the ordered index that gives `SCAN` its bounded, exactly-once cursor (Redis walks its hash table instead)
- The same change makes writes cheaper in the engine: an overwrite no longer takes the store-wide index lock. In-process `execute` cost (best of 4 interleaved runs × 9 × 1M ops, `core-engine/examples/hotpath.rs`): `SET` overwrite −16%, `INCR` −13%, `SET` + `PEXPIRE` −21%, delete-and-recreate −14%, `HSET` −12%, new keys −6%; `GET` unchanged. Engine only — networked throughput was not measurable on the test host
- `FLUSHDB` returns the keyspace's table capacity instead of keeping it at the high-water mark: RSS retained after flushing 100k × 1 KiB keys fell from 99% to 38%
- **Deleting keys gives the memory back.** A hash table keeps its capacity when entries are removed, and an idle jemalloc kept the pages it had freed, so after `DEL` of 1M keys 0.5.1 stayed 362 bytes/key above idle (266 even after `FLUSHDB`). The keyspace now rebuilds a mostly-empty shard table on each 1-second maintenance tick (one shard at a time, only below ⅛ full), and on Linux jemalloc's background thread returns freed pages: 8 bytes/key above idle 40 s after the `DEL`
- On Linux (glibc) the server runs jemalloc's background purge threads, as Redis does by default (`jemalloc-bg-thread`). Set `_RJEM_MALLOC_CONF=background_thread:false` to turn them off
- **Overwriting a field of a small hash no longer grows it.** `HashMap::insert` reserves room before it finds an existing key, so the first `HSET` overwrite of a hash whose field table was exactly full (3, 7, 14 … fields) doubled the table: +228 bytes of live heap per 3-field hash, which is why overwriting 1M small hashes appeared to double RSS. Measured with a counting allocator: 1M three-field hashes stay at 732 bytes/key of live heap across repeated overwrites, instead of rising to 960. Present since hashes became compact (0.3.4)

### Performance — production paths
- **A write is checked only against the live queries that could match it.** Every changed key was globbed against every registered `QSUB` pattern; live queries are now indexed by exact key or literal prefix, like push routing, and only candidates are globbed. In process, 10,000 live queries and a write no query matches: 71 µs → 0.1 µs. End to end with 1,000 browsers churning live queries under 12,000 writes/s (indicative): 11,857 writes/s, push p99 80 ms, 37 CPU-s per million writes — against 2,994 writes/s, 3.6 s and 396 CPU-s on 0.6 before this change. `INFO recached` adds `qsub_route_exact`, `qsub_route_prefixes`, `qsub_route_broad`, `qsub_route_events`, `qsub_route_candidates` and `qsub_route_matches`. A multi-key command's keychanges now reach a connection in the order the command named the keys
- **A live query's initial state no longer scans the whole keyspace.** `QSUB tenant:a:*` walked every key on the server, under the write barrier that pauses every writer, to find its matches. It now walks only the keys sharing the pattern's literal prefix (everything before the first `*` or `?`) in the ordered key index; every candidate is still glob-matched and the authorization check is unchanged. In process, 100k keys with 0.1% matching: 8.6 ms → 0.07 ms per snapshot (1M keys: 100 ms → 0.7 ms). With 1,000 browsers each re-subscribing a live query while 12,000 writes/s go to other keys (one worker, Linux VM on a shared laptop, indicative): 2,994 → 10,402 writes/s, push latency p99 3.6 s → 0.23 s. Patterns that start with `*` or `?`, and prefixes covering a quarter or more of the keyspace, still scan (measured faster there). New histogram `recached_qsub_snapshot_keys_examined`
Measured with persistence, replication, a memory cap and browser clients switched on — the configurations earlier v0.6 benchmarks (memory-only, no consumer) never ran. Docker Desktop Linux VM on a shared laptop, one worker, memtier pipeline 16: indicative, see `benchmarks/v0.6.0/README.md`.
- **AOF writes are ~20× faster under `everysec`, and hundreds of times faster under `always`.** `everysec` went from ~5,000 writes/s (Redis ~230,000) to ~130,000; `always` from ~300–700/s to ~160,000 pipelined (unpipelined, ~15,000/s, as for Redis on the same VM). The AOF file was a `tokio::fs::File` behind an async lock — a thread-pool round trip per write, and one `fsync` per write under `always`. Appends now share batches (one `write`, and under `always` one `fsync`, for every append waiting), and a TCP connection waits for its pipeline's AOF writes once, just before its replies leave, instead of once per command. Nothing is acknowledged earlier than before: no reply reaches a client before the AOF write of the commands it answers, and with a replica, browser client or watcher attached each write still waits before anyone else sees it. The `everysec` fsync no longer stalls appends while it runs
- **AOF writes from different connections share one `write(2)`.** A connection's commands already shared a batch, but each connection wrote its own as soon as its replies were ready — before the other connections ready on the same worker had run — so with 50 clients on one worker every command was its own `write(2)` (100,000 `SET`s: 100,000 writes, measured with the new `INFO persistence` counters), and AOF `SET` reached ~40% of Redis's throughput at 50 clients against ~100% at one. A connection now yields to the scheduler once before writing, so every connection ready in that pass queues first and one write covers them all, as Redis's event loop does. Counters, one worker, `everysec`, 50 clients: 1.0 → 9.5 commands per `write(2)` unpipelined and 16 → 166 at pipeline 16; one client is unchanged (the yield backs off when nobody joins). Replies wait exactly as before. Throughput on dedicated hardware: see `benchmarks/v0.6.0/6m/`. Writes seen by a replica, browser client or watcher still take one `write(2)` each. `RECACHED_AOF_COALESCE=off` restores the previous behaviour
- **Replicas keep up.** Replica lag under a pipelined write load was 41 ms at the median and up to 6 s at p99; it is now a few milliseconds. The replication sockets lacked `TCP_NODELAY` (a 40 ms delayed-ACK stall on every small frame), and each replicated write cost four system calls on each side; frames are now buffered and acknowledged per burst
- **A memory or key cap no longer serializes every write.** With `RECACHED_MAX_MEMORY` or `RECACHED_MAX_KEYS` set — required by `RECACHED_SECURITY=multitenant` — every write took the all-write barrier, cap reached or not: ~35,000 `SET`/s on one worker and ~18,000 on four. A write that cannot evict now takes only its own key's ordering (~185,000/s on one worker, ~220,000 on four); one that might still takes the barrier, as eviction needs. Capped writes still serialize on the store's capacity check, so they do not yet scale with workers
- **Expired keys leave memory at the rate they expire.** Active expiry examined at most 256 keys a second, and reads only hide an expired key, so any workload expiring keys faster than that kept them resident: under a `SET … EX 1` load the keyspace grew ~3,000 entries a second (Redis stayed flat) and still held 57,000 expired keys 30 s after the load stopped. Each tick now keeps sweeping, 256 keys at a time, while at least a quarter of a sample has expired — up to 25 ms a second, each batch holding the write barrier only for itself. Same test (indicative): every expired key gone within 30 s of the load stopping, RSS back to its start; under an extreme churn (~340,000 `SET … EX 1`/s) a backlog still builds while the load lasts, because of the time budget
- **Browser clients are no longer disconnected by unrelated write traffic.** A WebSocket connection handled one broadcast mutation per wake-up, so a write load on keys none of its scopes covers could outrun it: with 10 connected browsers and ~25,000 writes/s, all 10 were closed with `4001` (sync stream gap) within seconds. It now forwards everything queued per wake-up — 0 disconnects at 10 and 100 browsers in the same test
- **A write is pushed only to the browsers that could see it.** Every mutation used to wake every WebSocket connection on the server, each checking it against its own scopes and discarding what it could not see, so a write cost more for every browser connected, whichever tenant it belonged to. The server now indexes each connection's grants by their literal key prefix (or exact key) and offers a write's push only to the connections whose grants could match it; a write no connection could see builds no push at all. Each connection still checks every push against the scopes it holds, so this selects recipients and never authorizes one; grants with no literal prefix (`*:user1`, or an open-mode socket with no `SYNC`) are offered every push, as before. Unrelated writes no longer count towards a connection's `4001` limit, and a connection's queue is now also capped at 16 MiB. Strict mode, a fixed 12,000 writes/s to keys no browser could see (Docker Desktop VM on a laptop, indicative): with 500 browsers one worker sustained 2,657 writes/s before and 13,204 after, at 346 → 28 CPU-seconds per million writes and a push-latency p99 of 110 → 1.9 ms; with 5,000 browsers on four workers, 2,346 → 10,908 writes/s, and 0 connections closed for a stream gap where 4,755 were. `INFO recached` reports the routing counters (`sync_route_*`, `sync_pushes_*`)

### Performance — server
- **Replies from different connections leave together.** With 50 clients on one worker, each connection flushed its reply the moment its own command ran, spreading the replies across the scheduler pass; a client multiplexing many connections on one thread (redis-benchmark: 25 per thread) then woke for one reply at a time — 0.30–0.48 client sleeps per command against Redis's 0.05 — and every wake-up is kernel work inside the server's `send(2)` (4.1–4.8 µs a call against Redis's 3.6). A connection now yields to the scheduler once before flushing, so the other connections ready on the worker run first and the replies of the pass leave back to back, as Redis writes all replies once per event-loop iteration and as the AOF gate already did for logged writes. A reply waits for at most one scheduler pass of its worker, never a timer. With nobody else ready the yield backs off. Replies are unchanged in content, order and in what they wait for. `RECACHED_REPLY_COALESCE=off` restores immediate flushes. Measurements: `benchmarks/v0.6.0/6o-b/`
- **The connection loop no longer polls a channel that cannot fire.** The notification-overflow arm of a TCP connection's `select!` is armed the first time the connection hands out a subscriber (SUBSCRIBE, PSUBSCRIBE or WATCH), the only ways it can be sent anything, and stays armed; it cost ~440 cycles per command on every other connection. The AOF gate's check for queued batches no longer takes a lock when there are none (every flush without an AOF)
- **`LPUSH`, `RPUSH` and `SADD` are decoded straight from the read buffer and accounted from their own write.** They went through the general parser — a `Value` per argument, then a second copy of each into the command — and then a store path built for multi-key writes: the command cloned to run, and the key looked up twice more for size and TTL accounting. They now take the direct builders and the single-slot accounting `SET` and `HSET` use. A re-added set member allocates nothing. Replies, errors and accounting are unchanged (differential tests against the general path and against Redis 7.2.5). On a store with `RECACHED_MAX_KEYS` or `RECACHED_MAX_MEMORY`, these writes now use the reservation fast path when they fit, as `SET` does. Measurements: `benchmarks/v0.6.0/6o-b/`
- **`DBSIZE` and capacity admission read an exact key count without a lock.** A write to a store with `RECACHED_MAX_KEYS` or `RECACHED_MAX_MEMORY` counted all 64 keyspace shards on every write, under the capacity lock; the key index now publishes its length as it changes. Capped `SET`, in process: +17% at one thread, +11% at two; from four threads the capacity lock itself is still the limit
- **Hot commands run straight from the read buffer.** `GET`, `SET`, `INCR`, `DECR`, `HGET`, `HSET` and `MGET` no longer copy their key and value into a command: a read's value goes from the entry into the reply buffer, and a write is accounted from what it saw under its own lock (one keyspace lookup instead of three). In process (Linux VM, one worker, pipelined, against the 6H build): `SET` −19%, `GET` −16%, `HSET` −24%, `HGET` −15%, `MGET` −19%, one hot `INCR` −30%; allocations per command `SET` 3 → 1, `GET` 2 → 0, `HSET` 4 → 0, `MGET`×4 10 → 0. Replies are byte-for-byte those of the general path (differentially tested, whole and fragmented input)
- Each command looks up its metric handles once instead of twice
- **Writes no longer slow down with the number of connected presence users.** Every write scanned every `ESET`/`EADD` claim under two process-wide locks: with 20,000 presence keys held, `SET` on unrelated keys ran at about 1,100 per second (4 workers). It is now unaffected by them (~490,000 per second on the same host), and a server that never uses `ESET`/`EADD` takes neither lock on a write
- `SADD` no longer copies every member it inserts (+6.7% throughput, −5.6% CPU per request, single worker, pipelined)
- **About a third less CPU per command on the request path.** Measured through the real connection loop in process (RESP in, RESP out, no sockets; Linux VM, one worker, pipelined, best of interleaved runs against the 6G build): `SET` −39%, `HSET` −35%, `MSET` −35%, `INCR` −28%, `GET` −26%, `HGET` −24%. Allocations per pipelined `SET` 15 → 3, `GET` 7 → 2, `INCR` 15 → 2. How:
  - each request frame is decoded in one pass, straight into the command, instead of twice with an intermediate tree, a per-argument buffer and an upper-cased copy of the command name; errors and incomplete-frame handling are unchanged (differentially tested against the old path)
  - a write no longer copies its key and value so the server can log and push it afterwards: the store runs it by reference, and its ordering keys are borrowed
  - per-command latency histograms are looked up once, not per command; `INCR` no longer formats through a temporary string; `MSET` overwrites existing keys in place
- **One hot key now scales across workers instead of collapsing.** In process, Linux VM, 16 connections all incrementing one key: 6G managed 486k `INCR`/s on one worker and 144k on four; this build 954k on one and 1.40M on four. Two causes, both removed:
  - every write took a fair async lock for its replication ordering even when nothing — no AOF, replica, browser client, `WATCH` or presence key — could observe that order; such writes now skip it, through a handshake that makes any consumer, snapshot, `EXEC` or replica attach wait for writes already in flight (see the concurrency model in the commands reference)
  - the store's per-key write lock slept on contention for what is a few-hundred-nanosecond hold; it now spins briefly first
- Reads of one key from several workers no longer write to that key's memory on every `GET` (the access time is stored only when it changes), and a write that leaves a value's size unchanged no longer updates the store-wide memory counter
- Checking whether any browser client is connected no longer takes a lock on every write (one call site still took the broadcast channel's lock on every ordered write until routing replaced it)
- **Replicated writes take one short lock instead of two.** Every write on a primary with replicas took the backlog's and the replica queues' async locks in turn; they are now one synchronous lock, held only to assign the offset and queue the frame, with the backlog metric updated after it. In process (laptop, indicative), with two replicas: 4 writers 227k → 367k writes/s and −24% CPU per write; with 8 browsers also connected, 4 writers 152k → 283k/s and −38% CPU per write. Replication offsets and frames are unchanged

### Fixed — persistence
- **Expiring keys replay as they expired on the primary (6O-H).** The AOF replay evaluated expiry by its own clock at restart, and expirations were never logged. So an expiring counter (`SET … PX`, then `INCR`, logged as `SET … KEEPTTL`) replayed after its deadline came back **permanent**. The same happened to the last part of a partial update (`APPEND`, `HSET`/`HINCRBY`, `RPUSH`/`LPUSH`, `SADD`, `ZADD`). An `LSET` or `RENAME` of a key that had expired by the restart made the server **refuse to start**. The primary now logs a `DEL` for every expiration it acts on: a write that finds a key expired logs it before its own record, also when the write fails or changes nothing, and the active expiry sweep logs what it removes. The AOF replays such a file without evaluating expiry, so it follows the primary's timeline. Redis works the same way. The file says so with a `FORMAT` record at its head, a checkpoint marker older servers skip. A server that does not log its expirations writes RESP pushes rather than arrays, so its records replay as before. An AOF from an older build stays in the old format until the next checkpoint. See *Expiring keys through restarts* in `docs/server/upgrading-0.6.md`. Present since the AOF; found in 6O-E/6O-F
- **An ephemeral key abandoned at a crash no longer swallows the next session's write to it.** At startup the replay discards ephemeral keys whose owner did not survive, but never logged that, so the next replay rebuilt the key under the next session's records and discarded it again with them: an acknowledged `APPEND` was lost. The discards are now logged before the server accepts connections. Found in the 6O-H protocol review; present in 0.5
- **A volatile ephemeral key keeps its deadline through a checkpoint.** The AOF seed rewritten after a `SAVE` carried `ESET`/`EADD` without the key's deadline, so a restart brought it back permanent. Found in the 6O-H protocol review
- **A save that fails after its checkpoint marker no longer reuses the marker's id.** A later save that crashed between its marker and its snapshot then made the replay skip every write in between. Found in the 6O-H protocol review
- **`RECACHED_AOF_SYNC=always` no longer acknowledges a write it could not make durable.** If the AOF `write(2)` or `fdatasync` of a write failed, the affected client still got its normal reply. Persistence latched unhealthy afterwards, but that write had already been reported durable while it was not, and the server kept serving memory that was ahead of its log. Under `always` the server now stops (exit status 74), as Redis does. It stops from the thread that saw the failure, before the failed batch completes, so no client waiting on it or on any later batch is answered, on any transport. A failed fsync from a checkpoint or the shutdown save stops it too. `everysec` and `no` are unchanged. See *AOF failures under `always` stop the server* in `docs/server/configuration.md`. Found in the 6M review (D1)
- **A failed AOF write no longer leaves a torn frame in the middle of the file.** When a `write(2)` failed after part of its batch reached the file (disk full, an I/O error), the fragment stayed, and every later batch was appended after it; a crash before the next snapshot then left an AOF that startup refused as corrupted (startup repairs only a torn *tail*). The writer now cuts off just the torn frame, keeping the frames of the batch that landed whole, as Redis does on a partial AOF write. The cut point is read from the file itself (the AOF is opened in append mode), so it stays right if the file was truncated or appended to from outside, and it never extends the file. If even the cut fails, nothing more is appended until a later attempt, or the next snapshot's truncation, removes the fragment. `INFO persistence` counts these as `recached_aof_torn_writes`. Present since batched AOF writes (0.6 pre-release); found in the 6M review

- **A deadline past what Redis allows no longer stops a restart.** `SET … EXAT`, `SET … EX/PX`, `SETEX`, `PSETEX`, `EXPIRE`, `PEXPIRE`, `EXPIREAT` and `GETEX` accepted any value and saturated the deadline. `SET … EXAT` and `EXPIREAT` then wrote an AOF record with a deadline past `i64::MAX` milliseconds that the replay could not parse, so the server refused to start, and a replica broke its link on the frame. Every expiry form now follows Redis 7.2.5: a deadline that does not fit a signed 64-bit count of milliseconds, once seconds are multiplied and the clock added, is refused with `ERR invalid expire time in '<command>' command`, checked in the same order as Redis. Records already written with such a deadline, bare or inside a `DEDUP` envelope, are clamped to `i64::MAX` on AOF replay and on a replica, which is what `PEXPIRETIME` reported for the key. One limitation: an AOF from before 0.3 (relative `SET k v PX <ms>` records) with a `PX` past that limit no longer replays. The error names the offset

### Fixed — replication
- **A replica applying frames late no longer resurrects or loses expiring keys (6O-H).** A replica evaluated expiry by its own clock when it applied a frame, and expired keys on its own. A counter or partial update applied after its deadline (a lagging link, a backlog replayed by a partial resynchronization, a clock ahead of the primary's) could come back **permanent**, an `LSET`/`RENAME` broke the link, and a promoted replica served the result. A primary now advertises `caps=expirylog1`, negotiated like `dedup1`. A replica that accepts it applies every frame and full-sync snapshot without evaluating expiry and runs no sweeper of its own: it removes keys only on the primary's `DEL`, while its reads still mask expired keys by its own clock. Promotion gives expiry back to the node. A run id resumes partially only in the mode it was applied in, otherwise the replica asks for a full synchronization. Older replicas ignore the capability, and an older primary does not offer it: either side then works as before. A capable replica keeps expired keys in memory until the primary's `DEL` arrives
- **A replica with an AOF checkpoints it, and its snapshot, at each full synchronization.** Its files used to keep the old keyspace's records beneath the new frames, so restarting the replica, or the same node as a primary, replayed a keyspace mixing both. The full synchronization now writes the received snapshot and truncates the AOF under the same barrier as the keyspace replacement. Its AOF begins in the expiry-log format when the primary logs its expirations. If the checkpoint fails, writes are refused (`MISCONF`) until a `SAVE` succeeds, also after a promotion. Present in 0.5; found in the 6O-H protocol review. A replica also reads its primary's stream while it checkpoints and while it applies frames, into a buffer of at most 128 MiB on its side: on a slow disk, under a stream of expiring writes, the backlog of a full synchronization used to back up into the primary's 8 MiB queue to that replica, which overflowed and forced another full synchronization, in a loop
- **Expirations reach replicas, the AOF and sync clients (6O-H).** A key that expired left no trace in any stream: the sweeper removed it silently, and a write that found it expired reset it silently. So a replica or browser applying the write later (`INCR` logged as `SET … KEEPTTL`, an `APPEND`, an `HSET`) could land it on the stale value or keep it forever. The primary now logs `DEL <key>` for every expired entry a write acts on, before the write's own record. It does so in the same AOF batch (one `fdatasync` under `always`), as the frame before on replication, as the push before to sync clients, and as a removal to `WATCH`/`QSUB`. That includes a write that fails or changes nothing (`RENAME`, `LSET`, `EXPIRE` of an expired key), a `DEDUP` write (outside its envelope), and each command inside `EXEC`. The active expiry sweep logs what it removes as `DEL` batches of at most 64 KiB of keys, pushed one key at a time to tenant-scoped sync clients. A plain cache, with nothing observing writes, does no extra work. Expiring workloads log one `DEL` per expired key, as in Redis
- **A replica's full resynchronisation closes its WebSocket clients with `4001`.** It replaced the keyspace without telling anyone, so a client kept keys the primary had deleted while the link was down, and its live queries kept their old snapshots, until it happened to reconnect. Each client now rebuilds from the new keyspace. `WATCH`ed keys are announced with their new values, so `EXEC` aborts. A partial resynchronisation is unchanged. Present in 0.5
- **A capped replica follows its primary's evictions instead of making its own.** Evicting independently made it diverge: the primary's next `INCR` of a key only the replica had evicted restarted from zero there, its live-query clients were never told of the eviction, and a `noeviction` replica refused replicated writes and resynchronised in a loop. Caps are accounted on a replica and enforced from promotion. Present in 0.5
- **`REPLICAOF NO ONE` ends the link to the old primary.** The link stayed up until it dropped on its own, and its frames were applied with the caps now enforced: a capped node evicted for them, and those evictions reached none of its AOF, replicas, browsers or watchers. Promotion now waits for the frame being applied, and the link refuses the next one. It also logs a warning when the node is above its caps, since the next write that needs room evicts the excess at once
- A replica above its memory cap no longer takes every write lock once a second for an eviction it never makes
- **Live queries and `WATCH` on a replica see replicated writes.** A replicated write never reached the replica's watch registry, and the push that did reach a browser was dropped as covered by its live query — so a `QSUB` against a replica got its snapshot and then nothing (also in 0.5.1). Replicated writes now take the same ordering locks as client writes and notify `WATCH` and live-query subscribers, including for `FLUSHDB`; `EXEC` on a replica aborts after a replicated write to a watched key, as in Redis. A full resynchronization no longer runs alongside a live query's snapshot.

### Reliability — persistence and replica recovery
- **Replicas autosave.** A replica applied its primary's writes without counting them as changes, so its autosave never ran and its AOF grew until the next full synchronization: 23–25 GB in 30 minutes at 1,840 transactions a second in the 6O-I8 soak. A crash, an out-of-memory kill or a stop that timed out then had to replay that whole file, and a restart on 11 GB of it was killed for memory. Every replicated record a replica applies and logs now counts once, so its own `RECACHED_SAVE` governs it as on a primary, and `rdb_changes_since_last_save` is right on replicas. The autosave clock also restarts at each full synchronization. Present in 0.5
- **A blocked log reader no longer stops every write during a checkpoint.** Log output was written synchronously to stdout, and a checkpoint logged while it held the all-write barrier: when stdout stopped being read (a stalled pipe, a log file on a saturated disk), `SAVE`, autosave, shutdown and a replica's full synchronization held every write for as long as it stayed blocked. Checkpoint results are now reported after the barrier is released, and the persistence and replica-link lines are written by a dedicated thread through a bounded queue, never by a worker thread: a line written after the barrier would still have stopped a node with one worker thread. When the queue is full, lines are dropped and counted (`recached_log_dropped_total`). Other log lines are still synchronous. Present in 0.5
- **Repeated persistence failures are logged once per 10 s.** A failing AOF logged an error, and a write that landed part-way a warning, for every write, until the log filled its disk. Now the first failure of each 10 s window per operation is logged in full, then one summary with the count and the last error, then a line when the operation succeeds again. `recached_persistence_errors_total` still counts every failure; `recached_log_suppressed_total` counts the lines not written. Present in 0.5
- **Replicas back off by failure class, with jitter.** A replica reset its reconnect delay to 2 s on every TCP connect, so a replica whose full sync's checkpoint kept failing took a snapshot from its primary, under the primary's write barrier, every 2 s, indefinitely; and replicas that failed together retried in lock step. A link failure now retries after 1–2 s, doubling to 30 s; a failure of the replica's own persistence or a refusal by the primary after 5–10 s, doubling to 300 s; each wait jittered. A failed autosave is retried after 5–10 s, doubling to 300 s, instead of every second (on primaries too); `SAVE` recovers at once. `REPLICAOF NO ONE` ends a wait at once. Present in 0.5
- **A replica's link state is in `INFO`.** `INFO replication` on a replica adds Redis's `master_host`, `master_port`, `master_link_status`, `master_last_io_seconds_ago`, `master_sync_in_progress` and `master_link_down_since_seconds`, and `recached_replica_last_error`, `_last_error_class`, `_sync_attempts` and `_next_retry_ms`. `INFO persistence` adds `rdb_last_bgsave_status`, `aof_last_write_status`, `recached_persistence_healthy` and `recached_autosave_next_attempt_s`. New metrics: `recached_replica_link_up`, `recached_replica_backoff_seconds`, `recached_replica_reconnects_total{class}`
- **AOF replay says what it needs before it reads.** Replay reads the whole AOF into memory, so a restart needs the file's size on top of the dataset, and a node that did not fit was killed while it read the file without a line naming the AOF. Startup now logs both files' sizes and the memory the process may use before reading either, with a warning naming the remedies when they take more than 80% of it (it still starts), then progress at most every 10 s, then a summary with the peak RSS. The sizing rule and the recovery procedures are in [Operations](docs/server/operations.md#aof-replay-memory). Replay still reads the whole file; reading it in bounded chunks is planned after 0.6

### Fixed — commands
- **A key that expired while a snapshot was loading is no longer stranded.** It stayed in memory for good, never swept, and was missing from `DBSIZE`
- On a capped store, the expiry sweeper no longer makes a concurrent write see one key too many (a spurious `max keys` refusal, or an unnecessary eviction)
- **`HSET` counts a field named twice in one command once**, as Redis does: `HSET k f a f b` on a new key replied `2` (the value stored was already the last one). Covered by the Redis differential test

### Added — benchmarking
- `scripts/bench-redis-valkey.sh`, `scripts/bench-summarize.py`, `scripts/bench-memory-aggregate.py`: reproducible Recached/Redis/Valkey (or build-vs-build) comparison of throughput, latency percentiles, server CPU per million requests and RSS per key, with recorded conditions

### Fixed — browser sync
- **The browser whose write caused an eviction is told about it.** A capacity eviction is pushed as a `DEL` of the victim, but it carried the id of the connection whose write triggered it, and a connection is never pushed its own writes — so that one browser kept the evicted key in its local copy. Evictions are now pushed as the server's own writes. Present before 0.6

### Fixed — SCAN
- **A `SCAN` in progress is no longer cut short by abandoned ones.** The server keeps up to 4,096 cursors; past that it dropped an *arbitrary* one, so once abandoned iterations (`redis-cli --scan | head`, a crashed job) filled the table, any new page could end a live iteration — its next call was answered `0` with no keys, and the client stopped believing it had seen everything. The session that has gone longest without a call is now the one dropped. Present before 0.6

### Fixed — RESP port
- **Replicas, the AOF and browser peers get the primary's exact expiry deadline.** A relative expiry (`SET … EX/PX`, `SETEX`, `PSETEX`, `EXPIRE`, `PEXPIRE`, `GETEX … EX/PX`) was propagated as a deadline recomputed from a second clock reading taken after the store's, so about 3% of such writes reached replicas a millisecond or more later than the primary held them. The propagated deadline is now read back from the store under the write's key guard
- **`redis-cli --pipe` works.** It ends a mass insert with an empty line and `ECHO <20 random bytes>`; Recached answered the empty line with a protocol error and refused `ECHO` (unknown, and its binary argument), so the tool never saw its marker and timed out. Empty lines between commands are now ignored, as in Redis
- **A protocol error closes the connection**, as in Redis. Before, the server answered one error, discarded the rest of its read buffer and carried on, so commands pipelined behind a malformed frame were silently dropped and the client matched every later reply to the wrong request

### Reliability — replication
- **A healthy replica is no longer disconnected by a burst of pipelined writes.** Each replica's queue held at most 4096 frames, and one scheduling round of pipelining clients could fill it — 40 clients × 128 commands did so on 10 of 10 runs of the reproduction, with 0.3% of the queue's 8 MiB byte budget in use — so the replica was disconnected and resynchronized. The byte budget now charges each frame its size plus 128 bytes for what a queued frame holds besides its payload, and with `RECACHED_REPL_BUFFER` unset the frame cap follows that budget (65,536 by default). A replica that stops reading is still disconnected once its queue reaches the byte budget, and its connection is now closed at once: before, the primary went on trying to send it what was already queued, holding those frames and the connection until the replica read again or TCP gave up. `INFO replication` adds `recached_replication_send_queue_bytes_peak`, `_queue_disconnects`, `_syncs_partial` and `_syncs_full`
- **A promoted replica no longer re-runs a client's retried write that it had already applied.** Replication now carries each write's `DEDUP` identity in the same frame as the write, no-op and refused outcomes as their own records, and the duplicate-suppression table with a full synchronization. Before, replicas received bare mutations, so after a failover a retried `INCR` or `APPEND` whose reply was lost ran twice
- Capability-negotiated inside the `RCP1` handshake: a 0.6 primary refuses a replica that cannot read the new frames instead of streaming them; a 0.6 replica follows a 0.5 primary in the old format and says so. `RECACHED_REPL_DEDUP=off` keeps the 0.5 stream

### Added — Redis commands
- `GETDEL`, `GETEX`, `EXPIRETIME`, `PEXPIRETIME`, `RENAMENX`, `COPY`, `HSTRLEN`, `ZPOPMIN`, `ZPOPMAX` — each persisted, replicated, synchronised to browser and mobile clients, scope-checked per key, and listed in `COMMAND INFO`. Writes propagate as primitives every existing consumer replays (`DEL`, `PEXPIREAT`, `PERSIST`, `RENAME`, `ZREM`); `COPY` replays verbatim
- A Redis differential test compares every reply, errors included, against a digest-pinned `redis:7.2.5` in CI. Deviations are documented: `COPY … DB n` for `n ≠ 0` is refused (one database), and RESP3 score replies keep the RESP2 shape
- `ECHO`, binary-safe
- `LMOVE`/`RPOPLPUSH` deferred: they need cross-key atomicity the multi-threaded store does not provide

### Added
- `RECACHED_REPL_DEDUP` (default `on`)
- `RECACHED_SECURITY=multitenant`: a fail-closed profile that refuses to start without a ≥ 32-byte `RECACHED_SYNC_SECRET`, `RECACHED_ALLOWED_ORIGINS`, `RECACHED_PASSWORD` and a memory or key cap, and that requires tokens to carry an expiry (at most `RECACHED_SYNC_MAX_TOKEN_TTL`, 24 h by default) and a `sub` claim
- Token claims segment: `entries|expiry|sub=<id>;aud=<id>`. `RECACHED_SYNC_AUDIENCE` requires a matching `aud`; `RECACHED_SYNC_REQUIRE_SUB` requires `sub`
- `RECACHED_WS_AUTH=token`: a valid sync token is the WebSocket credential, so browsers never hold `RECACHED_PASSWORD` (which unlocks the unscoped RESP port). The default, `password`, is unchanged
- `RECACHED_SYNC_PUBSUB=open` restores unscoped pub/sub for a transition

### Changed — upgrade notes
- **AOF format (6O-H):** new AOF files begin with an expiry-log `FORMAT` record and hold RESP arrays. 0.5 and 0.4 servers read them as before (tested on 0.4.0, 0.5.1, 0.5.2); an existing AOF is converted by its next checkpoint, never in place
- See [Upgrading to 0.6](https://recached.dev/server/upgrading-0.6) for the full procedure, including rollback
- **Replication: upgrade replicas before the primary.** A 0.6 primary refuses 0.5 replicas unless it runs with `RECACHED_REPL_DEDUP=off`
- **Replica queue limits:** with `RECACHED_REPL_BUFFER` unset, a replica may now queue up to 65,536 frames (was 4096) within the unchanged 8 MiB `RECACHED_REPL_BUFFER_BYTES`, which now also charges 128 bytes per frame — so the `recached_replication_queue_bytes` gauge reads higher for the same queue. Set `RECACHED_REPL_BUFFER=4096` to keep the old cap; an explicit value is still a strict cap
- **Breaking for strict deployments that use pub/sub from browsers:** add `chr=`/`chrw=` grants to tokens before upgrading, or set `RECACHED_SYNC_PUBSUB=open` for the transition
- A token carrying claims is refused by a 0.5 server (fail-closed); mint the two-segment form until every server is on 0.6
- Applications should renew tokens before they expire (`syncToken(newToken)`); a socket that outlives its token is now closed

## [0.5.2] (2026-11-17) — security fix

### Security
- WebSocket: a connection is sent no sync pushes until it has authenticated. With `RECACHED_PASSWORD` set and no `RECACHED_SYNC_SECRET`, an unauthenticated connection was refused every command but was still sent other clients' mutations, including keys and values. Strict sync mode (`RECACHED_SYNC_SECRET` set), servers without a password, and the RESP port were not affected. See [GHSA-3f7f-vqch-f76m](https://github.com/recached-sh/recached/security/advisories/GHSA-3f7f-vqch-f76m)

### Upgrade notes
- Server-only change. No protocol, storage or client change. The browser, mobile and React/Vue clients need no update

## [0.5.1] (2026-11-11) — sync stabilization

### Fixed — server
- A write with wire id 0 — a client's first — could be answered `+DUP` and lost: a remembered refusal created the client's duplicate-suppression entry claiming id 0 was applied
- An incomplete record at the end of the AOF (a crash mid-append) is truncated at startup instead of skipped; left in place, every later write was appended behind it and the next restart refused the file as corrupted
- After a crash, a write that was refused and then applied on a retry is answered `+DUP`, not with its old refusal
- In strict mode, a WebSocket that has not presented a sync token no longer reads the duplicate-suppression state: it could probe another client's high-water mark and read its remembered refusals, which echo key names
- A `DEDUP`-wrapped keyspace-wide write refused for scope is remembered, so a replay after a lost reply is refused again instead of answered `+DUP`
- A remembered refusal stores at most 512 bytes of its error (an echoed key could be 512 KB, held outside `maxmemory` and rewritten at every checkpoint); the live reply is unchanged
- A scope refusal is recorded under the same write guards as a write, so a checkpoint cannot miss it
- `.dedup-refusals` is loaded even when `.dedup` is missing

### Fixed — clients
- Mobile: under `evictOldestWhenFull`, a write whose SQLite commit failed no longer silently loses the older write it evicted
- Mobile: a status change made by a frame whose save failed is still reported
- Mobile, browser: a sync token refreshed and accepted mid-session clears the earlier `ScopeRefused`; the status read `Degraded` until a reconnect
- Mobile: the per-pattern subscription change list no longer grows on every reconnect when the app never reads it
- Under the evict-oldest policy, the late reply to an evicted write that was already sent is no longer reported as a refusal, nor does it abandon the socket
- Browser: a write another tab committed while this tab compacted a large IndexedDB WAL could be reverted on the next load; the compaction snapshot now keeps its place in the log
- Browser: after the system clock stepped back, a new write could replay before older records and lose to them on reload
- Browser: a failed WAL compaction (typically a full quota) no longer makes `createCache` reject on every load; it is reported through `flush()`
- Browser: a reconnect timer pending when `connect()` was called opened a second socket and orphaned the first; replacing a live socket no longer throws from its dropped handlers

### Security
- Mobile: the bundled SQLite is 3.54.1 (`rusqlite` 0.41, `libsqlite3-sys` 0.39), fixing RUSTSEC-2026-0459 / CVE-2026-119375 — uninitialized page-cache memory returned when a database is opened with a `-wal` of a different page size. Local only; it needs attacker-written database files

### Documentation and release
- The 0.5.0 upgrade notes said client fixes other than binary writes and writes after `subscribe()` work against a 0.4 server. Deferred-write ordering, remembered refusals and push framing need a 0.5 server, and their absence is not reported; see [version compatibility](https://recached.dev/guide/client-support#version-compatibility)
- The 0.5.0 changelog shipped with unresolved merge-conflict markers in its heading; the release gate now refuses them and matches "unreleased" case-insensitively
- The Homebrew formula carried placeholder checksums for v0.5.0; it now has the published binaries' SHA-256 sums

### Added — CI and tests
- Browser end-to-end scenarios (real Chromium, IndexedDB and server) run in CI
- A cross-version matrix (`scripts/compat-matrix.sh`): v0.4.0 and this version's client suites against each server, replication both ways, AOF upgrade and downgrade
- The Kotlin and Swift SDKs are built and tested against each change's core
- `server-native/tests/sync_bench.rs`: replay, hydration and restart-recovery latency and server memory, comparable across builds

### Upgrade notes
- No format changes from 0.5.0: snapshots, the AOF and both sidecars are compatible in both directions
- The mobile core keeps 0.5.0's UniFFI API checksums, so Kotlin and Swift bindings generated from 0.5.0 load the 0.5.1 libraries. CI now fails any change that would break this

## [0.5.0] (2026-10-25) — synchronization reliability

### Fixed — lost, duplicated or misreported writes
- Two browser tabs sharing one IndexedDB no longer lose writes: each tab adopted the same stored identity with a newer epoch, so the server skipped the older tab's writes as duplicates. Every page load now has its own identity, and IndexedDB rows are keyed per session so tabs cannot overwrite each other's pending writes
- Duplicate suppression survives a server crash: the AOF records each `DEDUP` write inside its envelope (and a mark-only record for writes that changed nothing), startup restores the marks, and a checkpoint writes the dedup sidecar before the snapshot. A retried `INCR` whose reply was lost is no longer applied twice after a restart
- A deferred write can no longer be overtaken: with `CLIENT DEDUPBARRIER ON` (sent by 0.5 clients) the server defers every later write from the client on that socket, so its replay is not answered `+DUP` and dropped
- A permanently refused write whose reply was lost is refused again on replay instead of answered `+DUP` and retired as applied; the server remembers the last 64 refusals per client (AOF and a new `.dedup-refusals` sidecar)
- A replayed write that was applied under an earlier sync token is answered `+DUP` rather than refused under a narrower one
- Writes a browser queues after `subscribe()` are accepted: the WebSocket transport (RESP3) no longer applies the RESP2 subscribe-mode rule, which refused them for good
- Duplicate-suppressed binary writes (`setBytes`, mobile binary `set`) are accepted: the parser no longer checks the whole `DEDUP` envelope against the envelope's own value positions
- A client pipelining a long outbox replay is no longer disconnected (`4001`, "sync stream gap") by its own writes' echoes lagging the fan-out
- Restoring the browser outbox while the socket is already open sends the restored writes at once; held for the next reconnect, they replayed behind newer writes and were skipped as duplicates
- An array reply shaped like a `qstate` or `keychange` (e.g. `RPOP list 3`) is no longer applied as one; with `CLIENT PUSHFRAMES ON` live-query changes arrive as RESP3 pushes
- Wire ids no longer wrap within an epoch, and an exhausted epoch takes a new identity instead of saturating into reuse

### Changed
- **Breaking (beta):** a write past the outbox cap is refused (`OutboxFullError`, `RecachedException.OutboxFull`, `RecachedError.outboxFull`, `Error::OutboxFull`) before it changes anything, instead of evicting the oldest queued write. The old behaviour is opt-in (`whenFull: 'evict-oldest'`, `evictOldestWhenFull`, `evict_oldest_when_full`). A browser cache with no server configured keeps evicting
- **Breaking (beta):** browser write methods throw `OutboxFullError`; `RefusedWrite` and refusal callbacks carry `unreconciled` keys
- A mobile write whose SQLite transaction fails is rolled back in memory and never sent: an error now means nothing happened
- A reconnect snapshot no longer rolls back a write still queued (deferred, or sent after the snapshot's `QSUB`)
- Browser IndexedDB writes resolve on transaction commit; a write's WAL record and outbox row commit in one transaction; server-applied state is persisted for offline cold start (`persistSyncedState`); WAL expiries are absolute, so a reload no longer restarts a TTL
- The sync-client's `enqueue_write` is replaced by `try_enqueue_write`; `restore_outbox` takes whether the socket is open

### Added
- A synchronization status in every SDK — `Disconnected → Connecting → Authenticating → Replaying → Hydrating → Ready`, plus `Degraded` — driven by protocol events, with the current problem, `lastSyncedAt`, and per-live-query states (`status()`/`onStatusChange` in the browser, `syncStatus` in Kotlin and Swift, `status()`/`status_changes()` in Rust)
- Browser `flush()`, `onPersistenceError`, `onWriteRefused`, and `outbox` / `persistSyncedState` options
- Server metrics `recached_dedup_replays_total`, `recached_sync_write_refusals_total`, `recached_dedup_barrier_deferrals_total`, `recached_qsub_snapshots_total`, `recached_qsub_snapshot_duration_seconds`
- Model-based randomized sync tests, real-process crash-recovery tests, and a browser end-to-end script (`wasm-edge/scripts/e2e-browser.mjs`)

### Upgrade notes
- A 0.5 AOF cannot be replayed by 0.4: run `SAVE` before downgrading. Snapshot and `.dedup` formats are unchanged
- Replication still carries bare mutations, so a promoted replica has no duplicate-suppression marks for replicated writes
- Writes after `subscribe()` and binary writes need a 0.5 server; the other client fixes work against 0.4
- Duplicate suppression is not exactly-once; see the protocol page's crash-consistency table

## [0.4.0] (2026-10-11)

- Added `recached-mobile`, the shared UniFFI core for the preview Kotlin/Android and Swift/iOS/macOS SDKs
- Added SQLite persistence for native client data, queued writes, and client identity, including offline cold-start reads and replay after an app restart
- Added Android native-library and Apple XCFramework packaging, generated Kotlin/Swift bindings, checksums, and mobile CI checks
- Added changed-key reporting and per-key snapshots for native persistence and reactive observers
- Reduced unrelated browser, React, and Vue updates with key- and pattern-specific change notifications
- Fixed reconnect snapshots temporarily removing or reverting offline edits by replaying queued writes before re-subscribing
- Kept retryable server-refused writes queued and reported permanent refusals to native clients
- Preserved server expiry in watched client values, including offline reads and native persisted state
- Fixed Kotlin binding error-field compatibility, custom build-output paths in mobile packaging, and Apple smoke checks
- Expanded mobile unit and live-server tests for persistence, replay, reconnect recovery, and expiry
- Added native SDK guides and a client support matrix

## [0.3.5] (2026-10-09)

- Added read-only sync scopes and scope-denial metrics
- **Breaking (beta):** `SYNC` replies now use `r=`/`rw=` grant notation
- Added ephemeral set memberships and improved multi-tab presence
- Added compact sync deltas and fixed mutation delivery
- Fixed command validation, collection cleanup, and replication correctness
- Improved capacity limits, eviction, and concurrent memory accounting
- Reduced CPU and memory overhead across commands, notifications, and outbox acknowledgments

## [0.3.4] (2026-09-13)

- Fixed concurrency, transactions, and expiry and eviction propagation
- Improved command throughput and reduced collection memory usage
- Hardened persistence, memory limits, and configuration validation
- Added partial replica resync and improved browser sync recovery
- Bounded queues, WebSocket messages, and keyspace maintenance
- Fixed authorization, protocol handling, and React subscription lifecycle issues
- Expanded metrics, tests, benchmarks, and operational documentation

## [0.3.3] (2026-09-05)

- Added configurable worker threads and repeatable scaling and comparison benchmarks
- Fixed `GETSET` atomicity and Docker workspace builds
- Hardened collection-count parsing against hangs, data loss, and excessive allocation
- Improved sync recovery, malformed-frame handling, expiry propagation, and snapshot reconciliation
- Added the native `recached-embed` client and session command support
- Added pinned toolchains, dependency audits, CI security gates, and workspace lint policy
- Corrected concurrency, benchmark, and embedded-client documentation

## [0.3.2] (2026-08-07)

- Fixed `incr` and `decr` in the browser SDK
- Fixed React JSON and byte hooks that could crash component trees
- Added TypeScript test suites for the browser, React, and Vue packages
- Added missing package notices and release verification

## [0.3.1] (2026-08-06)

- Fixed npm packaging so the published browser package can be imported and type-checked
- Added package verification to the release workflow
- Documented standalone browser use without a Recached server
- Corrected framework examples, peer dependency floors, and TypeScript configuration

## [0.3.0] (2026-08-03)

- Added `MEMORY USAGE`, Pub/Sub inspection commands, `MODULE LIST`, and cluster status in `INFO`
- Added configurable RESP and WebSocket ports
- Matched Redis behavior for unsupported cluster and sharded Pub/Sub commands
- Fixed metrics disabling, TTL rounding, expiry persistence, and TTL preservation during increments
- Allowed `PUBLISH` in transactions and stopped `EXEC` after queueing errors
- Aligned binary naming, packaging, and command documentation

## [0.2.4] (2026-08-02)

- Added common client compatibility commands and bounded collection scan commands
- Made replication opt-in and strengthened authentication, throttling, TLS, and identity checks
- Added WebSocket origin controls and handshake deadlines
- Restricted persistence-file permissions and bounded parser and glob inputs
- Fixed AOF synchronization and removed glob-matcher allocation
- Aligned `SCAN COUNT` validation and protocol documentation with Redis behavior

## [0.2.3] (2026-08-01)

- Added section-aware `INFO` output
- Reduced duplicate keyspace work in metrics sampling
- Updated repository and package metadata for the project move

## [0.2.2] (2026-07-20)

- Added connection-scoped `ESET` keys, RESP3 negotiation, capacity metrics, and replication acknowledgements
- Added browser outbox visibility and configurable per-connection limits
- Improved sync payloads for collections, `FLUSHDB`, reconnection jitter, and bounded rate-limiter state
- Made values byte-transparent across storage and transport paths
- Fixed Pub/Sub delivery and framing across RESP and WebSocket clients
- Persisted deduplication state and protected browser data during WAL compaction
- Added replication support for connection-scoped writes

## [0.2.1] (2026-07-19)

- Fixed critical browser runtime and persistence failures
- Hardened pattern matching, TLS configuration, and IP allowlist validation
- Fixed browser outbox hydration and resource-borrowing errors
- Changed the project license to Apache-2.0
- Added production, operations, troubleshooting, security, and use-case documentation
- Corrected package metadata, technical claims, command coverage, and benchmarks
- Expanded test coverage and added CI coverage gates

## [0.2.0] (2026-07-11)

- Extracted the platform-neutral `sync-client` state machine from the browser adapter
- Added offline writes, durable outbox replay, reconnection, and deduplicated delivery
- Added native JSON commands and merge support
- Added scoped live queries for browser, React, and Vue clients
- Added sync authorization and built-in sliding-window rate limiting

## [0.1.8] (2026-07-09)

- Improved random set operations with indexed storage
- Reduced write-path synchronization, allocation, metrics, and serialization overhead
- Added reproducible throughput benchmarks
- Added version output and architecture-aware Homebrew packaging

## [0.1.7] (2026-06-12)

- Hardened authentication, replication frames, RESP parsing, and glob matching
- Fixed WebSocket command buffering, transaction watching, AOF replay, and replication relay
- Corrected random set operations, sorted-set validation, TTL overflow, and key limits
- Implemented access-based LRU eviction and incremental `SCAN`
- Fixed React and Vue subscription behavior and repeated WebSocket connections
- Added configurable listener binding and TCP `WATCH` support

## [0.1.6] (2026-05-11)

- Fixed TTL races, expired-key deletion counts, and `ZADD` conditions
- Closed an authentication bypass in direct store execution
- Fixed Pub/Sub resource leaks and blocking locks in async handlers
- Added key-length validation and shared sorted-set score formatting

## [0.1.5] (2026-05-10)

- Added React and Vue integration packages
- Added RESP3 push frames for mutation and Pub/Sub events
- Added browser mutation and message callbacks
- Added bounded replication queues and conditional autosave
- Added browser WAL compaction
- Added timeout-based replica promotion, which is deprecated as of 0.3.4

## [0.1.4] (2026-05-09)

- Added snapshot save, background save, restore, autosave, and shutdown persistence
- Added append-only file persistence and configurable synchronization
- Added primary-replica synchronization and read-only replica mode
- Added configurable connection limits

## [0.1.3] (2026-05-09)

- Added IndexedDB write-ahead logging and browser cache restoration
- Added persistence clearing for sign-out and reset flows
- Added the typed TypeScript SDK wrapper and npm build metadata

## [0.1.2] (2026-05-02)

- Replaced the global store lock with sharded concurrent storage
- Added TLS for RESP and WebSocket listeners
- Added Prometheus metrics
- Added configurable capacity eviction policies
- Added WebSocket key watching and mutation notifications

## [0.1.1] (Initial release)

- Added RESP-compatible TCP and WebSocket servers
- Added strings, collections, expiry, transactions, and Pub/Sub commands
- Added browser mutation synchronization and sender filtering
- Added password, IP, connection, and key-cap safeguards
- Added active expiry and structured logging
