# PostgreSQL Shadow Mode

PostgreSQL is the only shadow provider currently implemented. The engine and
SDK define a provider extension point for adding other databases. See the
[Shadow Provider Guide](./shadow-provider-guide.md) for the adapter contract
and conformance requirements.

Shadow Mode keeps Thingd's local RocksDB or ThingDB database as the active
store and asynchronously copies a recoverable physical checkpoint plus later
committed storage changes to PostgreSQL. PostgreSQL is a recovery shadow; it is
not a second read/write database and it does not make each local write wait for
PostgreSQL.

This mode is useful when an application wants Thingd's local storage and agent
features while keeping an off-host copy for operator-initiated recovery. It
does not provide zero data loss: the unsynchronized tail after the reported
cursor can be lost if local files fail while PostgreSQL is behind. If
PostgreSQL is unavailable, Thingd continues serving local reads and writes and
reports the last cursor it knows PostgreSQL committed.

## Enable the sidecar

Set the PostgreSQL URL through a secret manager or environment injection. Use a
dedicated database or schema and a least-privilege account for the Thingd
shadow tables.

```bash
export THINGD_SHADOW_POSTGRES_URL='postgresql://thingd_shadow:...@db.example/thingd?sslmode=verify-full'
export THINGD_SHADOW_INSTANCE_ID='orders-prod-a'
export THINGD_SHADOW_POLL_INTERVAL_MS=200
export THINGD_SHADOW_MAX_BACKLOG_BYTES=67108864
thingd-server
```

The instance ID prefix must be stable for this Thingd deployment. The sidecar
adds a stable path-derived suffix so each local or tenant database has a
separate PostgreSQL identity. Read the effective `shadow.instanceId` from
authenticated `GET /v1/diagnostics` and retain it for restore. The worker
creates versioned `thingd_shadow_*` tables. PostgreSQL must be reachable from
the Thingd process. Backlog pressure does not stop local writes; when the
bounded change journal reaches its configured limit (64 MiB by default), the
worker builds and uploads a new checkpoint generation and reports its committed
cursor. The same limit also bounds the change history retained in the active
PostgreSQL generation. Thingd periodically checkpoints and removes older
generation rows in bounded batches.
The worker reuses a bounded PostgreSQL connection pool and backs off transient
connection failures up to 30 seconds while local writes continue.

Thingd holds a PostgreSQL advisory lock for each active writer identity, so a
second Thingd worker using the same effective instance ID cannot synchronize
concurrently. Stop the old worker before starting a replacement. This lock is
session scoped: stopping the old worker closes the lock, after which an
operator can start a replacement with the same ID and shadow data. Thingd does
not automatically fail over or select a replacement. This lock is not tenant
isolation: use separate PostgreSQL databases or schemas and roles
when tenants must not read or modify one another's shadow data. For remote
PostgreSQL, use TLS with certificate and hostname verification (for example,
`sslmode=verify-full`) and grant the role only the required shadow table access.
Do not log or print the connection string; Thingd redacts it from server
configuration debug output.

## Enable the Node SDK

Install `@thingd/native` alongside `@thingd/sdk`. Pass the connection string
only from runtime secret configuration; do not commit it to application
source.

```js
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open({
  driver: "native",
  path: "./thingd-data",
  shadow: {
    provider: "postgres",
    connectionString: process.env.THINGD_SHADOW_POSTGRES_URL,
    instanceId: "orders-prod-a",
    pollIntervalMs: 200,
    maxBacklogBytes: 64 * 1024 * 1024,
  },
});

console.log(await db.shadowStatus()); // retain instanceId for restore
```

`shadowStatus()` returns the worker state (`starting`, `syncing`, `ready`,
`degraded`, `rebuild_required`, or `failed`), the last provider committed
cursor, an `unsyncedTailAtRisk` flag, and a sanitized error. The sidecar's authenticated
`GET /v1/diagnostics` response includes the same `shadow` status.

## Restore to a new local path

Restore is operator initiated and refuses to overwrite an existing path. Use
the same backend as the shadowed database. For encrypted databases, provide
the original Thingd encryption key through `THINGD_ENCRYPTION_KEY`.

```bash
export THINGD_SHADOW_POSTGRES_URL='postgresql://thingd_shadow:...@db.example/thingd?sslmode=verify-full'
export THINGD_SHADOW_INSTANCE_ID='orders-prod-a'
thingd db restore-shadow --instance '<instanceId-from-diagnostics>' --destination ./thingd-data-restored --backend rocksdb
```

The command restores the active generation, verifies the checkpoint manifest
count and every file's size and checksum, replays the committed journal, and
opens the result with Thingd before returning success. Its result includes the restored cursor and
`unsyncedTailAtRisk: true`; the unavailable local tail may not be present.
`ThingD.restoreShadow(options)` returns the same warning in the SDK. Point the
application at the new path only after you review the result. Keep the original
local directory until the recovered instance has been checked.

Restore is assembled in a unique sibling staging directory and published only
after Thingd opens it successfully. The PostgreSQL read uses one repeatable-read
snapshot so a concurrent checkpoint promotion cannot remove files while restore
is reading them. Keep the destination path reserved for this operation; if
publication fails, Thingd leaves an existing destination untouched.

## Recovery limits

- The cursor advances only after PostgreSQL commits the corresponding batch.
- A `ready` status means PostgreSQL is caught up through that cursor; writes
  made after it may still be pending.
- `degraded` means the local application continues but the remote shadow is
  unavailable or synchronization failed. Monitor the cursor and alert on
  sustained lag.
- `rebuild_required` indicates the local bounded journal reached its capacity
  or needs a new checkpoint. During this interval, writes remain available;
  the unsynchronized tail is at risk until a new generation is committed.
- `unsyncedTailAtRisk` is raised as soon as the durable local journal marks a
  checkpoint rebuild as required, even if the worker has not yet published its
  next status update.
- Direct PostgreSQL edits are not applied back to Thingd. Use Thingd's Sync
  interfaces for application-level data changes.
- Search indexes are derived from the recovered primary data and are rebuilt
  when the local database opens.
- Durable application state includes objects, events, queue jobs and leases,
  links, schema and migration metadata, index definitions, scheduler metadata,
  and enabled vector records. Scheduler handler functions live in application
  memory, so the application must register handlers again after restore before
  scheduled work can run.

Shadow Mode is not synchronous replication or automatic failover. Select a
poll interval and alerting policy that match the application's recovery point
objective, and perform restore drills before relying on it for production
recovery.
