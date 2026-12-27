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

`bench:api` measures the Node SDK's REST adapter and MCP protocol calls against
a local Thingd sidecar. It reports per-call p50/p95/p99/max latency and
throughput for object, search, event, and queue workloads. MCP uses the
official MCP SDK transport directly, so the result excludes `CloudThingStore`
response decoding. This is
sidecar/API-path evidence; it excludes Cloud gateway, tenant routing, internet,
and production traffic. Keep the server build, storage mode, host, dataset,
iterations, repetitions, and concurrency identical when comparing runs.
REST and MCP listing both return object data, but their response envelopes and
object shapes differ, so their list timings are not strictly payload-equivalent. Write
timings include REST replication or MCP audit bookkeeping enabled by the
sidecar configuration.

An exploratory local run on 2026-12-20 used a debug sidecar on an Apple M1 Max,
RocksDB, persistent search, a 1,000-object seed per adapter, and a 256-byte
payload. Rate limiting was disabled and the journal ceiling was 1 GiB. Three
repetitions used only 10 measured calls each after 10 warmups. At concurrency
1, REST search p50 ranged from 126.1 to 127.1 ms and MCP search from 169.2 to
170.0 ms. At concurrency 8, REST search p50 ranged from 1,142 to 1,155 ms and
MCP search from 376 to 1,263 ms. These are per-repetition ranges, not pooled
statistics or Cloud gateway measurements. The second run reused the database
from the first, so the concurrency runs do not have identical starting state.
The response formats and side effects also differ, the sidecar was a debug
build, and a short process sample overlapped the first run. Ten samples per
repetition cannot establish reliable tail percentiles. A mixed-workload sample
included indexing work but did not isolate search contention; profile a single
search workload with a fresh database before proposing an optimization.

A release-sidecar follow-up on the same Apple Silicon host used a fresh RocksDB
directory for each adapter and concurrency, 1,000 seeded objects per adapter,
persistent search, a 256-byte payload, and five repetitions of 100 measured
calls after 25 warmups. Search ran separately from batch writes. Across the
five per-run throughput figures, REST search ranged from 165 to 181 ops/s at
concurrency 1 and 192 to 215 ops/s at concurrency 8. MCP search ranged from 91
to 167 ops/s at concurrency 1 and 191 to 227 ops/s at concurrency 8. Per-call
median latency increased at concurrency 8 for both paths. These are local
call-path measurements, not a Cloud gateway comparison.

REST `object_put_batch_50` completed 100 calls per repetition at both
concurrency levels, with per-run throughput ranging from 47 to 145 ops/s at
concurrency 1 and 68 to 248 ops/s at concurrency 8. MCP completed the same
operation with 10 calls per repetition; a 100-call run reached the sidecar's
`compacting` maintenance state and returned an error. The MCP batch figures
therefore have a smaller sample and are not comparable to the REST batch
figures. The mixed-workload API run was not repeated. The API harness skips
queue seeding when the selected workload does not use queues.

A paired Node 24.19 run on 2026-12-21 used separate fresh RocksDB directories
for concurrency 1 and 8, persistent search, a 1,000-object seed per adapter,
10 measured calls after 10 warmups, and three repetitions per operation. It
measured search, object list, event list, queue claim, and 50-object batch
writes through REST and MCP. Values below are the median of the three
per-repetition throughput, p50, and p95 values. The debug sidecar runs on an
Apple-Silicon macOS host; the small per-repetition samples make the results
directional rather than stable tail-latency estimates.

