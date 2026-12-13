# Benchmarks

ThingDB is an embedded key-value database, while Thingd adds a higher-level
semantic store above storage engines. This guide therefore keeps two kinds of
measurement separate: raw key/value workloads for database engines, and
Thingd object/event/queue/search workloads for the complete semantic layer.
Neither should be read as a portable product-speed claim. Results vary with
CPU, filesystem, thermal state, Rust version, and iteration count.

The Thingd storage benchmark compares its in-memory adapter, the default
RocksDB-backed persistent adapter, and the experimental ThingDB adapter; it
does not benchmark REST, MCP, or sidecar throughput.

The `--backend comparable` track added to the same executable compares raw
key/value operations only. It keeps the Thingd semantic suite separate: SQLite,
Fjall, and Redis are not being compared as implementations of Thingd objects,
events, queues, vectors, or search. `MemoryCache` is also reported separately
from both database tracks.

## Run

```bash
pnpm bench:rust
pnpm bench:rust:smoke
pnpm bench:rust:structured
```

The default is 5,000 iterations. Override it with either
`THINGD_BENCH_ITERS=20000 pnpm bench:rust` or by passing the count directly to
the Rust example. The smoke command uses 10 deterministic iterations and is
intended only to verify that the benchmark remains buildable and runnable.

The Rust storage benchmark is one unified harness: WAL, object, event, queue,
search, vector, batch, delete, concurrency, encryption, and lifecycle workloads
are all measured by the same executable against the selected backends. WAL
measurements are included in the normal structured run rather than maintained
as a separate benchmark. Use `--repetitions 5 --phase wal-hardening` when
recording a Phase 1A comparison; generated JSON and JSONL files must not be
committed.

For a reproducible RocksDB-vs-ThingDB run with structured output:

```bash
cargo run --release -p thingd --example storage_bench --features persistent,search,vectors -- \
  --iterations 1000 --seed 42 --backend all --reliability \
  --output target/storage-benchmark.json
```

Use `--output target/storage-benchmark.csv` for a flat CSV result. The output
includes commit, Rust, operating system, architecture, CPU model, filesystem,
seed, operation counts, throughput, and durable directory size. Sampled
workloads include p50/p95/p99/max latency; aggregate timing rows explicitly
mark latency as unsampled rather than presenting a synthetic percentile. Each
durable backend gets a fresh temporary directory, and correctness/reopen checks
run before the command succeeds. A correctness or recovery error is a failed
run, not a performance datapoint.

Every run is also appended automatically to
`target/storage-benchmark-history.jsonl`. Set `--history` or
`THINGD_BENCH_HISTORY` to retain history elsewhere, and set `--phase` or
`THINGD_BENCH_PHASE` to label a run, for example `reliability-baseline`,
`wal-group-commit`, or `table-indexes`. Each history record contains the date,
branch, commit, environment, selected backend, and all measured RocksDB,
ThingDB, or in-memory workload rows. This makes repeated runs comparable by
phase and date without committing machine-specific results.

The benchmark selects `--backend all|durable|rocksdb|thingdb|memory|cache|comparable`; `all` is the
default and is the required comparison mode. Use `--backend durable` to run only
the synchronous RocksDB and durable ThingDB pair. It measures object, event, queue,
search, vector search, batch, count, delete, concurrent-read, and
lock-contention operations for the selected adapters. In comparison mode, `all`
includes the reference memory engine, ThingDB RAM mode, durable RocksDB, and
durable ThingDB. It also includes the standalone ThingDB RAM cache as
`thingdb-cache`.

The semantic `semantic_serialized_read_*` and
`semantic_serialized_contention_4r1w` rows use the adapter's current `&mut`
storage contract and an outer mutex, so they are adapter-serialization probes,
not engine-concurrency results. Use the `raw_concurrent_*` ThingDB keyspace
rows and `wal-concurrent-write` diagnostics for concurrency evidence; never
compare the serialized rows as proof that a backend's engine is concurrent.

