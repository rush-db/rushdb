# Storage and compaction

How a RushDB data directory grows, what the background maintenance does
about it, which settings control WAL retention and compaction, and how the
disk guard protects the server. For capacity numbers see
[Capacity planning](capacity-planning.md); for the storage design see
[Storage engine](../architecture/storage-engine.md).

## Where the bytes go

A data directory holds the store file (`rushdb.redb`), its write-ahead log
(`rushdb.redb.wal/`), and small metadata files. Inside the store:

| Category | Contents | Metric |
|---|---|---|
| Live data | Records, relationships, properties, derived counters and dictionaries, declared indexes | `rushdb_storage_data_bytes` |
| MVCC history | Older versions of overwritten keys that a snapshot may still read | `rushdb_storage_history_bytes` |
| Retry receipts | The stored outcome of each recent commit, for idempotent retries | `rushdb_storage_receipt_bytes` |
| Free and partly filled pages | Space left behind by updates, deletes, and page splits | `rushdb_storage_file_bytes` minus the above |

And beside it:

| File | Contents | Metric |
|---|---|---|
| `rushdb.redb.wal/` | Committed command log in 64 MiB segments | `rushdb_wal_retained_bytes` |

A commit is durable, and visible to reads, once its WAL record is synced.
Writing it into the store file happens afterwards on a background thread
per store file; until then reads include it from memory. That backlog is
bounded at a quarter of the managed budget, at most 256 MiB
(`rushdb_storage_unmaterialized_bytes`): at the bound new commits wait for
it. A checkpoint, a backup and a compaction first let the backlog drain,
and after a crash it is replayed from the WAL.

The byte categories inside the store are refreshed every 15 minutes; the
file size and WAL size are live.

### Growth model

- **Live data** grows with your records: about 700 bytes per 10-field record
  in the measured fixture, plus ~26 bytes per record per ordered index.
- **History** stays near zero: the maintenance tick (every 5 s) reclaims
  superseded versions as soon as no open snapshot needs them. A long-lived
  reader (an open cursor, transaction, or export) holds history back; an
  abandoned read view is released after 60 s, a cursor after its lifetime.
- **Receipts** expire by time: one per commit for
  `idempotency-window-seconds` (24 h by default). Their total tracks your
  commit rate over that window.