| Concurrency | Adapter | Operation | Ops/s | p50 | p95 |
| ---: | --- | --- | ---: | ---: | ---: |
| 1 | REST | `object_list_100` | 179.3 | 5.64 ms | 5.96 ms |
| 1 | MCP | `object_list_100` | 155.6 | 6.42 ms | 6.67 ms |
| 1 | REST | `search_top_20` | 7.9 | 125.94 ms | 127.33 ms |
| 1 | MCP | `search_top_20` | 6.0 | 166.10 ms | 168.97 ms |
| 1 | REST | `event_list_100` | 667.7 | 1.50 ms | 1.63 ms |
| 1 | MCP | `event_list_100` | 613.4 | 1.62 ms | 1.98 ms |
| 1 | REST | `queue_claim` | 191.8 | 4.90 ms | 7.54 ms |
| 1 | MCP | `queue_claim` | 211.4 | 4.90 ms | 6.92 ms |
| 1 | REST | `object_put_batch_50` | 31.2 | 32.57 ms | 46.62 ms |
| 1 | MCP | `object_put_batch_50` | 3.8 | 258.97 ms | 316.26 ms |
| 8 | REST | `object_list_100` | 667.0 | 8.17 ms | 13.14 ms |
| 8 | MCP | `object_list_100` | 272.0 | 21.17 ms | 30.53 ms |
| 8 | REST | `search_top_20` | 8.0 | 623.60 ms | 994.26 ms |
| 8 | MCP | `search_top_20` | 6.1 | 823.36 ms | 1,315.93 ms |
| 8 | REST | `event_list_100` | 2,478.6 | 2.11 ms | 2.20 ms |
| 8 | MCP | `event_list_100` | 2,307.2 | 2.42 ms | 2.83 ms |
| 8 | REST | `queue_claim` | 490.3 | 11.69 ms | 20.17 ms |
| 8 | MCP | `queue_claim` | 420.8 | 11.68 ms | 23.72 ms |
| 8 | REST | `object_put_batch_50` | 29.5 | 144.26 ms | 270.75 ms |
| 8 | MCP | `object_put_batch_50` | 3.7 | 1,043.05 ms | 2,670.73 ms |

The persistent-search setup returned maintenance 503s while seeding a fresh
index until the API harness gained a bounded retry for synthetic seed batches.
The successful paired run used that retry. Concurrency 8 increased search
latency substantially for both paths, and MCP batch writes had materially
higher latency than REST in this debug-sidecar sample. These are investigation
signals to profile further, not Cloud gateway or hosted capacity claims.

A follow-up read-path profile on 2026-12-21 used the same Apple-Silicon host
and Node 24.19, fresh RocksDB directories for concurrency 1 and 8, persistent
search, 1,000 synthetic objects per adapter with 256-byte payloads, 50 measured
calls per repetition, three repetitions, and 25 warmups per operation. It
covered object listing, search, event listing, and queue claiming through both
REST and MCP. Each cell reports median throughput and median of the three
per-run p50/p95/p99 estimates; p99 is coarse at 50 samples per repetition.
Writes were excluded from this percentile pass because the full MCP batch-write
profile reaches the sidecar maintenance gate; see the smaller-sample write
profile above.

| Operation | Adapter | Concurrency 1: ops/s; p50/p95/p99 | Concurrency 8: ops/s; p50/p95/p99 |
| --- | --- | ---: | ---: |
| `object_list_100` | REST | 169.4; 5.95/6.20/6.39 ms | 911.4; 7.88/11.28/13.17 ms |
| `object_list_100` | MCP | 153.3; 6.55/6.92/7.17 ms | 316.9; 24.52/25.17/28.95 ms |
| `search_top_20` | REST | 16.2; 61.77/62.56/63.10 ms | 17.0; 471.39/473.25/475.22 ms |
| `search_top_20` | MCP | 23.4; 42.73/43.28/43.36 ms | 25.1; 317.75/318.72/320.83 ms |
| `event_list_100` | REST | 559.9; 1.84/2.06/2.20 ms | 4,093.0; 2.05/2.72/2.89 ms |
| `event_list_100` | MCP | 513.9; 2.00/2.41/2.63 ms | 3,892.7; 1.81/3.06/3.23 ms |
| `queue_claim` | REST | 402.3; 2.47/3.09/3.61 ms | 2,114.6; 3.42/6.33/7.89 ms |
| `queue_claim` | MCP | 211.3; 5.04/6.36/7.10 ms | 388.5; 14.65/39.25/50.26 ms |

The large concurrency-8 throughput figures for event and queue calls include
overlapping requests and should not be compared directly with serial latency.
The run is a local call-path profile, not hosted capacity evidence.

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

For the local sidecar API benchmark, start an isolated Thingd server with
synthetic credentials and a fresh data directory, then run:

```bash
cat >/tmp/thingd-api-benchmark.yaml <<'YAML'
hardening:
  rate_limit_enabled: false
YAML

THINGD_CONFIG=/tmp/thingd-api-benchmark.yaml \
THINGD_HOST=127.0.0.1 THINGD_PORT=17777 \
THINGD_PATH=/tmp/thingd-api-benchmark \
THINGD_AUTH_TOKEN=local-benchmark-token \
THINGD_JOURNAL_MAX_BYTES=1073741824 \
THINGD_SEARCH_MODE=persistent target/debug/thingd-server

THINGD_BENCH_URL=http://127.0.0.1:17777 \
THINGD_BENCH_TOKEN=local-benchmark-token \
THINGD_BENCH_OBJECTS=1000 THINGD_BENCH_ITERS=300 \
THINGD_BENCH_REPETITIONS=3 THINGD_BENCH_CONCURRENCY=1 pnpm bench:api
```