ThingDB RAM runs also record internal pipeline diagnostics in the structured
output: keyspace lookup, lock wait/hold time, value cloning, mutation,
iteration, Thingd-layer deserialization, and search timing. These diagnostics
explain a result but are not themselves performance guarantees. A focused
repeatable smoke run is:

```bash
cargo run --release -p thingd --example storage_bench --features persistent,search,vectors -- \
  --iterations 100 --repetitions 5 --seed 42 --backend thingdb \
  --phase thingdb-ram-performance-smoke \
  --output target/thingdb-ram-performance.json \
  --history target/thingdb-ram-performance.jsonl
```

Use larger 50K and 100K runs only after the smoke run passes correctness and
filesystem isolation. Thingd semantic results must not be compared directly
with Redis results or treated as production claims.

## Comparable database benchmark

`storage_bench --backend comparable` reuses this executable for a raw byte-key /
byte-value workload matrix. It creates fresh in-process stores or temporary
directories for each engine and repetition, uses identical deterministic
keys/values and warmup, then checks the final sorted logical digest across all
engines before the command succeeds. A missing Redis endpoint, mismatched
digest, or failed operation makes the run incomplete. The JSON records engine
and server versions, durability settings, client topology, disk bytes, logical
entry count/digest, latency distributions, and Redis-reported memory/AOF size
separately from benchmark-client RSS/CPU.

The matrix is split by guarantee and topology:

| Track | Engine/mode | Configuration being measured |
| --- | --- | --- |
| RAM | ThingDB RAM | In-process, no filesystem or WAL |
| RAM | SQLite `:memory:` | In-process SQLite memory database; `journal_mode=MEMORY`, `synchronous=OFF` |
| RAM | Redis | Loopback server with `appendonly=no` and snapshots disabled; client/server results remain distinct |
| Durable | ThingDB | WAL sync-before-ack on each single write; atomic batches |
| Durable | RocksDB | Synchronous write option on each single write and batch |
| Durable | SQLite | WAL with `synchronous=FULL`; each single write commits independently |
| Durable | Fjall | `PersistMode::SyncAll` after each single write and atomic batch |
| Separate server durability | Redis AOF | `appendonly=yes`, `appendfsync=always`; loopback request/reply includes network and server costs |

The Rust comparison libraries are exact-pinned as benchmark-only dependencies
in `crates/thingd/Cargo.toml`; they are not normal Thingd or standalone ThingDB
runtime dependencies. The Redis CI image is version-pinned to `redis:8.10.2`.
The comparison asserts Redis configuration and refuses non-loopback endpoints,
so it cannot accidentally turn a shared/production Redis instance into a test
target. CI starts isolated containers for the non-persistent and AOF-always
profiles.

Run on a dedicated Linux host with Docker available. For a local run, start two
dedicated Redis containers (do not point this benchmark at an existing shared
server):

```bash
docker run --rm -d --name thingd-bench-redis-ram -p 6379:6379 redis:8.10.2 \
  redis-server --save "" --appendonly no
docker run --rm -d --name thingd-bench-redis-aof -p 6380:6379 redis:8.10.2 \
  redis-server --save "" --appendonly yes --appendfsync always

THINGD_BENCH_REDIS_URL=redis://127.0.0.1:6379/15 \
THINGD_BENCH_REDIS_AOF_URL=redis://127.0.0.1:6380/14 \
cargo run --release -p thingd --example storage_bench \
  --features persistent,search,vectors,benchmark -- \
  --iterations 1000 --repetitions 1 --seed 42 --backend comparable \
  --phase comparable-kv-smoke \
  --output target/comparable-kv-smoke.json \
  --history target/comparable-kv-history.jsonl
```

The harness restricts Redis URLs to loopback, checks persistence settings, and
uses a unique key namespace per process/repetition. It deletes only that
namespace after recording results. Docker data remains inside the disposable
container. Stop the named containers after the run:

```bash
docker stop thingd-bench-redis-ram thingd-bench-redis-aof
```