- **The WAL** is pruned at each checkpoint down to what someone still needs
  (see [WAL retention](#wal-retention)).
- **Page slack.** The store is copy-on-write: freed pages are reused, but the
  file itself is a high-water mark and only shrinks when compacted. When
  many tenants grow side by side, B-tree pages end up about 40–50% full;
  this is why the measured total is ~2.5 KB per record while live data is
  ~700 bytes.

## Compaction

Compaction rewrites the store file to release free pages and reclaim
retained history. Without it, a store that once grew large stays large, and
commit and scan costs creep up with file size.

### Automatic idle compaction

On by default. Every `compact-interval-seconds` (300 s) the server checks
three gates, and compacts only if all pass:

1. **Quiet:** no commit in the last `compact-quiesce-seconds` (10 s).
2. **Interval:** at least one interval since the previous check (the check
   itself runs once per interval).
3. **Worth it:** the file has grown to at least `compact-growth-percent`
   (150%) of its size after the previous compaction, **or** at least 10,000
   keys were purged since then (a tenant purge frees space without growing
   the file). The first check after startup counts as "worth it".
How the file is rewritten depends on its size:

- **Up to `compact-max-file-bytes` (1 GiB): in place.** The compaction
  holds the database while it rewrites the file, so every request waits for
  it: about 90 s per GB on a small container, longer when the file does not
  fit the page cache. While it runs, `/ready` answers 503 with
  `"reason": "storage compaction holds the database"` so an orchestrator
  stops routing traffic to the node; `/health` stays a liveness probe. The
  start is logged (`storage compaction started`, with `file_bytes`).
- **Larger: online.** The live data is copied into a new file
  (`<file>.compact`, beside the store file) while reads and writes go on;
  the copy then catches up with the commits made meanwhile from the WAL and
  replaces the file under a short hold of the database (the last few
  commits are applied during it). `/ready` stays 200 throughout. The copy
  needs free disk for the live data; WAL segments are kept until it is in.
  The start is logged (`online storage compaction started`). Every write
  goes through the WAL, receipt sweeps and aborted outcomes included, so
  only a shutdown gives the copy up. A copy left behind by a crash is
  removed at the next start.

If a reader holds the store, the server retries for up to 2 s, then defers
to the next interval. Outcomes are logged: `storage compaction complete`
with `before_bytes` and `after_bytes` (info), or `compaction deferred`.

| Setting | Default | Effect |
|---|---|---|
| `compact-interval-seconds` | 300 | Check period and minimum spacing; `0` disables automatic compaction. |
| `compact-quiesce-seconds` | 10 | Quiet time required after the last commit. |
| `compact-growth-percent` | 150 | File growth needed to trigger. |
| `compact-max-file-bytes` | 1 GiB | Largest file compacted in place; a larger one is compacted online. `0` = no cap (always in place). |

Because of the quiet gate, compaction does not start during sustained write
load; an online compaction keeps serving the writes that arrive after it
started. In measurements, gated compaction at a 1 s interval left ingest speed
unchanged, while ungated compaction during writes slowed ingest about 70×.
Compaction brings the file down toward the live size but not below it:
expect the file to remain larger than live data.

After `purgeTenant`, the freed space is returned at the first compaction
after the store goes quiet (in the measured run, half the tenants purged,
the store shrank to 0.58× at the next 300 s tick).

### Offline compaction

To reclaim space at a time you choose with the node down, stop the server
and run:

```bash
sudo systemctl stop rushdb
sudo -u rushdb rushdb serve --data-dir /var/lib/rushdb --compact
sudo systemctl start rushdb
```

```text
compact: store compacted at commit index 182344
```

It needs exclusive access and fails if the server is still running. Pass the
same tenancy flag the directory was created with.

## WAL retention

The WAL keeps only what someone still needs, like PostgreSQL with
`wal_keep_size = 0`. At each checkpoint it is truncated (a whole segment at
a time) up to the lowest of:

- the oldest commit an open reader is using;
- the oldest commit a **retention consumer** still needs: a follower
  (`replica-<id>`), the WAL archiver (`wal-archive`), a recent base backup
  (`backup`), or an open cursor;
- the newest commit minus `tx-log-keep-commits`.

Two hard caps override every consumer:

| Setting | Default | Effect |
|---|---|---|
| `tx-log-retention-bytes` | 4 GiB | Oldest commits are pruned until the WAL fits. `0` = no byte cap. |
| `tx-log-retention-commits` | 100,000 | The WAL never holds more than the last N commits. |
| `tx-log-keep-all` | false | Removes the commit cap (the byte cap still applies). |
| `tx-log-keep-commits` | 0 | Commits kept even when nobody needs them (for followers that start empty). |
| `retention-consumer-lease-seconds` | 86,400 | A consumer that stops acknowledging is dropped after this long. |

A consumer that falls behind a hard cap is dropped: a follower must be
rebuilt from a new base backup, and the WAL archive has a gap until the next
base backup. Peak WAL size is the byte cap plus one 64 MiB segment.

Watch `rushdb_wal_retained_bytes`, `rushdb_retention_consumers`, and
`rushdb_retention_protected_floor`.

## Disk guard

When free space on the data directory's filesystem drops below
`disk-space-threshold-percent` (default 10%):

- write operations on every transport are refused with `unavailable`
  ("free disk N% is below the configured threshold of T%
  (disk-space-threshold-percent); writes rejected"; HTTP 503), counted by
  `rushdb_disk_guard_rejections_total` and logged at most once a minute;
- `/ready` returns 503 with reason `free disk below threshold`,
  `diskFreePercent` and `diskSpaceThresholdPercent`;
- reads keep working.

Writes resume automatically once space is freed. Set the threshold to `0`
to disable the guard (not recommended).

> **Warning:** The guard is enforced on the HTTP transport. Writes arriving
> over PostgreSQL wire, gRPC, or Bolt are not checked against it. If the
> disk does fill up mid-commit, the write path stops, `/ready` reports
> `durable publisher failed`, and the server must be restarted after space
> is freed.

## Diagnosing growth

| Observation | Likely cause | Action |
|---|---|---|
| `rushdb_storage_file_bytes` much larger than data + history + receipts | Page slack after deletes, purges, or rewrites | Let idle compaction run, or `--compact` offline. |
| `rushdb_storage_history_bytes` growing | A long-lived reader | Check `rushdb_retention_oldest_reader_commit`; close long cursors and transactions. |
| `rushdb_wal_retained_bytes` growing | A follower, the archiver, or a base backup consumer is behind | Check `rushdb_retention_protected_floor` and follower logs. |
| `rushdb_storage_receipt_bytes` large | High commit rate × idempotency window | Lower `idempotency-window-seconds` if you do not need 24 h retries. |
| `rushdb_storage_data_bytes` growing | Real data | Plan capacity. |

## Guidance

- **Bulk loads:** leave compaction on; the quiet gate keeps it out of the
  way, and the size cap keeps a store that grew past 1 GiB from being
  rewritten under traffic. Larger batches reduce churn per record.
- **What a commit writes:** its framed record to the WAL (one fsync per
  group, `rushdb_storage_wal_bytes_total`), and its base and derived rows to
  the store (`rushdb_storage_applied_bytes_total`). Derived rows (counters,
  dictionary refcounts, presence) are versioned like records, so a pinned
  snapshot reads exact counts; a counter overwritten by every commit
  therefore adds a version per commit, reclaimed by the maintenance tick
  once no snapshot needs it. Compare the two counters with
  `rushdb_storage_file_bytes` and the process's block writes to see where
  the bytes go.
- **Between large campaigns:** purge the tenants you no longer need, then run
  `--compact` with the server stopped.
- **Measuring load times:** record `rushdb_storage_file_bytes` next to each
  measurement; a cold page cache and a large uncompacted file both slow the
  first pass.

## Data migrations at start

When a release changes how rows are stored, the node rewrites the rows an
earlier release wrote during start-up, before it accepts any request (boot
phase `migrations`). Each migration commits its rewrites through the
write-ahead log like any write, in bounded batches. A tenant with nothing in
the old form is recognized with one read and left untouched, so starting an
up-to-date store writes nothing. While a tenant is being rewritten it holds
a progress row, removed with the last batch: a start that stopped part way
finds it and finishes the tenant. A replica
does not migrate on its own: it receives the leader's rewrites. A row that
is in neither the old nor the new form stops the start with an error that
names its key, rather than serving data the engine cannot read. The log
line `data migration applied` reports the tenants and rows rewritten.

| Migration | Release | What it rewrites |
|---|---|---|
| `0001-binary-vector-bindings` | 3.0.7 | Vector binding rows from JSON documents to the 17-byte binding value. No re-indexing is needed; vectors, slots and ANN segments are unchanged. |
| `0002-datetime-microseconds` | 3.0.14 | Datetime values from UTC epoch milliseconds to microseconds with the UTC offset, each as the same instant in UTC; the value dictionary and ordered indexes follow. It runs once, on a store still in the 3.0.13 format, which then records format 7: 3.0.13 and earlier refuse the store afterwards, so back it up before upgrading. A start that stopped part way finishes the rest. |

Start time grows with the rows a migration rewrites (one batch of 4,096
rows per commit), once.

## See also

- [Capacity planning](capacity-planning.md)
- [Backup and restore](backup-and-restore.md)
- [Monitoring](monitoring.md)
- [Configuration reference](../reference/configuration-reference.md#maintenance-retention-and-compaction)