Run the server and benchmark on the same host. Use the same fresh server
storage for each adapter within one run; the harness gives REST and MCP
separate synthetic namespaces. Its JSON report is printed to stdout and should
be retained outside source control with host, binary, storage, and environment
details. The larger journal ceiling avoids the default 32 MiB recovery
backpressure limit truncating the write workload. Repeat at concurrency 1,
then 8 and 32 to show latency/throughput curves. Do not compare these numbers
with the embedded Rust storage benchmark or interpret them as Cloud hosted
latency.

The isolated benchmark config disables the default per-IP rate limit so it
does not cap throughput. Never use that config for a shared or exposed server;
for production-like guardrail tests, keep rate limiting enabled and report its
configured request budget.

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

Vector measurements require the `vectors` feature and use separate collections
of at least 20 objects with 4- and 128-dimensional vectors. Each collection has
one vector per candidate; half the objects match the filter. The benchmark checks
the expected top 10 IDs and descending scores for filtered and unfiltered
search, then records 30 warm samples per case by default. Set
`THINGD_VECTOR_BENCH_SAMPLES` to increase the sample count when profiling. The
`_first` result is the first
query after writing the dataset, not a verified cold-cache measurement. Repeat
the run with different `--iterations` values to compare collection sizes. A
clean cold-cache experiment requires a separately controlled restart and cache
state and must be reported as such.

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

### Feature-enabled vector baseline

On 2026-12-20, an Apple M1 Max macOS development worktree with uncommitted
changes ran the release
benchmark with `persistent,search,vectors`, seed 42, RocksDB, 1,000 objects per
vector collection, and three repetitions. Each repetition checked the expected
top 10 IDs and recorded 30 warm queries per case. The filtered cases matched 500
objects. The following ranges are the lowest and highest per-repetition
percentiles; they are not pooled percentiles.

| Dimensions | Filter | p50 range | p95 range |
| ---: | --- | ---: | ---: |
| 4 | none | 0.529–0.716 ms | 0.778–1.648 ms |
| 4 | even group | 0.524–0.707 ms | 0.789–1.735 ms |
| 128 | none | 2.372–2.490 ms | 2.875–6.113 ms |
| 128 | even group | 2.239–2.503 ms | 2.337–7.024 ms |

A separate single-repetition run with 100 candidates produced warm p50/p95 of
0.102/0.135 ms for unfiltered 4-dimensional search and 0.340/0.382 ms for
unfiltered 128-dimensional search. It used 30 measured queries per case.

These are exploratory local results, not a capacity claim. Both runs used
reduced unrelated queue workloads; RSS and CPU-time sampling were unavailable.
The first-query measurements do not establish cold-cache behavior.

### Compact vector-record follow-up

The persistent vector value now uses a versioned compact binary record. The
reader continues to accept the earlier `StoredVector` JSON values, and keeps
legacy bare-vector JSON support for plaintext key layouts. New and earlier
structured records still pass through the storage codec, so encrypted stores
remain encrypted. Compatibility tests search a mix of all three plaintext
forms and reopen a backup containing both encrypted formats. On 2026-12-20,
the release benchmark ran on the same Apple-Silicon development worktree with
100 warm samples per case and five repetitions. Values below are the median of
the five per-repetition percentiles and are shown beside the earlier baseline's
median; the baseline used 30 warm samples and only one repetition at 100
objects or three at 1,000 objects.

| Candidates | Dimensions | Filter | p50 baseline → follow-up | p95 baseline → follow-up |
| ---: | ---: | --- | ---: | ---: |
| 100 | 4 | none | 0.102 → 0.082 ms | 0.135 → 0.090 ms |
| 100 | 4 | even group | 0.096 → 0.079 ms | 0.097 → 0.090 ms |
| 100 | 128 | none | 0.340 → 0.141 ms | 0.382 → 0.159 ms |
| 100 | 128 | even group | 0.315 → 0.135 ms | 0.332 → 0.143 ms |
| 1,000 | 4 | none | 0.531 → 0.502 ms | 1.039 → 0.797 ms |
| 1,000 | 4 | even group | 0.534 → 0.394 ms | 1.515 → 0.449 ms |
| 1,000 | 128 | none | 2.442 → 0.847 ms | 3.609 → 1.371 ms |
| 1,000 | 128 | even group | 2.307 → 0.762 ms | 2.370 → 0.875 ms |

