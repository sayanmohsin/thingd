# REST API Reference

thingd exposes a REST API on port 8757 (default) under the `/v1` prefix. All requests and responses use JSON.

**Base URL:** `http://localhost:8757/v1`

**Authentication:** `Authorization: Bearer <token>` is required unless
`auth.allow_unauthenticated` is explicitly enabled. Single-tenant servers
require a valid configured token when authentication is enabled.

Setting `rest.enabled` to false disables the `/v1` routes. MCP and
`/healthz` remain available according to their own authentication policies.
Clearing the default database requires the additional
`X-Thingd-Admin-Token` credential described in [Security](../security.md).

**CORS:** Configurable via `hardening.cors_allowed_origins`. Default: `http://localhost:8757`.

**Rate Limiting:** Per-IP token bucket via `hardening.rate_limit_enabled` (default: enabled, 300 rpm).

**Error Mode:** In production mode (`server.production_mode: true`), internal error details are sanitized. See [Error Codes](#error-codes).

---

## Response Format

**Success:**
```json
{ "data": <result> }
```

**Error:**
```json
{
  "error": {
    "type": "error_code",
    "title": "Error Title",
    "status": 400,
    "detail": "Human-readable description"
  }
}
```

(Internal error details are sanitized in production mode — `detail` is empty for 500 errors.)

---

## Health

### `GET /ready`

Readiness for the primary store. This endpoint returns `503` with
`Retry-After: 1` while search rebuild or primary journal compaction is in progress.
Mutation requests are also rejected with the same response until startup
maintenance returns to `idle`; reads use the bounded fallback search where
necessary. Normal asynchronous search lag after startup does not make this
endpoint fail while the primary store is healthy.

When the journal reaches `journalLimitBytes`, the first maintenance or
mutation status check transitions an otherwise idle durable store into bounded
primary compaction. The request returns `503` while that work runs; clients
should retry after the advertised interval rather than treating an idle status
with a capped journal as a permanent pause.

```json
{
  "data": {
    "status": "ready",
    "maintenance": {
      "state": "rebuilding_search",
      "phase": "search",
      "generation": 2,
      "processed": 128,
      "total": 1000,
      "journalBytes": 1048576,
      "journalCount": 1,
      "journalLimitBytes": 33554432,
      "retryCount": 0,
      "error": null
    },
    "degradedSearch": true,
    "search": {
      "state": "rebuilding",
      "processed": 128,
      "total": 1000,
      "error": null
    }
  }
}
```

### `GET /v1/health`

Basic health check.

```bash
curl http://localhost:8757/v1/health
```

```json
{
  "data": {
    "status": "ok"
  }
}
```

> **Note:** Use `GET /v1/counts/objects`, `GET /v1/counts/events`, and `GET /v1/counts/links` for aggregate counts.

### `GET /v1/diagnostics`

Returns bounded storage counts for objects, events, links, queues, active jobs,
and dead-letter jobs without returning stored records. It also reports
`storage.journalBytes`, `storage.journalCount`, and the `maintenance` state.
When PostgreSQL Shadow Mode is configured, `shadow` reports the effective
instance ID, worker state, last PostgreSQL committed cursor, whether the
unsynchronized tail is at risk, and a sanitized error. It is `null` when the
feature is disabled.
Maintenance also reports `phase`, `generation`, `processed`, `total`,
`retryCount`, and the last `error`. Asynchronous search telemetry includes
`searchQueueDepth`, `searchQueueCapacity`, `searchMutationsQueued`,
`searchMutationsCoalesced`, `searchMutationsCommitted`,
`searchLastCommitUnixMs`, `searchLastCommitDurationMs`, `searchLastError`,
`searchRetryCount`, and `searchStale`. The state is `idle`,
`rebuilding_search`, `compacting`, `degraded`, or `failed`. Readiness is
strict during startup recovery: it returns `503` until primary recovery and
required search rebuild work are complete, but ordinary asynchronous search
lag does not make it fail. Clients must treat mutation `503` responses as
retryable and honor `Retry-After: 1`.

### `POST /admin/retention`

Previews or explicitly removes events older than `beforeUnixMs` and completed
or dead queue jobs. Use `dryRun: true` to preview. Deletion requires both
`dryRun: false` and `confirm: true`. Protected streams are never removed.
Replication-stream pruning additionally requires `includeReplication: true` and
an active checkpoint; otherwise those records are reported as skipped.
`compact: true` requests post-deletion storage compaction.

## Schema validation

### `POST /v1/schema/validate`

Parse and validate an optional `schema.thingd` source document. This endpoint
does not modify stored data or apply migrations. The Node REST implementation
returns a generic validation error; use `thingd schema check` locally for
detailed diagnostics.

```bash
curl -X POST http://localhost:8757/v1/schema/validate \
  -H 'content-type: application/json' \
  -d '{"source":"version 1\ncollection users {\n  id: string @id\n}\n"}'
```

The response contains the parsed canonical schema and a stable SHA-256 hash:

```json
{
  "data": {
    "schema": { "version": 1, "collections": [], "links": [] },
    "hash": "sha256:..."
  }
}
```

### `GET /v1/schema/current`

Return the last applied canonical schema metadata, or `null` when no migration
has been applied.

### `PUT /v1/schema/current`

Persist canonical schema metadata after an explicitly approved migration. The
request body is `{ "schemaJson": "...", "hash": "sha256:...", "updatedAt": "..." }`.
This endpoint does not create indexes or record a migration by itself.

### `GET /v1/migrations`

Return durable migration records in application order. Records include the
migration identifier, schema hash, and application timestamp.

### `POST /v1/migrations`

Record an explicitly approved migration. The request body is
`{ "id": "...", "hash": "sha256:...", "appliedAt": "..." }`.

---

## Counts

### `GET /v1/counts/objects`

```bash
curl http://localhost:8757/v1/counts/objects
```

```json
{ "data": { "count": 12 } }
```

### `GET /v1/counts/objects/{collection}`

Returns the object count for one collection.

```bash
curl http://localhost:8757/v1/counts/objects/users
```

```json
{ "data": { "count": 8 } }
```

### `GET /v1/counts/events`

```bash
curl http://localhost:8757/v1/counts/events
```

```json
{ "data": { "count": 5 } }
```

### `GET /v1/counts/links`

```bash
curl http://localhost:8757/v1/counts/links
```

```json
{ "data": { "count": 3 } }
```

## Replication

Thingd instances can synchronize one authoritative source to one replica using
the provider-neutral replication endpoints. See [Replication](replication.md)
for the change envelope and cursor rules.

| Method | Endpoint | Purpose |
|---|---|---|
| `GET` | `/v1/replication/events?after=<cursor>&limit=<n>` | Read source changes |
| `POST` | `/v1/replication/apply` | Apply a batch on a replica |
| `GET` | `/v1/replication/status` | Read source/replica status |
| `GET` | `/v1/replication/conflicts` | Inspect quarantined conflicts |
| `GET` | `/v1/replication/snapshot` | Create a bootstrap snapshot |
| `POST` | `/v1/replication/snapshot` | Apply a bootstrap snapshot on a replica |
| `GET` | `/v1/snapshot` | Stream a logical JSONL snapshot |
| `POST` | `/v1/snapshot` | Import a logical JSONL snapshot |
| `POST` | `/v1/internal/backup/{run_id}` | Create an authenticated tenant's physical checkpoint |

The physical checkpoint endpoint is disabled unless `THINGD_BACKUP_ROOT` and
`THINGD_BACKUP_TOKEN` are configured. It requires normal runtime authentication
and the separate `X-Thingd-Backup-Token` internal credential. The tenant is
derived from authenticated tenant claims; callers cannot provide a database
path. The server chooses the destination below the fixed backup root and accepts
only a UUID run ID. This endpoint is for trusted backup coordinators, not
customer-facing application use. Backends without a physical checkpoint
implementation reject the request.

---

## Logical snapshots

`GET /v1/snapshot` returns `application/x-ndjson` with a `thingd.snapshot`
`2.1.0` header, followed by `object`, `event`, `link`, and `queue` records.
The server emits records in bounded pages and does not construct one large JSON
document in memory. The importer remains compatible with `2.0.0` snapshots,
which do not contain graph links.

```bash
curl http://localhost:8757/v1/snapshot -o snapshot.thingd.jsonl
curl -X POST http://localhost:8757/v1/snapshot \
  -H "Content-Type: application/x-ndjson" \
  --data-binary @snapshot.thingd.jsonl
```

`POST /v1/snapshot` processes one record at a time. Objects are upserted by
collection and ID, events use their idempotency keys, links preserve their
stable IDs and graph metadata, and queue records retain their stored status,
retry counters, timestamps, and stable IDs. Reimporting an identical link is
safe; a conflicting record with the same link ID is rejected. A failed import
may be retried safely for records already accepted.
Imports are limited by `hardening.max_snapshot_import_bytes` (default 1 GiB)
and `hardening.max_snapshot_import_records` (default 1,000,000). A limit error
can occur after earlier records have been applied; imports are not transactional.

Snapshots are logical exports, not filesystem-format conversion. To move an
embedded store to a standalone server, run the CLI snapshot create against the
embedded path and restore it against the standalone HTTP URL. The source store
is never modified.

## Metadata

### `GET /v1/collections`

List all collection names that have at least one object.

```bash
curl http://localhost:8757/v1/collections
```

```json
{ "data": ["users", "posts"] }
```

### `GET /v1/streams`

List all stream names that have at least one event.

```bash
curl http://localhost:8757/v1/streams
```

```json
{ "data": ["audit", "users:alice"] }
```

### `GET /v1/queues`

List all queue names that have at least one job.

```bash
curl http://localhost:8757/v1/queues
```

```json
{ "data": ["email-queue", "sync-queue"] }
```

### `GET /v1/indexes`

List all custom functional indexes. Returns `[collection, field]` pairs.

```bash
curl http://localhost:8757/v1/indexes
```

```json
{ "data": [["users", "email"], ["orders", "status"]] }
```

### `POST /v1/indexes`

Create a functional index on a JSON body field for a collection. Set `unique`
to `true` to reject duplicate non-null values on future writes and to validate
existing data during creation. Idempotent.

```bash
curl -X POST http://localhost:8757/v1/indexes \
  -H "Content-Type: application/json" \
  -d '{"collection": "users", "field": "email", "unique": true}'
```

```json
{ "created": true }
```

### `DELETE /v1/indexes`

Delete an index definition. This does not delete objects or alter their data.

```bash
curl -X DELETE http://localhost:8757/v1/indexes \
  -H "Content-Type: application/json" \
  -d '{"collection": "users", "field": "email"}'
```

```json
{ "deleted": true }
```

### `GET /v1/collections/schema`

Reflect the schema of all collections that have objects. Returns the inferred
field names, types, and sample values for each collection.

```bash
curl http://localhost:8757/v1/collections/schema
```

```json
{
  "data": [
    {
      "name": "orders",
      "objectCount": 150,
      "fields": [
        { "name": "id", "type": "string", "nullable": false, "sampleValues": ["ord-001", "ord-002"] },
        { "name": "product", "type": "string", "nullable": false, "sampleValues": ["Widget", "Gadget"] },
        { "name": "revenue", "type": "number", "nullable": false, "sampleValues": [29.99, 49.99] },
        { "name": "region", "type": "string", "nullable": true, "sampleValues": ["North", "South"] },
        { "name": "date", "type": "date", "nullable": false, "sampleValues": ["2026-06-01T00:00:00Z"] }
      ]
    }
  ]
}
```

### `GET /v1/collections/{name}/schema`

Reflect the schema of a single collection.

```bash
curl http://localhost:8757/v1/collections/orders/schema
```

Returns the same format as the list endpoint but scoped to one collection.
Returns 404 if the collection has no objects.

---

## Objects

### `GET /v1/objects` — List objects

**Query parameters:**

| Param | Required | Description |
|-------|----------|-------------|
| `collection` | yes | Collection name |
| `limit` | no | Max objects to return |
| `offset` | no | Skip N objects (default: 0) |
| `filter.key` | no | Filter by key=value in object body |
| `sortBy` | no | Sort field: `id`, `created_at`, `updated_at`, `version` |
| `sortDir` | no | `asc` (default) or `desc` |

```bash
curl "http://localhost:8757/v1/objects?collection=users&limit=2&sortBy=created_at&sortDir=desc"
```

```json
{
  "data": [
    {
      "id": "user-002",
      "collection": "users",
      "body": { "name": "Bob" },
      "version": 1,
      "createdAt": "2026-06-21T04:54:50.475Z",
      "updatedAt": "2026-06-21T04:54:50.475Z"
    },
    {
      "id": "user-001",
      "collection": "users",
      "body": { "name": "Alice" },
      "version": 1,
      "createdAt": "2026-06-21T04:54:49.475Z",
      "updatedAt": "2026-06-21T04:54:49.475Z"
    }
  ]
}
```

**Filter example:** `?filter.role=admin&filter.status=active`

### `PUT /v1/objects/:collection/:id` — Upsert object

```bash
curl -X PUT http://localhost:8757/v1/objects/users/user-001 \
  -H "Content-Type: application/json" \
  -d '{"name": "Alice Chen", "email": "alice@example.com", "role": "admin"}'
```

```json
{
  "data": {
    "id": "user-001",
    "collection": "users",
    "version": 2,
    "createdAt": "2026-06-21T04:54:49.475Z",
    "updatedAt": "2026-06-21T04:55:01.014Z"
  }
}
```

**Optimistic locking (CAS):** Set the `If-Match` header to the expected
non-negative integer version (`0` means the object must not exist):

```bash
curl -X PUT http://localhost:8757/v1/objects/users/user-001 \
  -H "Content-Type: application/json" \
  -H "If-Match: 1" \
  -d '{"name": "Alice Chen", "role": "admin"}'
```

If the current version does not match, the write returns `409 Conflict` with
error type `"conflict"`. A malformed `If-Match` value returns `400 Bad Request`
with error type `"bad_request"`; it is never ignored to perform an
unconditional write. Omitting `If-Match` retains the unconditional upsert
behavior for compatibility.

The active storage adapter must implement atomic conditional writes. An adapter
that does not support them returns a storage error instead of silently
performing an unconditional write.

### `GET /v1/objects/:collection/:id` — Get single object

```bash
curl http://localhost:8757/v1/objects/users/user-001
```

```json
{
  "data": {
    "id": "user-001",
    "collection": "users",
    "body": { "name": "Alice Chen", "email": "alice@example.com", "role": "admin" },
    "version": 2,
    "createdAt": "2026-06-21T04:54:49.475Z",
    "updatedAt": "2026-06-21T04:55:01.014Z"
  }
}
```

Returns 404 if not found.

### `DELETE /v1/objects/:collection/:id` — Delete object

```bash
curl -X DELETE http://localhost:8757/v1/objects/users/user-001
```

```json
{ "data": { "deleted": true } }
```

Returns `deleted: true` even if the object didn't exist (idempotent).

### `POST /v1/transactions/atomic` — Conditional mutations and events

Commit object writes, deletions and application events in one storage transaction.
Each write requires `expectedVersion` and zero means create only. Deletions require
the current positive version. A conflict leaves the entire transaction unchanged.
The combined item limit is 1,000. Duplicate object keys, reserved collections,
protected streams and reused event idempotency keys are rejected.

```json
{
  "writes": [{"collection":"orders","id":"o1","body":{"total":42},"expectedVersion":0}],
  "events": [{"stream":"orders","type":"order.created","body":{"orderId":"o1"},"idempotencyKey":"create-o1"}]
}
```

An optional `deletes` array contains `{"key":{"collection":"orders","id":"o1"},"expectedVersion":1}`.
The response `data` contains `objects` (engine records with `key`, serialized
`body`, version and timestamps), `deleted` (keys), and `events` (engine records
with `stream`, `eventType`, serialized `body`, sequence and timestamps).
The source replication feed is committed in the same transaction. A lost response
leaves the outcome unknown. Use a create-only receipt object in the transaction
and read it before retrying. External side effects require their own deduplication.

### `PUT /v1/objects/batch` — Batch upsert

**Query parameters:**

- `collection` (required)
- `bodyOnly=true` (optional) — use the `id` only as the object key and omit it
  from the stored body. The default is `false` for compatibility.

**Body:** array of objects or `{ "objects": [...] }`

```bash
curl -X PUT "http://localhost:8757/v1/objects/batch?collection=users" \
  -H "Content-Type: application/json" \
  -d '[
    {"id": "user-010", "name": "Zoe"},
    {"id": "user-011", "name": "Wang"}
  ]'
```

```json
{
  "data": [
    { "id": "user-010", "name": "Zoe", "collection": "users", "version": 1, "..." : "..." },
    { "id": "user-011", "name": "Wang", "collection": "users", "version": 1, "..." : "..." }
  ]
}
```

Use `bodyOnly=true` for logical imports where the public object ID must not be
duplicated inside the object body:

```bash
curl -X PUT "http://localhost:8757/v1/objects/batch?collection=users&bodyOnly=true" \
  -H "Content-Type: application/json" \
  -d '[{"id":"user-010","name":"Zoe"}]'
```

### `DELETE /v1/objects/batch` — Batch delete

**Query parameter:** `collection` (required)

**Body:** array of IDs or `{ "ids": [...] }`

```bash
curl -X DELETE "http://localhost:8757/v1/objects/batch?collection=users" \
  -H "Content-Type: application/json" \
  -d '["user-010", "user-011"]'
```

```json
{ "data": { "deleted": 2 } }
```

### `POST /v1/objects/batch` — Batch read

**Query parameter:** `collection` (required)

**Body:** array of IDs or `{ "ids": [...] }`

```bash
curl -X POST "http://localhost:8757/v1/objects/batch?collection=users" \
  -H "Content-Type: application/json" \
  -d '["user-010", "user-011", "user-999"]'
```

```json
{
  "data": [
    { "id": "user-010", "collection": "users", "body": { "..." : "..." } },
    { "id": "user-011", "collection": "users", "body": { "..." : "..." } },
    null
  ]
}
```

Missing IDs return `null` entries, preserving input order and duplicate IDs.
An empty batch returns an empty array. At most 1,000 IDs are accepted.

The SDK's `getBatch()` uses POST because standard `fetch()` implementations
reject GET requests with a body. Both the Rust sidecar and TypeScript REST
adapter retain `GET /v1/objects/batch` with the same body and response as a
legacy alias. SDK batch reads require a server version that supports the POST
route; upgrade older servers before using this method.

---

## Search

### `POST /v1/search` — Full-text search

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `query` | yes | Full-text query; see the [search reference](search.md) for Tantivy syntax and fallback behavior |
| `collections` | no | Limit to these collection/stream names |
| `limit` | no | Max results |
| `filter` | no | Metadata key-value pairs to match |

```bash
curl -X POST http://localhost:8757/v1/search \
  -H "Content-Type: application/json" \
  -d '{"query": "alice", "limit": 5}'
```

```json
{
  "data": [
    {
      "kind": "object",
      "id": "user-001",
      "collection": "users",
      "score": 0.21,
      "value": {
        "id": "user-001",
        "name": "Alice Chen",
        "collection": "users",
        "version": 2
      }
    }
  ]
}
```

Persistent Tantivy search returns BM25 relevance scores in descending order.
Collection and metadata filters are applied before the result limit; filtered
queries evaluate every matching Tantivy document and may take longer for broad
queries. When search falls back to a primary-store scan, matching and scores use
the simpler fallback behavior described in the [search reference](search.md).

---

### `POST /v1/search/vector` — Vector similarity search

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `collection` | yes | Collection name |
| `vector` | yes | Query vector as array of floats |
| `topK` | no | Max results |
| `filter` | no | Metadata key-value pairs to match on the object body |

```bash
curl -X POST http://localhost:8757/v1/search/vector \
  -H "Content-Type: application/json" \
  -d '{"collection": "docs", "vector": [0.1, 0.2, 0.3]}'
```

```json
{
  "data": [
    {
      "id": "doc-001",
      "score": 0.95,
      "value": { "id": "doc-001", "collection": "docs", "body": {"text":"hello"}, "version": 1, "createdAt": "...", "updatedAt": "..." }
    }
  ]
}
```

Results are sorted by cosine similarity (descending). Collections without vectors return empty results.

---

## Events

### `GET /v1/changes/subscribe` — Follow retained changes

Supply `collection`, `stream`, or both as query parameters. Capture must
be enabled on the database. The SSE response contains `snapshotStart`,
`snapshot`, `checkpoint`, `changes`, and `reset` frames. A new collection
subscription starts with a consistent snapshot. A stream-only subscription
starts at the current head. To resume, send the last processed cursor as
`Last-Event-ID: <generation>:<position>`. Expired cursors return HTTP 409
before streaming, or a `reset` frame if they expire during streaming.
See the [subscription guide](../guides/change-subscriptions.md) for payloads,
configuration and recovery.

### `GET /v1/events/subscribe` — Follow a stream

The `stream` query parameter identifies the event stream. The response uses
server-sent events with event type `event` and a sequence-number event ID.
Events are read from the stored stream in sequence order. `fromSequence` is
an exclusive starting sequence and defaults to zero. On reconnect, a valid
`Last-Event-ID` header takes precedence. An invalid cursor is rejected.

Notifications wake readers after REST and MCP event appends and atomic writes.
The stream also checks storage on its heartbeat, so changes made through other
paths may be delayed. The server sends heartbeat comments every 15 seconds.
The stream does not report gaps caused by retention. Clients must reconcile
their state separately when old events may have been removed.

The browser client exposes `client.events.subscribe(stream, options)` as an
async iterable. The SDK exports `subscribeHttpEvents(base, stream, options,
headers)` for the HTTP sidecar. Supply a base URL ending in `/v1`. Both accept
an abort signal and an exclusive `fromSequence`. These iterators do not
automatically reconnect or checkpoint events. Save the last successfully
processed sequence and use it to reconnect. Authentication belongs in request
headers, never in the URL.

### `POST /v1/events/:stream` — Append event

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `type` | yes | Event type (e.g. `"user.created"`) |
| `body` | no | Arbitrary JSON payload |
| `text` | no | Free-text content |

```bash
curl -X POST http://localhost:8757/v1/events/audit \
  -H "Content-Type: application/json" \
  -d '{"type": "user.login", "text": "User logged in from 192.168.1.1"}'
```

```json
{
  "data": {
    "id": "26",
    "type": "user.login",
    "text": "User logged in from 192.168.1.1",
    "stream": "audit",
    "sequence": 26,
    "createdAt": "2026-06-21T04:54:50.475Z"
  }
}
```

### `GET /v1/events` — List events

**Query parameters:**

| Param | Description |
|-------|-------------|
| `stream` | Filter by stream name (optional — omit to list all) |
| `fromSequence` | Only return events with sequence > this value |
| `limit` | Max events to return |

```bash
curl "http://localhost:8757/v1/events?stream=audit&limit=10"
```

```json
{
  "data": [
    { "id": "24", "type": "user.login", "stream": "audit", "sequence": 24, "..." : "..." },
    { "id": "25", "type": "user.logout", "stream": "audit", "sequence": 25, "..." : "..." }
  ]
}
```

### `GET /v1/events/page` — Page newest events

Read one bounded newest-first page from a single stream. The first request
captures a high-water sequence. Later appends are excluded from that traversal
and appear when a new traversal starts. The cursor is opaque and scoped to the
stream and optional `since` filter.

| Param | Description |
|-------|-------------|
| `stream` | Required stream name |
| `cursor` | Opaque continuation cursor from the previous page |
| `limit` | Maximum page size (default 100, maximum 1,000) |
| `since` | Optional ISO 8601 timestamp lower bound; keep unchanged while paging |

```bash
curl "http://localhost:8757/v1/events/page?stream=audit&limit=10"
```

The `data` object contains `events` in descending sequence order, `hasMore`,
and `nextCursor` when another page is available. Exact totals are not computed.
Persistent storage bounds sequence probes per request; if retention has left a
large gap, a page may contain no events while `hasMore` is true. Continue with
`nextCursor` until `hasMore` is false.

For the next page, pass the returned cursor unchanged and keep the same stream,
page size, and `since` filter:

```bash
curl "http://localhost:8757/v1/events/page?stream=audit&limit=10&cursor=<nextCursor>"
```

The response shape is `{ "data": { "events": [], "hasMore": true,
"nextCursor": "..." } }` while another page is available. Start a new
traversal without `cursor` to include events appended since the prior traversal
began.

---

## Queues

### `POST /v1/queues/:queue/push` — Push job

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `payload` | yes | Job payload (arbitrary JSON) |
| `idempotencyKey` | no | Prevents duplicate pushes |
| `maxAttempts` | no | Max attempts before dead-letter (default: 3) |
| `delayMs` | no | Delay before job becomes claimable |

`idempotencyKey` must contain 1–256 UTF-8 bytes when supplied. The key is
scoped to its queue; repeating it returns the original job and does not enqueue
a second job. `delayMs` is applied when the job is first created.

```bash
curl -X POST http://localhost:8757/v1/queues/email-queue/push \
  -H "Content-Type: application/json" \
  -d '{"payload": {"to": "alice@example.com", "subject": "Welcome"}}'
```

```json
{
  "data": {
    "id": "85a08f45-5deb-4021-a8da-72298cb999b7",
    "queue": "email-queue",
    "payload": { "to": "alice@example.com", "subject": "Welcome" },
    "status": "ready",
    "attempts": 0,
    "maxAttempts": 3,
    "createdAt": "2026-06-21T04:54:57.783Z",
    "availableAt": "2026-06-21T04:54:57.783Z"
  }
}
```

### `POST /v1/queues/:queue/claim` — Claim job

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `leaseMs` | no | Lease duration in ms (default: 30000) |

```bash
curl -X POST http://localhost:8757/v1/queues/email-queue/claim \
  -H "Content-Type: application/json" \
  -d '{}'
```

Returns the claimed job, or `null` if no jobs are available.
The claim includes a `leaseId` to use for lease-safe acknowledgement.

### `POST /v1/queues/:queue/claim-batch` — Claim jobs atomically

**Body:** `limit` is required (0–1000); `leaseMs` is optional and defaults to 30000.

```json
{ "limit": 64, "leaseMs": 30000 }
```

Returns up to `limit` leased jobs. The returned set is claimed in one atomic storage batch; fewer jobs may be returned when fewer are currently available.

### `POST /v1/queues/:queue/ack-batch` — Complete jobs atomically

**Body:** `jobIds` is a required array of at most 1000 unique IDs.

```json
{ "jobIds": ["job-1", "job-2"] }
```

Every ID must refer to a currently leased job. If any ID is missing or not leased, the entire batch fails without acknowledging any job. On success, returns the completed jobs in input order.

### `POST /v1/queues/:queue/ack` — Complete job

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `jobId` | yes | ID of the job to ack |
| `leaseId` | no | Current claim ID. An expired or replaced lease returns HTTP 409. |

Pass `leaseId` to prevent a stale worker from acknowledging a newer claim.
ID-only acknowledgement is supported for compatibility and does not fence stale
workers. Batch acknowledgement currently accepts only job IDs.

```bash
curl -X POST http://localhost:8757/v1/queues/email-queue/ack \
  -H "Content-Type: application/json" \
  -d '{"jobId": "85a08f45-5deb-4021-a8da-72298cb999b7"}'
```

```json
{ "data": { "id": "...", "queue": "email-queue", "status": "completed", "..." : "..." } }
```

Returns 400 with `not_found`, `not_leased`, or `terminal` error code on failure.

### `POST /v1/queues/:queue/nack` — Fail job

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `jobId` | yes | ID of the job to nack |
| `leaseId` | no | Current claim ID. An expired or replaced lease returns HTTP 409. |
| `delayMs` | no | Delay before retry |
| `error` | no | Error message |

```bash
curl -X POST http://localhost:8757/v1/queues/email-queue/nack \
  -H "Content-Type: application/json" \
  -d '{"jobId": "85a08f45-...", "error": "SMTP connection failed"}'
```

### `GET /v1/queues/:queue/jobs` — List active jobs

```bash
curl http://localhost:8757/v1/queues/email-queue/jobs
```

```json
{
  "data": [
    { "id": "...", "queue": "email-queue", "status": "ready", "..." : "..." }
  ]
}
```

### `GET /v1/queues/:queue/dead` — List dead-lettered jobs

```bash
curl http://localhost:8757/v1/queues/email-queue/dead
```

```json
{
  "data": [
    { "id": "...", "queue": "email-queue", "status": "dead", "lastError": "SMTP timeout", "..." : "..." }
  ]
}
```

---

## Links

### `POST /v1/links` — Create link

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `fromRef` | yes | Source reference (e.g. `"users/alice"`) |
| `linkType` | yes | Relationship type (e.g. `"authored"`) |
| `toRef` | yes | Target reference (e.g. `"memories/post-1"`) |
| `weight` | no | Ranking weight (0.0 to 1.0) |
| `metadataJson` | no | Metadata as JSON string |

```bash
curl -X POST http://localhost:8757/v1/links \
  -H "Content-Type: application/json" \
  -d '{"fromRef": "users/alice", "linkType": "authored", "toRef": "memories/post-1"}'
```

```json
{
  "data": {
    "id": "8d08a9c5-7ffa-44a9-8180-cf8dd179e61e",
    "fromRef": "users/alice",
    "linkType": "authored",
    "toRef": "memories/post-1",
    "weight": 1.0,
    "metadataJson": "{}",
    "createdAt": "2026-06-21T04:55:01.014Z"
  }
}
```

### `GET /v1/links/:id` — Get link by ID

```bash
curl http://localhost:8757/v1/links/8d08a9c5-7ffa-44a9-8180-cf8dd179e61e
```

### `GET /v1/links?reference=...` — Get neighbors

**Query parameters:**

| Param | Required | Description |
|-------|----------|-------------|
| `reference` | yes | Reference to find neighbors for |
| `direction` | no | `Outgoing`, `Incoming`, or `Both` (default) |
| `linkType` | no | Filter by link type |
| `limit` | no | Max results |

```bash
curl "http://localhost:8757/v1/links?reference=users/alice&direction=Outgoing"
```

```json
{
  "data": [
    { "id": "...", "fromRef": "users/alice", "linkType": "authored", "toRef": "memories/post-1", "..." : "..." }
  ]
}
```

### `DELETE /v1/links/:id` — Delete link

```bash
curl -X DELETE http://localhost:8757/v1/links/8d08a9c5-7ffa-44a9-8180-cf8dd179e61e
```

```json
{ "data": true }
```

---

## Aggregation

### `POST /v1/aggregate` — General aggregation

Run a count, sum, avg, min, or max aggregation over objects in a collection, with optional grouping.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `collection` | yes | Collection name |
| `function` | yes | `count`, `sum`, `avg`, `min`, `max` |
| `field` | no | Field to aggregate (required for sum/avg/min/max, ignored for count) |
| `groupBy` | no | Group results by this field |
| `filter` | no | Key-value pairs to filter objects before aggregation |

```bash
curl -X POST http://localhost:8757/v1/aggregate \
  -H "Content-Type: application/json" \
  -d '{"collection": "sales", "function": "sum", "field": "amount", "groupBy": "region"}'
```

```json
{
  "data": {
    "total": 45000,
    "groups": [
      { "key": "North", "value": 15000 },
      { "key": "South", "value": 12000 },
      { "key": "East", "value": 10000 },
      { "key": "West", "value": 8000 }
    ]
  }
}
```

### `POST /v1/aggregate/timeseries` — Time-bucketed aggregation

Run a time-bucketed aggregation over objects, grouped by hour/day/week/month.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `collection` | yes | Collection name |
| `function` | yes | `count`, `sum`, `avg`, `min`, `max` |
| `bucket` | yes | `hour`, `day`, `week`, `month` |
| `field` | no | Field to aggregate (ignored for count) |
| `from` | no | Start of time range (ISO 8601) |
| `to` | no | End of time range (ISO 8601) |
| `filter` | no | Key-value pairs to filter objects before aggregation |

```bash
curl -X POST http://localhost:8757/v1/aggregate/timeseries \
  -H "Content-Type: application/json" \
  -d '{"collection": "sales", "function": "sum", "field": "amount", "bucket": "month", "from": "2026-01-01T00:00:00Z", "to": "2026-07-01T00:00:00Z"}'
```

```json
{
  "data": {
    "buckets": [
      { "label": "2026-01-01T00:00:00Z", "value": 7200 },
      { "label": "2026-02-01T00:00:00Z", "value": 8100 },
      { "label": "2026-03-01T00:00:00Z", "value": 9500 }
    ]
  }
}
```

---

## Connectors

Connectors are external-source import adapters. They validate a source,
discover its structure, preview rows, and pull rows into Thingd. This should
not be confused with Thingd's own storage API: Thingd can create, update, and
delete its internal objects, events, queues, links, and vectors.

The public connector API does not write changes back to the original external
provider. Provider-specific authenticated write-back—such as updating a
Google Sheet through OAuth—is managed by Thingd Cloud and is outside this
public REST connector contract.

### `GET /v1/connectors` — List available connectors

Returns connector descriptors for the available connector types. Clients should
render configuration from `configSchema` and use the advertised operations;
they must not hardcode connector-specific forms.

```bash
curl http://localhost:8757/v1/connectors
```

```json
{
  "data": [
    {
      "id": "excel",
      "displayName": "Excel workbook",
      "operations": ["validate", "discover", "preview", "pull"],
      "sourceKinds": ["file"],
      "configSchema": { "type": "object", "properties": { "source": { "type": "string" } } },
      "metadata": { "formats": ["xlsx", "xlsm", "xlsb", "ods"] }
    }
  ]
}
```

### `POST /v1/connectors/{type}/tables` — List source tables

List table names available to a database connector without importing rows.

**Path parameter:** `type` — connector type advertised by `GET /v1/connectors`.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `auth` | yes | Database credentials (host, port, database, username, password, sslMode) |

```bash
curl -X POST http://localhost:8757/v1/connectors/postgres/tables \
  -H "Content-Type: application/json" \
  -d '{
    "auth": {
      "host": "localhost",
      "port": 5432,
      "database": "mydb",
      "username": "user",
      "password": "pass"
    }
  }'
```

```json
{ "data": { "tables": ["orders", "patients", "users"] } }
```

### `POST /v1/connectors/{type}/ping` — Test connection

Test connectivity to an external database without importing data or discovering schema.

**Path parameter:** `type` — connector type advertised by `GET /v1/connectors`.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `auth` | for db connectors | Database credentials (host, port, database, username, password, sslMode) |

```bash
curl -X POST http://localhost:8757/v1/connectors/postgres/ping \
  -H "Content-Type: application/json" \
  -d '{
    "auth": {
      "host": "localhost",
      "port": 5432,
      "database": "mydb",
      "username": "user",
      "password": "pass"
    }
  }'
```

```json
{ "data": { "ok": true, "connector": "postgres" } }
```

On failure, returns a `400 Bad Request` with connection error details.

### `POST /v1/connectors/{type}/preview` — Preview source rows

Return up to 100 source rows without writing to Thingd. The optional `limit`
field defaults to 25. This operation is advertised through the connector
descriptor and is intended for generic mapping UIs.

```json
{ "data": { "rows": [{ "name": "Alice" }], "limit": 25 } }
```

---

### `POST /v1/connectors/{type}/schema` — Discover schema

Discover the schema of an external table or file source without importing data.

**Path parameter:** `type` — connector type advertised by `GET /v1/connectors`.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `auth` | for db connectors | Database credentials (host, port, database, username, password, sslMode) |
| `source` | for file and URL connectors | Source path or URL |
| `query` | connector-dependent | Table, worksheet, or other source selection |

```bash
curl -X POST http://localhost:8757/v1/connectors/postgres/schema \
  -H "Content-Type: application/json" \
  -d '{
    "auth": {
      "host": "localhost",
      "port": 5432,
      "database": "mydb",
      "username": "user",
      "password": "pass"
    },
    "query": "users"
  }'
```

```json
{
  "data": {
    "name": "users",
    "columns": [
      { "name": "id", "dataType": "integer", "nullable": false, "sampleValues": [1, 2, 3] },
      { "name": "name", "dataType": "text", "nullable": true, "sampleValues": ["Alice", "Bob"] },
      { "name": "created_at", "dataType": "timestamp", "nullable": false, "sampleValues": [] }
    ],
    "estimatedRows": null
  }
}
```

### `POST /v1/connectors/{type}/pull` — Import data

Pull data from an external source into a thingd collection. Each row becomes an object in the specified collection.

**Path parameter:** `type` — connector type advertised by `GET /v1/connectors`.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `auth` | for db connectors | Database credentials |
| `source` | for file and URL connectors | Source path or URL |
| `collection` | yes | Target thingd collection name |
| `query` | connector-dependent | SQL query, table/worksheet name, or source selection |
| `batchSize` | no | Rows per batch (default: 1000) |
| `columnMapping` | no | Map external column names to thingd field names: `{ "old_name": "new_name" }` |
| `syncStrategy` | no | `"full"` (default) or `"incremental"` |
| `returnObjects` | no | When `true`, include imported row objects in the response for projection consumers. Disabled by default. |

Postgres and MySQL rows are pulled through a bounded channel and applied in
batches, so the connector does not retain the complete query result in memory.
When `returnObjects` is enabled, at most 1,000 imported objects are included;
`objectsTruncated: true` indicates the response list was capped while the full
stream continued to import.

```bash
curl -X POST http://localhost:8757/v1/connectors/postgres/pull \
  -H "Content-Type: application/json" \
  -d '{
    "auth": {
      "host": "localhost",
      "port": 5432,
      "database": "mydb",
      "username": "user",
      "password": "pass"
    },
    "collection": "imported_users",
    "query": "SELECT * FROM users"
  }'
```

```json
{
  "data": {
    "imported": 150,
    "collection": "imported_users"
  }
}
```

---

## Natural Language Query

### `POST /v1/nlq` — Natural language query

Ask a natural language question about your data. Uses an LLM to convert the question into a structured query. Read-only.

**Body:**

| Field | Required | Description |
|-------|----------|-------------|
| `question` | yes | Natural language question (e.g. "total sales by region") |
| `collections` | no | Limit to these collection names |
| `model` | no | Override the server's default LLM model |

```bash
curl -X POST http://localhost:8757/v1/nlq \
  -H "Content-Type: application/json" \
  -d '{"question": "What were total sales by region last month?"}'
```

```json
{
  "data": {
    "answer": "Total sales by region last month: North $15,000, South $12,000, East $10,000, West $8,000",
    "data": [
      { "region": "North", "total": 15000 },
      { "region": "South", "total": 12000 }
    ]
  }
}
```

Requires LLM configuration on the server (`nlq.enabled`, `nlq.model`, `nlq.endpoint`). Returns 400 with `nlq_not_enabled` if not configured.

---

## Error Codes

| Code | HTTP Status | Meaning |
|------|-------------|---------|
| `bad_request` | 400 | Missing required field or invalid input |
| `not_found` | 404 | Resource does not exist |
| `conflict` | 409 | Operation conflicts with current state |
| `too_many_requests` | 429 | Rate limit exceeded (when rate limiting is enabled) |
| `internal_error` | 500 | Unexpected server error |

**Production mode:** When `server.production_mode` is `true`, `internal_error` responses return an empty detail field. Full error details are logged server-side only.

## Server Configuration

### TLS / HTTPS

thingd does not serve HTTPS directly. Deploy behind a reverse proxy (nginx, Caddy) for TLS termination. See [Security](../security.md) for configuration examples.

### CORS

```yaml
hardening:
  cors_allowed_origins:
    - "http://localhost:8757"
  cors_max_age_secs: 86400
```

- Empty list = permissive (`Access-Control-Allow-Origin: *`)
- Specific origins restrict access to listed domains
- Methods: `GET, POST, PUT, DELETE, OPTIONS`
- Headers: `Authorization, Content-Type, MCP-Protocol-Version`

### Rate Limiting

```yaml
hardening:
  rate_limit_enabled: true
  rate_limit_requests_per_minute: 300
```

- Per-IP token bucket keyed by the peer IP (source port is ignored); untrusted `X-Forwarded-For`
  headers are ignored
- The in-memory bucket table is bounded to 10,000 entries
- Returns `429 Too Many Requests` with `Retry-After` header when exceeded
- Blocking-worker saturation returns `503 Service Unavailable` with error type
  `worker_saturated` and `Retry-After: 1`.
- Enabled by default (300 rpm per IP). Set `rate_limit_enabled: false` to disable.

Metrics collection returns an error response if any storage count fails. It
does not report missing counts as zero.

### Input Validation

- Filter keys for `json_extract` must match `[a-zA-Z0-9_.]+`
- Collection, stream, and queue names are validated at the handler level
- Payload size limited by `hardening.max_payload_bytes` (default 512KB)
- LIMIT and OFFSET use bound SQL parameters (no injection)
