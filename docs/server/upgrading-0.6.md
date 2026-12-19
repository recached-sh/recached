# Upgrading to 0.6

This page is the procedure for moving a deployment from **0.5.1 to 0.6.0**, and back. Every
mixed-version behaviour described here is checked by
[`scripts/compat-matrix.sh`](https://github.com/recached-sh/recached/blob/main/scripts/compat-matrix.sh),
which runs real processes built from the `v0.5.1` tag against the 0.6 tree, in CI.

Read the [changelog](https://github.com/recached-sh/recached/blob/main/CHANGELOG.md) first. Most
of 0.6 changes nothing for a deployment that uses no sync tokens. These are the changes that need
action:

| If you… | You must… |
|---|---|
| run replicas | upgrade **replicas before the primary**, or run the primary with `RECACHED_REPL_DEDUP=off` until they are upgraded |
| use pub/sub from browsers in strict mode | add `chr=`/`chrw=` channel grants to tokens, or set `RECACHED_SYNC_PUBSUB=open` for the transition |
| mint sync tokens | keep minting the two-segment form (no `sub=`) until **every** server is on 0.6 |
| keep sockets open longer than their token lives | renew with `SYNC TOKEN` (`syncToken(newToken)` in the SDKs) before expiry: 0.6 closes the socket at expiry |
| pipeline over RESP and send malformed frames | expect the connection to close on a protocol error, as Redis does |
| run replicas and rely on the 4096-frame replica queue | set `RECACHED_REPL_BUFFER=4096` to keep it: unset, the cap now follows `RECACHED_REPL_BUFFER_BYTES` (65,536 frames within 8 MiB, each frame charged its size plus 128 bytes), so a lagging replica is disconnected by bytes rather than after 4096 frames |

## What does not change

- **Snapshots and the AOF.** 0.6 reads a 0.5.1 snapshot and replays a 0.5.1 AOF unchanged (tested
  with every value type and a TTL). Files written by 0.6 use the same formats. One record is new
  to an old server — see [rolling back](#rolling-back).
- **Two-segment tokens** (`entries|expiry`) verify on 0.6 exactly as on 0.5.1.
- **Clients.** The 0.5.1 Rust embed and mobile clients pass their full live suites against a 0.6
  server, and the 0.6 clients against a 0.5.1 server.
- **Memory layout changes are in memory only.** Nothing on disk records them.

## Upgrade order

### 1. Replicas

Upgrade each replica and restart it. A 0.6 replica follows a 0.5.1 primary in the old stream
format and logs a warning that a promotion may re-run retried writes (the 0.5 behaviour). Check
`INFO replication` on the primary until every replica is connected again.

### 2. Primary

Upgrade the primary last. A 0.6 primary negotiates DEDUP-aware replication with 0.6 replicas, so a
promoted replica no longer re-runs a client's retried write ([details](/server/protocol#dedup-aware-replication-0-6)).

If you must upgrade the primary first, start it with `RECACHED_REPL_DEDUP=off`. Without that, it
**refuses** 0.5.1 replicas at the handshake and logs why. The replicas keep retrying and hold
their old data, which is stale but not corrupted. With `RECACHED_REPL_DEDUP=off`:

- 0.5.1 replicas receive the 0.5 stream.
- `COPY` is the one 0.6 write that replicates verbatim, and 0.5.1 does not know it. A 0.5.1
  replica that receives one drops the stream, reconnects and **resynchronizes in full**. It
  converges, and it does not skip the write. But every `COPY` costs each old replica a full
  synchronization, so avoid `COPY` until the replicas are upgraded.

Remove `RECACHED_REPL_DEDUP=off` once every replica is on 0.6, and restart the primary.

### 3. Tokens and clients

Once every server — primaries and replicas, since replicas serve WebSocket clients too — is on 0.6:

1. Add `chr=`/`chrw=` grants for the channels browsers use (or set `RECACHED_SYNC_PUBSUB=open`
   while you do).
2. Start minting claims tokens: `entries|expiry|sub=<user-id>`. A 0.5.1 server **refuses** such a
   token rather than accept it without its claims, so minting them early breaks every client of
   an old server.
3. Make sure clients renew before expiry. 0.6 closes a socket whose token expires with close code
   `4002`, and one whose replacement token drops a held scope or changes `sub` with `4003`. A
   client that reconnects with the expired token is refused, so the app must fetch a fresh one.

### 4. Optional: the multitenant profile

When browsers of **different users or tenants** share a server, turn on the fail-closed profile:

```bash
RECACHED_SECURITY=multitenant
RECACHED_SYNC_SECRET=<at least 32 random bytes>
RECACHED_ALLOWED_ORIGINS=https://app.example.com
RECACHED_PASSWORD=<backend password>      # must be non-empty
RECACHED_MAX_MEMORY=2gb                   # or RECACHED_MAX_KEYS
# optional:
RECACHED_SYNC_MAX_TOKEN_TTL=3600          # default 86400
RECACHED_SYNC_AUDIENCE=app.example.com    # tokens must then carry aud=
```

The server refuses to start and lists every missing setting. Under the profile, tokens must carry
an expiry and `sub`, and the WebSocket credential is the token itself (`RECACHED_WS_AUTH=token`):
browsers no longer need `RECACHED_PASSWORD`, which unlocks the unscoped RESP port. See the
[security checklist](/server/security#multitenant-profile).

An empty `RECACHED_PASSWORD` or `RECACHED_REPL_PASSWORD` is treated as **unset** in 0.6. Before,
it was a password that `AUTH ""` satisfied.

## Expiring keys through restarts

0.6 replays an AOF on the primary's own timeline. Every expiration the primary acts on — a write
that finds a key expired, and the active expiry sweep — is logged as a `DEL`, and the replay
applies the log without evaluating expiry: a key disappears when its `DEL` does, never because the
restart came later. Before, an expiring counter (`INCR` after `SET … PX`) or a partial update
(`APPEND`, `HSET`, `RPUSH`, …) replayed after its deadline could come back **permanent**, and an
`LSET` or `RENAME` of a key that had expired by the restart made the server refuse to start.

- A new AOF is written in the format from the first record.
- An AOF written by 0.5 or an earlier 0.6 build stays in the old format, and replays as before,
  until the next checkpoint (`SAVE`, autosave, or the shutdown save) starts the new format. Run
  `SAVE` after upgrading to start it at once. No file is rewritten in place.
- Expirations add AOF and replication traffic: one `DEL` per expired key the primary removes,
  batched for the sweeper.

## Rolling back

0.6 → 0.5.1 is supported with one step first: **run `SAVE` on 0.6, then stop it and start 0.5.1.**
`SAVE` writes a snapshot and truncates the AOF, and 0.5.1 starts from the snapshot with all the
data (tested).

Without the `SAVE`:

- An AOF holding only 0.5-era records (including `DEDUP` envelopes) replays on 0.5.1.
- An AOF holding a `COPY` makes 0.5.1 **refuse to start** (`ERR unknown command 'COPY'`). Nothing
  is lost: start 0.6 again on the same files, run `SAVE`, and retry.

Every other 0.6 write — `GETDEL`, `GETEX`, `RENAMENX`, `ZPOPMIN`/`ZPOPMAX` — is logged and
replicated as a primitive 0.5.1 already knows (`DEL`, `PEXPIREAT`/`PERSIST`, `RENAME`, `ZREM`).

**The AOF expiry-log format (6O-H).** 0.6 writes its AOF in a format that replays expiring keys
exactly as they expired on the primary (below). 0.5.1 and 0.4 read it: its `FORMAT` record is a
checkpoint marker they skip, and its records are ordinary RESP arrays. They replay it with expiry
evaluated by their own clock, as they always did. Upgrading again after a rollback needs no step:
0.6 recognises the records the older server appended (they are RESP pushes, not arrays) and
replays them by the older server's rules, whether or not either server shut down cleanly.

**Replication and expiry.** A 0.6 primary offers its replicas `caps=expirylog1`: its stream carries
every expiration as a `DEL`. A 0.6 replica that accepts it applies the stream without evaluating
expiry and runs no expiry sweep of its own. An older replica ignores the capability and expires keys
by its own clock, as before; a 0.6 replica of an older primary does the same. Mixed versions keep
replicating either way.

For replicated deployments, roll back the **primary first**: a 0.6 replica follows a 0.5.1
primary, but a 0.6 primary refuses 0.5.1 replicas unless `RECACHED_REPL_DEDUP=off`.

Tokens: stop minting claims tokens before rolling back, or clients of the old server are refused
until their next token.

## New commands

`GETDEL`, `GETEX`, `EXPIRETIME`, `PEXPIRETIME`, `RENAMENX`, `COPY`, `HSTRLEN`, `ZPOPMIN`,
`ZPOPMAX` and `ECHO`. Each is compared reply for reply, errors included, against a pinned Redis
7.2.5 in CI. Known differences: `COPY … DB n` is refused for `n ≠ 0` (one database), and RESP3
score replies keep the RESP2 shape. See [commands](/server/commands#redis-compatibility-of-the-0-6-additions).

On scoped WebSocket connections, a push of a command that names several keys — `COPY src dst`,
`SUNIONSTORE dst src…` — reaches only sockets that may read **every** key the frame names. A
socket that may read the destination but not a source gets no raw push for that write. Its live
queries and watches on the destination still receive the new value.

## Memory

0.6 stores small keys in about a third of 0.5.1's memory. Linux RSS at 1M keys with 32-byte
values: 559 → 196 bytes per key; with a TTL 642 → 265; three-field hashes 1,102 → 369 (median of
3 runs; [benchmarks](/guide/benchmarks#memory-per-key-v0-6)). Overwriting a field of a small hash
no longer grows it: through 0.5.1, the first `HSET` overwrite of a hash whose field table was
exactly full — 3, 7, 14, 28 … fields — doubled the table. That is why overwriting many 3-field
hashes appeared to double RSS.

Deleted keys now give their memory back. The keyspace rebuilds a mostly-empty table shard on each
1-second maintenance tick, and on Linux (glibc) the server runs **jemalloc's background purge
threads**, as Redis does by default: after `DEL` of 1M keys, RSS returns to within 8 bytes per key
of idle in about 40 s (0.5.1 kept 362). Expect a few extra mostly-idle `jemalloc_bg_thd` threads in
the process; `_RJEM_MALLOC_CONF=background_thread:false` turns them off.

Throughput and latency of 0.6 against 0.5.1 have not been measured on a controlled host. Plan
capacity from your own load test, not from these figures.

## Behaviour changes

- **Replicas autosave.** A replica now counts the writes it applies as changes, so its own
  `RECACHED_SAVE` / `RECACHED_SAVE_INTERVAL` (900 s by default) applies to it: it writes a snapshot
  and truncates its AOF once per interval, pausing the applying of its primary's writes for the
  checkpoint's duration. Before, its AOF grew until its next full synchronization. To keep a replica
  from saving, set `RECACHED_SAVE_INTERVAL=0` on it. See
  [Persistence on replicas](/server/operations#persistence-on-replicas).
- **Reconnect and retry pacing.** A replica waits 1–2 s to 30 s after a link failure, and 5–10 s to
  300 s after a failure of its own persistence or a refusal by its primary; before, it retried every
  2 s after any failure that followed a connect. A failed autosave is retried after 5–10 s, doubling to 300 s,
  instead of every second. See [Replica reconnects and retries](/server/operations#replica-reconnects-and-retries).
- **Log lines.** Repeated persistence failures are logged once per operation per 10 s, with a
  summary of the rest; the metrics count every one. Checkpoint results and replica-link lines are
  written by a dedicated thread and may appear a moment after the event. See
  [Log output](/server/operations#log-output).
- `HSET` with a field named twice in one command counts it once, as Redis does: `HSET k f a f b`
  on a new key now replies `1` (it replied `2`). The stored value is unchanged — the last one.

## Known limitations

- The RESP port stays all-or-nothing: one password, no ACLs.
- Tokens cannot be revoked before they expire. Rotating `RECACHED_SYNC_SECRET` and restarting
  invalidates all of them.
- Small keys use about 1.9× the memory of Redis 7.2.5 (2.4× Valkey 9.1.0). The largest remaining
  cost is the ordered index behind `SCAN`'s bounded, exactly-once cursor.
- On macOS and musl, jemalloc has no background thread: memory freed while the server is idle
  is returned when it next allocates, not on a timer.