These results support the decode-cost hypothesis, especially for 128-dimensional
vectors. The 1,000-candidate p95 baseline varied substantially, and its sample
count differs from the follow-up; treat the reductions as directional evidence
until an identical-count baseline is collected. Ordering, filtering, deletion,
reopen, encryption, and snapshot compatibility remain correctness requirements.

A separate five-second macOS `sample` capture targeted repeated unfiltered
128-dimensional searches in a release build with 1,000 vectors. Many main
thread samples were in JSON deserialization of stored vectors. The process
footprint at sampling was reported as 55.5 MB, including the benchmark and
database. This points to decoding as a candidate for further investigation; it
does not establish its share across other dimensions, filters, or hosts. Any
optimization needs a new before/after benchmark and ordering, filter, and tie
regressions.

### Paired persistent-backend vector profile

On 2026-12-21, the release `vector_search_profile` ran on an Apple-Silicon
macOS development host for RocksDB and ThingDB, 100/1,000/10,000 candidates,
4/128 dimensions, and unfiltered/even-group-filtered searches. Every case
validated top-10 IDs, score order, and filter membership. It recorded 30
first-query samples after reopening the engine and 30 warm samples. Times are
per-query p50/p95 in milliseconds; the “first” column is not an OS-cold cache
measurement. The process did not expose memory measurements.

| Backend | Candidates | Dimensions | Filter | First p50/p95 | Warm p50/p95 |
| --- | ---: | ---: | --- | ---: | ---: |
| RocksDB | 100 | 4 | none | 0.104 / 0.124 | 0.054 / 0.056 |
| RocksDB | 100 | 4 | even | 0.124 / 0.142 | 0.068 / 0.072 |
| RocksDB | 100 | 128 | none | 0.189 / 0.200 | 0.104 / 0.111 |
| RocksDB | 100 | 128 | even | 0.220 / 0.237 | 0.138 / 0.174 |
| RocksDB | 1,000 | 4 | none | 0.495 / 0.515 | 0.380 / 0.450 |
| RocksDB | 1,000 | 4 | even | 0.520 / 0.550 | 0.406 / 0.502 |
| RocksDB | 1,000 | 128 | none | 1.103 / 1.155 | 0.762 / 0.847 |
| RocksDB | 1,000 | 128 | even | 1.132 / 1.222 | 0.792 / 0.863 |
| RocksDB | 10,000 | 4 | none | 4.179 / 4.391 | 3.663 / 3.896 |
| RocksDB | 10,000 | 4 | even | 4.198 / 4.307 | 3.769 / 3.984 |
| RocksDB | 10,000 | 128 | none | 10.176 / 10.656 | 7.543 / 8.078 |
| RocksDB | 10,000 | 128 | even | 10.262 / 10.674 | 7.842 / 8.204 |
| ThingDB | 100 | 4 | none | 0.129 / 0.304 | 0.083 / 0.118 |
| ThingDB | 100 | 4 | even | 0.127 / 0.355 | 0.088 / 0.091 |
| ThingDB | 100 | 128 | none | 0.238 / 0.463 | 0.222 / 0.684 |
| ThingDB | 100 | 128 | even | 0.252 / 0.391 | 0.359 / 0.455 |
| ThingDB | 1,000 | 4 | none | 0.712 / 1.406 | 0.678 / 0.790 |
| ThingDB | 1,000 | 4 | even | 0.893 / 1.694 | 0.681 / 0.843 |
| ThingDB | 1,000 | 128 | none | 1.120 / 2.200 | 1.055 / 1.141 |
| ThingDB | 1,000 | 128 | even | 1.143 / 1.957 | 1.153 / 1.301 |
| ThingDB | 10,000 | 4 | none | 7.322 / 8.643 | 7.362 / 7.527 |
| ThingDB | 10,000 | 4 | even | 7.331 / 9.016 | 7.399 / 7.635 |
| ThingDB | 10,000 | 128 | none | 11.422 / 11.944 | 11.529 / 11.941 |
| ThingDB | 10,000 | 128 | even | 11.838 / 13.178 | 11.672 / 12.152 |