The reportable sequence is 1K operations × 1 correctness smoke, then 10K × 5
repetitions; attempt 100K × 5 only when the prior stage is stable. Each
repetition compares sequential sync writes, deterministic random updates, hit
and miss reads, atomic batches, prefix and bounded-range scans, deletes, and
four-writer concurrent puts. SQLite and Redis rows explicitly record that the
current probe uses one shared client connection; this is client/connection
topology evidence, not a claim about maximum database-server concurrency.
Redis `appendfsync everysec` is never used as a durability-equivalent result.

Use the manual Linux workflow for reproducible evidence:

```bash
gh workflow run "Durable benchmark" --ref development \
  -f benchmark_track=comparable -f iterations=1000 -f repetitions=1
```

Run the same with `iterations=10000` and `repetitions=5` for the first
reportable cross-database comparison. No dated cross-database summary is
published yet: the existing historical 10K × 5 run is ThingDB-versus-RocksDB
only, from commit `c9e617f`, and is not evidence for this matrix. Do not turn
future host-specific measurements into universal speed claims. Each public
summary must state its date, engine/server versions, host, filesystem,
durability policy, topology, operation mix, repetition count, and detailed
report link.

Standalone ThingDB bindings share the same engine and durability semantics.
Use the raw key/value workload as the reference baseline, then measure any
language-boundary overhead separately with identical byte payloads, sync
policy, host, and repetition settings. Do not set public latency or memory
thresholds until those repeatable baselines exist.

Use `--backend cache` for a focused ThingDB cache run. This measures byte
key/value inserts, hot reads, mixed access, TTL/LRU bounds, latency
percentiles, and four-thread contention. The cache is a separate process-local
RAM primitive; its numbers must not be confused with Thingd semantic object
storage or durable ThingDB. It creates no WAL, table, manifest, or temporary
database files.
Use `--reliability` (or `THINGD_BENCH_RELIABILITY=1`) to run the deterministic
preflight before recording benchmark results. The preflight checks object
updates/deletes, events, queues, links, search cleanup, atomic batches,
concurrent readers/writers, repeated ThingDB RAM instances, and zero journal
usage. A failed preflight exits non-zero; its throughput results must not be
used as a passing performance datapoint.

Use `--repetitions 5` or `THINGD_BENCH_REPETITIONS=5` for phase comparisons.
Structured JSON output includes grouped median, minimum, maximum, and spread
throughput summaries in addition to each repetition's raw result. Resource
metadata reports peak RSS and process CPU time when the host permits `ps`
sampling; otherwise it records an explicit `unsupported: ...` status. This
avoids treating missing host instrumentation as zero usage or a passing scale
qualification.

Durable comparisons support two explicitly different durability profiles:

- `--durability-profile native-sync` is production-equivalent: RocksDB uses
  synchronous writes and ThingDB acknowledges only after its WAL sync boundary.
- `--durability-profile common-fsync` is a benchmark-only diagnostic profile
  that uses full-file synchronization for both backends to help separate
  filesystem-sync cost from engine overhead. It must not be used as a
  production-performance claim.

For a durable comparison with reliability and qualification preflight:

```bash
cargo run --release -p thingd --example storage_bench \
  --features persistent,search,vectors,benchmark -- \
  --iterations 1000 --repetitions 5 --seed 42 --backend durable \
  --reliability --qualification --phase durable-native-sync-1k \
  --output target/durable-native-sync-1k.json \
  --history target/durable-benchmark-history.jsonl
```

Encrypted RocksDB and ThingDB runs are reported as a separate comparison pair
in the same output. Every backend uses a fresh directory, the same seed, and
the same release binary. Full qualification must omit `--queue-iterations` and
include the complete queue workload; reduced or interrupted runs are
exploratory evidence only.

For supported Linux resource measurements, the repository also provides a
manual GitHub Actions workflow. It uploads the structured JSON and JSONL
results as artifacts and fails if RSS/CPU sampling or the reliability and
qualification preflights are incomplete:

```bash
gh workflow run "Durable benchmark" --ref development \
  -f iterations=1000 -f repetitions=5 -f durability_profile=native-sync
```

Use `durability_profile=common-fsync` only for diagnostic comparisons. The
workflow is not part of the release or deployment workflows, and generated
benchmark artifacts are not committed.

For exploratory large-record runs whose queue transitions would otherwise
dominate local runtime, use `--queue-iterations <n>` or
`THINGD_BENCH_QUEUE_ITERS=<n>`. The limit is recorded in benchmark metadata and
does not reduce object, event, scan, or maintenance workloads. It is not valid
for a full qualification claim; qualification runs must omit it and exercise
the complete queue workload at the declared dataset size.
The WAL-hardening and group-commit phases additionally record
`wal-single-write`, `wal-explicit-batch`, `wal-concurrent-write`, and
`wal-recovery` rows. The immutable-table and recovery phases additionally
record `table-compaction` and `table-recovery` rows plus ThingDB WAL timing
diagnostics. Single writes remain
sync-before-ack; grouped writes reduce physical sync calls without trading
durability for throughput. Group-commit diagnostics include logical commits,
physical sync calls, average and maximum group size, and queue wait time.
Phase 1C adds table-layer and compaction measurements; compare WAL growth,
compaction duration, table count, total disk usage, restart recovery, and
compacted read correctness against the Phase 1B history. Phase 2 adds
interrupted-maintenance fault tests and compares recovery time and final
logical state after each deterministic fault boundary.
Phase 3 additionally records mutable-table bytes, automatic flush count, total
flush time, and whether the configured mutable-table bound was exceeded. Normal
durable commits acknowledge after WAL sync and state application; bounded
background flushing may complete afterward. A bounded-memtable run must verify
that acknowledged writes survive reopen and that an injected flush failure
blocks further writes until recovery.
Use `--memtable-bytes <bytes>` (or `THINGD_BENCH_MEMTABLE_BYTES`) to make the
bound explicit and reproducible. For example:

```bash
cargo run --release -p thingd --example storage_bench --features persistent,search,vectors -- \
  --iterations 100000 --repetitions 5 --seed 42 --backend all \
  --memtable-bytes 8388608 --phase phase-3-bounded-memtables \
  --output target/phase-3-bounded-memtables.json \
  --history target/storage-benchmark-history.jsonl
```

Phase 4 adds table-layer point-read and restart measurements. Compare cold
startup, post-reopen point reads, ordered scans, and memory/disk usage against
the Phase 3 history. A passing result requires identical logical results after
flush, restart, tombstone application, and compaction; it is not a promotion
claim by itself.

Each persistent run also reports a reopen/startup duration and first-search
latency. To exercise the low-memory path on Linux/macOS, run the benchmark in
an externally constrained process and record the platform's peak RSS:

```bash
ulimit -v 1048576
THINGD_BENCH_ITERS=100 cargo run --release -p thingd --example storage_bench --features persistent,search,vectors
```

Repeat with `ulimit -v 2097152`. The limit is an operator-controlled benchmark
constraint rather than a production setting; a process that exceeds it must
fail clearly, not be treated as a passing performance result.

Use `THINGD_BENCH_SEARCH_MODE=disabled` to measure the low-memory fallback scan
without opening a persistent search index. Use `persistent` for the normal
Tantivy path and `persistent-no-rebuild` for the no-startup-rebuild path.
It uses temporary databases and does not leave benchmark data in the repo.

For controlled durable qualification, add `--qualification` (or set
`THINGD_BENCH_QUALIFICATION=1`). This runs the existing unified benchmark's
deterministic reopen, compaction, cross-backend logical repack, source
preservation, and destination validation checks for RocksDB and ThingDB. The
checks use fresh temporary directories and are recorded in the structured
output under `qualification`; a failure stops the run. This is operational
evidence only and does not make ThingDB production-ready or change the
RocksDB default.