Reproduce with:

```bash
cargo run --release -p thingd --no-default-features --features persistent,vectors \
  --example vector_search_profile
```

This single-host matrix is qualification evidence, not a portable throughput
claim. The 10,000-candidate ThingDB cases take substantially longer because
first-query samples reopen the persistent engine.

### Persistent event-page growth profile

On the same host and date, `event_page_profile` measured both persistent
backends at 1,000, 10,000, and 100,000 events with a fixed 50-event page. Each
first and continuation page had 30 samples; checks required newest-first order,
older continuation sequences, a full page, and `hasMore=true`. Times below are
per-page p50/p95 in milliseconds.

| Backend | History | Page | p50 | p95 |
| --- | ---: | --- | ---: | ---: |
| RocksDB | 1,000 | first | 0.097 | 0.119 |
| RocksDB | 1,000 | continuation | 0.062 | 0.085 |
| RocksDB | 10,000 | first | 0.103 | 0.134 |
| RocksDB | 10,000 | continuation | 0.063 | 0.064 |
| RocksDB | 100,000 | first | 0.099 | 0.128 |
| RocksDB | 100,000 | continuation | 0.064 | 0.065 |
| ThingDB | 1,000 | first | 0.056 | 0.063 |
| ThingDB | 1,000 | continuation | 0.049 | 0.050 |
| ThingDB | 10,000 | first | 0.050 | 0.056 |
| ThingDB | 10,000 | continuation | 0.039 | 0.040 |
| ThingDB | 100,000 | first | 0.061 | 0.076 |
| ThingDB | 100,000 | continuation | 0.041 | 0.041 |

The output's `estimated_sequence_probes=51` and `scan_budget=3200` are labeled
algorithmic estimates, not runtime counters. Reproduce with:

```bash
cargo run --release -p thingd --no-default-features --features persistent \
  --example event_page_profile
```

The measured first page remains roughly flat across these synthetic histories,
and continuation pages remain bounded at this page size on this host. The run
does not exercise concurrent appends, large event payloads, retention gaps, or
remote sidecar/network latency.

The earlier structured run indicates that ThingDB's strongest current areas include point reads,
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

## Persistent equality-filter profile

On 2026-12-21, the release `list_filter_profile` ran the full 32-case matrix on
an Apple-Silicon macOS host: RocksDB and ThingDB, 10,000/100,000 objects, 1% or
50% selectivity, indexed or unindexed equality field, and offsets 0/50. Every
case returned the expected 50 object IDs. Each case measured 30 samples after
index-cache invalidation and 30 warm samples. Times below are p50/p95 in
milliseconds. “Post-invalidation” includes rebuilding the process-local lazy
index cache where applicable; it is not an OS cold-cache measurement. The
`estimated work` column is a fixture/algorithm estimate, not a runtime counter.