Use `--backend thingdb-memory` for a RAM-only ThingDB run without the durable
WAL workloads. This is useful for isolating process-local queue and object
performance; it does not qualify durable ThingDB.

For a dependency-refresh qualification run, use the same release binary and
dataset settings for every backend:

```bash
cargo run --release -p thingd --example storage_bench --features persistent,search,vectors -- \
  --iterations 100000 --repetitions 5 --seed 42 --backend all \
  --reliability --qualification --phase dependency-refresh-100k \
  --output target/dependency-refresh-100k.json \
  --history target/storage-benchmark-history.jsonl
```

This is a full all-backend run: it includes the complete queue workload and
durable reopen, compaction, repack, encryption, and validation checks. Record
the structured output as a local or CI artifact; do not commit machine-specific
results. A timeout, memory limit, failed reliability check, or incomplete
queue workload is blocked evidence, not a passing qualification result.

The current Phase 5 development smoke uses the same command shape at 1,000
iterations and one repetition. Its correctness, reliability, reopen,
compaction, encryption, and both logical repack directions passed locally.
This is a qualification harness check only; the five-repeat 10K and 100K
comparison gates remain pending.

The durable write-path smoke also passes at 100 iterations with the same
correctness and recovery preflight. It confirms that durable ThingDB remains
substantially slower for synchronous sequential writes; the 10K qualification
run is currently blocked by runtime, so no scale or promotion claim is made.

## ThingDB benchmark plan

ThingDB benchmarking is a promotion gate, not a marketing benchmark. Every
ThingDB result must include the matching RocksDB result from the same binary,
machine, filesystem, dataset, and workload configuration.

### Workload matrix

Run each workload against both durable backends at 10k, 100k, and 1M logical
records. Add 10M records only after the 1M run is stable.

| Area | Workloads |
| --- | --- |
| Ingest and updates | sequential puts, random puts, updates, mixed put/update |
| Reads | point gets, random reads, cold restart reads, concurrent reads |
| Ordered access | prefix scans, bounded range scans, full ordered scans |
| Deletes | random deletes, delete-heavy mixed workload, tombstone cleanup |
| Atomicity | single-key writes, multi-key batches, cross-keyspace batches |
| Durability | sync writes, restart after each workload, WAL truncation/replay |
| Maintenance | flush, compaction, interrupted compaction, repeated reopen |
| Search integration | durable writes plus derived Tantivy rebuild and catch-up |
| Operations | repack, backup/restore, encryption reopen, disk usage and rollback |

### Measurements

Record throughput and p50/p95/p99 latency for each operation, plus total
ingest time, restart time, recovery time, compaction time, peak RSS, CPU time,
WAL bytes, table bytes, total disk usage, write amplification, and read/write
stall time. Record failures, checksum errors, lost records, duplicate records,
and search lag separately from normal latency.

Run at least five repetitions per workload and report the median plus the
spread. Use release builds, pinned Rust and dependency versions, a dedicated
filesystem, and the same logical input for both backends. Separate cold-cache
and warm-cache runs, and report whether Tantivy is disabled, synchronous, or
asynchronous. Never compare numbers from different machines as a regression
claim.

### Reliability and promotion gates

Before moving beyond the experimental phase:

- differential tests must produce identical logical records, ordering,
  versions, deletes, queues, links, schemas, vectors, and replication state;
- every WAL, flush, manifest, and compaction fault-injection point must recover
  without acknowledged data loss or silent corruption;
- fuzz/property tests must cover key/value encoding, WAL framing, manifests,
  table records, truncation, and recovery decisions;
- 1M-record runs must complete within the documented memory budget and report
  bounded restart/recovery time;
- ThingDB must meet provisional targets of at least 80% of RocksDB throughput,
  no more than 2x RocksDB p99 latency for the defined core workloads, and no
  more than 1.5x total disk usage, or the gap must be explicitly accepted;
- repack, encryption, backup/restore, rollback, and derived-search rebuilds
  must pass with the source database preserved.

These are provisional promotion targets for the combined benchmark and
reliability gate, not current claims. The current ThingDB implementation is
expected to miss some durable targets. ThingDB RAM must first demonstrate
semantic parity, bounded memory behavior, and no filesystem artifacts before
it can be considered for the separate default-adoption phase.

## Benchmark status

The benchmark is intentionally methodology-first. Recent local smoke runs use
the same release binary, fixed seed, fresh directories, and correctness and
recovery preflight for every backend. They show that ThingDB RAM is a viable
filesystem-free process-local path, while durable ThingDB is relatively strong
on some reads and batches but remains substantially slower for synchronous
isolated writes than RocksDB.

### Latest development structured run

On 2026-09-22, the `development` checkout completed the deterministic
structured run from `49d1a6f` with 1,000 iterations, five repetitions, seed 42,
all backends, native-sync durability, and the reliability preflight enabled.
Both RocksDB and ThingDB correctness checks passed, and the reliability
preflight passed. The host did not expose RSS or CPU-time sampling, so this is
not a qualification datapoint.

| Workload | RocksDB durable | ThingDB durable | ThingDB/RocksDB |
| --- | ---: | ---: | ---: |
| `object_put` | 3,243 ops/s | 112 ops/s | 3.45% |
| `object_get` | 515,785 ops/s | 503,926 ops/s | 97.70% |
| `object_batch` | 246,490 ops/s | 79,480 ops/s | 32.24% |
| `event_append` | 2,572 ops/s | 113 ops/s | 4.39% |
| `event_batch` | 291,562 ops/s | 106,205 ops/s | 36.42% |
| `queue_push` | 2,931 ops/s | 114 ops/s | 3.88% |
| `queue_batch` | 240,606 ops/s | 93,473 ops/s | 38.84% |
| `search` | 91 ops/s | 7,866 ops/s | 8643.95% |
| `search_filtered` | 126 ops/s | 17,830 ops/s | 14150.79% |

The original `vector_search_top10` figures from this run are invalid: the
`vectors` feature was not enabled, so persistent vector search returned an
empty result. They must not be used for performance comparisons.

The run indicates that ThingDB's strongest current areas include point reads,
full-text search, and the batched workload family. The main
improvement targets remain synchronous isolated writes, queue claim/ack paths,
and durable batch throughput. Compared with the previous 1,000-iteration,
five-repetition history record, the current run improved ThingDB `object_batch`
by 10.32%, `event_batch` by 23.52%, `queue_batch` by 27.62%, and
`put_batch_1000` by 21.41%; these are directional comparisons because that
record was from a different branch and commit.

These findings are development evidence, not universal throughput claims. The
full five-repeat 10K and 100K qualification gates remain separate and must be
run on the same machine, filesystem, dataset, and build before results can be
used for promotion decisions. Generated structured output is ignored by Git
and should be retained as a workflow artifact or private local evidence.

## Node.js SDK benchmark

```bash
pnpm bench:node
node packages/thingd/bench/node-bench.mjs 20000
```

This exercises the public SDK through ThingDB RAM when the native driver is
available and through the portable in-memory fallback otherwise. Existing
machine-specific historical results may refer to the previous temporary native
path and are not directly comparable to current ThingDB RAM results.

| Driver | Representative operation | Ops/sec |
| --- | --- | ---: |
| memory | object_put | 9,613 |
| memory | object_get | 289,503 |
| memory | event_append | 33,389 |
| memory | queue_claim | 35,268 |
| native | object_put | 5 |
| native | object_get | 33,708 |
| native | event_append | 3 |
| native | queue_claim | 551 |

Node benchmark numbers are also machine-local and should be recorded with
their date, commit, Node version, and iteration count.

## Documentation policy

Benchmark output is not updated automatically because performance numbers are
environment-specific. Code changes that alter benchmark operations must update
this page and the benchmark smoke check. CI should validate that the command
still builds and runs, but should not enforce ops/sec thresholds on shared
runners.