| Backend | Records | Field | Offset | Post-invalidation p50/p95 | Warm p50/p95 | Estimated work post-invalidation/warm |
| --- | ---: | --- | ---: | ---: | ---: | ---: |
| RocksDB | 10,000 | selective indexed | 0 | 14.745 / 15.057 | 0.195 / 0.218 | 10,100 / 100 |
| RocksDB | 10,000 | selective indexed | 50 | 14.806 / 15.289 | 0.204 / 0.231 | 10,100 / 100 |
| RocksDB | 10,000 | selective unindexed | 0 | 8.074 / 8.269 | 8.033 / 8.298 | 4,901 / 4,901 |
| RocksDB | 10,000 | selective unindexed | 50 | 14.134 / 14.330 | 14.122 / 14.490 | 9,901 / 9,901 |
| RocksDB | 10,000 | broad indexed | 0 | 16.974 / 17.416 | 2.405 / 2.580 | 10,099 / 99 |
| RocksDB | 10,000 | broad indexed | 50 | 17.099 / 17.574 | 2.571 / 2.690 | 10,199 / 199 |
| RocksDB | 10,000 | broad unindexed | 0 | 2.231 / 2.379 | 2.191 / 2.319 | 99 / 99 |
| RocksDB | 10,000 | broad unindexed | 50 | 2.337 / 2.457 | 2.318 / 2.474 | 199 / 199 |
| RocksDB | 100,000 | selective indexed | 0 | 149.323 / 153.019 | 2.146 / 2.472 | 101,000 / 1,000 |
| RocksDB | 100,000 | selective indexed | 50 | 149.948 / 152.377 | 2.366 / 3.153 | 101,000 / 1,000 |
| RocksDB | 100,000 | selective unindexed | 0 | 28.599 / 31.085 | 28.231 / 28.815 | 4,901 / 4,901 |
| RocksDB | 100,000 | selective unindexed | 50 | 34.045 / 34.749 | 34.069 / 35.019 | 9,901 / 9,901 |
| RocksDB | 100,000 | broad indexed | 0 | 170.444 / 171.867 | 24.630 / 25.403 | 100,099 / 99 |
| RocksDB | 100,000 | broad indexed | 50 | 170.416 / 173.761 | 24.792 / 32.954 | 100,199 / 199 |
| RocksDB | 100,000 | broad unindexed | 0 | 22.362 / 23.090 | 22.320 / 23.180 | 99 / 99 |
| RocksDB | 100,000 | broad unindexed | 50 | 22.532 / 23.613 | 22.355 / 23.155 | 199 / 199 |
| ThingDB | 10,000 | selective indexed | 0 | 21.121 / 21.794 | 0.160 / 0.173 | 10,100 / 100 |
| ThingDB | 10,000 | selective indexed | 50 | 21.275 / 22.986 | 0.163 / 0.180 | 10,100 / 100 |
| ThingDB | 10,000 | selective unindexed | 0 | 14.286 / 14.725 | 14.297 / 15.103 | 4,901 / 4,901 |
| ThingDB | 10,000 | selective unindexed | 50 | 20.487 / 21.053 | 20.410 / 20.858 | 9,901 / 9,901 |
| ThingDB | 10,000 | broad indexed | 0 | 30.132 / 31.346 | 8.617 / 8.881 | 10,099 / 99 |
| ThingDB | 10,000 | broad indexed | 50 | 30.043 / 30.859 | 8.773 / 9.085 | 10,199 / 199 |
| ThingDB | 10,000 | broad unindexed | 0 | 8.382 / 8.802 | 8.422 / 8.748 | 99 / 99 |
| ThingDB | 10,000 | broad unindexed | 50 | 8.535 / 8.746 | 8.440 / 8.816 | 199 / 199 |
| ThingDB | 100,000 | selective indexed | 0 | 222.371 / 233.125 | 2.056 / 2.556 | 101,000 / 1,000 |
| ThingDB | 100,000 | selective indexed | 50 | 225.058 / 239.507 | 1.959 / 2.337 | 101,000 / 1,000 |
| ThingDB | 100,000 | selective unindexed | 0 | 100.155 / 101.471 | 100.453 / 102.260 | 4,901 / 4,901 |
| ThingDB | 100,000 | selective unindexed | 50 | 106.599 / 108.347 | 106.922 / 111.947 | 9,901 / 9,901 |
| ThingDB | 100,000 | broad indexed | 0 | 331.588 / 381.174 | 104.001 / 105.271 | 100,099 / 99 |
| ThingDB | 100,000 | broad indexed | 50 | 331.718 / 335.066 | 103.903 / 105.084 | 100,199 / 199 |
| ThingDB | 100,000 | broad unindexed | 0 | 101.243 / 102.009 | 101.259 / 103.180 | 99 / 99 |
| ThingDB | 100,000 | broad unindexed | 50 | 101.292 / 102.596 | 100.818 / 102.724 | 199 / 199 |

The declared selective index stays fast after its lazy cache is rebuilt, while
the unindexed selective predicate checks more rows and gets slower with offset.
At 50% selectivity, indexed fields fall back to scans; rebuilding that cache
adds cost without improving the result. The lazy postings cache is
process-local and rebuilt after mutations to the indexed collection or index
definitions and on first use after reopen. Writes to unrelated collections and
event-only batches preserve the cache. This is local directional evidence, not
a performance guarantee. Run:

```bash
cargo run --release -p thingd --no-default-features --features persistent \
  --example list_filter_profile
```

Set `THINGD_PROFILE_UNRELATED_WRITE=1` to measure a mixed workload that writes
to another collection before each query. The cache is primed before sampling.
On the same host, the 100,000-object selective indexed first page had p95 of
3.29 ms on RocksDB and 2.83 ms on ThingDB across 30 samples. The ordinary
profile still measures invalidation from writes to the indexed collection.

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
