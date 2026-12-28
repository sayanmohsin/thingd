# MCP Tools Reference

The Node SDK/stdio MCP server exposes 57 SDK tools, including 10 SDK-level scheduler tools. The Rust sidecar exposes 47 engine tools; scheduler tools are not part of the sidecar surface.

| Runtime | Connection | MCP surface |
| --- | --- | --- |
| Node CLI / SDK | stdio or Streamable HTTP | 57 tools, including scheduler tools |
| Rust sidecar | Streamable HTTP | 47 engine tools; no SDK scheduler tools |
| Thingd Cloud | Hosted MCP endpoint | See [Cloud setup](../agent-setup.md) for connection details and available access. |

Choose the Node server when you need the SDK scheduler tools. For deployment
and authentication details, see [MCP server setup](../mcp-server.md).

**Tool count:** 57 SDK tools (39 read-only, 18 write, 6 destructive); the Rust sidecar exposes 47 core tools.

## Encrypted storage and MCP

Encryption is configured when the host process opens its native persistent
store. It is not an MCP capability and does not change `tools/list`, tool
arguments, resources, or tool results.

- Local stdio MCP reads `THINGD_ENCRYPTION_KEY` before starting and passes it to
  the native persistent store.
- CLI Streamable HTTP MCP reads the same environment value before binding its
  HTTP endpoint.
- The Rust sidecar receives the key through `THINGD_ENCRYPTION_KEY` or its
  generic server configuration and opens the shared engine before serving REST
  or MCP.
- MCP clients do not send or receive the key. They use normal MCP calls after
  the server has opened successfully.
- Missing or wrong keys prevent startup. They are not silently converted to
  memory storage and are not reported as successful MCP tool responses.
- MCP authentication, collection allowlists, read-only mode, and audit events
  remain active independently of storage encryption. Audit events are stored
  in the configured database and therefore require the database key to read.

Encrypted search keeps the same logical results but rebuilds its index in
memory during startup. Operators should expect higher startup cost and memory
usage, and should not expect a persistent `<database>/search` directory.

---

## Object Tools

### Local handoff tools

`thing_handoff_create` saves a validated briefing in `thingd_handoffs`.
`thing_handoff_get` reads it by ID. `thing_handoff_update` replaces a
handoff or restores a revision using the expected current revision.
`thing_handoff_search` searches the
supporting items of that handoff by keyword. See the [handoff format and CLI guide](handoff.md)
for arguments, limits and access requirements.

### `thing_search`

Full-text search across objects and events using Tantivy BM25 (pure Rust). `limit` defaults to 10, max 100.

```json
{
  "query": "search query (required, min 1 char)",
  "collections": ["optional array of collection/stream names"],
  "limit": 10,
  "filter": { "key": "value" }
}
```

**Returns:** `MemorySearchResult[]` — each result has `kind` ("object" or "event"), `id`, `collection`/`stream`, `score`, and `value`.

---

### `thing_vector_search`

Search objects by vector similarity (cosine similarity). Provide a query vector as an array of floats. Returns objects ranked by similarity score. Read-only.

```json
{
  "collection": "docs",
  "vector": [0.1, 0.2, 0.3, 0.4, 0.5],
  "topK": 10,
  "filter": { "tag": "important" }
}
```

**Returns:** `VectorSearchHit[]` — each result has `id`, `score` (cosine similarity), and `value` (full `StoredMemoryObject`).

Stores vectors alongside objects via the optional `vector` field on put. Vectors persist in persistent (feature-gated behind `vectors` flag). Collections without vectors return empty results.

---

### `thing_get`

Read one object by collection and id.

```json
{ "collection": "users", "id": "user-001" }
```

**Returns:** `StoredMemoryObject | null`

---

### `thing_put`

Create or replace an object. Object must have an `id` field. Emits audit event `objects.put`.

```json
{
  "collection": "users",
  "object": { "id": "user-001", "name": "Alice", "role": "admin" },
  "expectedVersion": 1,
  "actor": "optional",
  "source": "optional"
}
```

**Optimistic locking (CAS):** Set `expectedVersion` to the expected current version. Returns error code `-32603` with detail containing `"Conflict"` if the version does not match.

**Returns:** `StoredMemoryObject` with its fields, collection, version, and timestamps.

---

### `thing_delete`

Delete an object. Emits audit event `objects.delete`.

```json
{ "collection": "users", "id": "user-001", "actor": "optional", "source": "optional" }
```

**Returns:** `{ deleted: boolean }`

---

### `thing_objects_list`

List objects in a collection with filter, sort, limit, and offset.

```json
{
  "collection": "users",
  "filter": { "role": "admin" },
  "sortBy": { "field": "created_at", "direction": "desc" },
  "limit": 10,
  "offset": 0
}
```

**Sort fields:** `id`, `collection`, `created_at`, `updated_at`, `version`

**Returns:** `StoredMemoryObject[]`

---

### `thing_atomic_write`

Commit conditional writes, deletions and events together. Accepts the same
`writes`, `deletes` and `events` request as
[`POST /v1/transactions/atomic`](rest-api.md#post-v1-transactions-atomic-conditional-mutations-and-events).
Returns engine records with serialized bodies. All collections in a request
must pass the MCP collection allowlist. An uncertain response must be resolved
using a receipt before retrying.

### `thing_objects_put_batch`

Create or replace multiple objects in a single operation. Max 1000 items per call. Emits audit event `objects.put_batch`.

```json
{
  "collection": "users",
  "objects": [
    { "id": "user-010", "name": "Zoe" },
    { "id": "user-011", "name": "Wang" }
  ]
}
```

**Returns:** `StoredMemoryObject[]`

---

### `thing_objects_delete_batch`

Delete multiple objects by ID. Max 1000 IDs per call. Emits audit event `objects.delete_batch`.

```json
{ "collection": "users", "ids": ["user-010", "user-011"] }
```

**Returns:** `{ deleted: number }`

---

### `thing_objects_get_batch`

Read multiple objects by ID in a single operation. Max 1000 IDs per call. Returns an array of objects (null for missing IDs), preserving input order.

```json
{ "collection": "users", "ids": ["user-001", "user-002", "user-999"] }
```

**Returns:** `(object | null)[]`

---

## Event Tools

### `thing_events_append`

Append an event to a named stream. Events are append-only with auto-incremented sequence numbers. Emits audit event `events.append`.

```json
{
  "stream": "audit",
  "event": { "type": "user.login", "text": "Logged in from 192.168.1.1" },
  "actor": "optional",
  "source": "optional"
}
```

**Returns:** `StoredMemoryEvent` with its event fields, stream, sequence, and timestamp.

---

### `thing_events_list`

List events from a stream, optionally filtered by stream name, starting from a specific sequence.

```json
{
  "stream": "audit",
  "fromSequence": 10,
  "limit": 20
}
```

If `stream` is omitted, events from all streams are returned.

### `thing_events_page`

Read a stable newest-first page from one stream. The first call captures a
high-water sequence; events appended later appear only in a new traversal.
Pass `nextCursor` unchanged to continue.

```json
{
  "stream": "audit",
  "limit": 20
}
```

The result contains `events`, `hasMore`, and `nextCursor` when another page is
available. The cursor is scoped to the stream and `since` filter.

---

## Queue Tools

### `thing_queue_push`

Push a durable job onto a named queue. Emits audit event `queue.push`.

```json
{
  "queue": "email-queue",
  "payload": { "to": "alice@example.com", "subject": "Welcome" },
  "idempotencyKey": "optional-key",
  "maxAttempts": 3,
  "delayMs": 0,
  "actor": "optional",
  "source": "optional"
}
```

**Returns:** `QueueJob`

---

### `thing_queue_claim`

Claim the next ready job from a queue. Job is leased for `leaseMs` (default 30s). Emits audit event `queue.claim`.

```json
{ "queue": "email-queue", "leaseMs": 30000, "actor": "optional", "source": "optional" }
```

**Returns:** `QueueJob | null`

### `thing_queue_claim_batch`

Lease up to 1000 ready jobs in a single atomic storage batch. Jobs remain leased for independent processing and must later be acked or nacked.

```json
{ "queue": "email-queue", "limit": 64, "leaseMs": 30000 }
```

`limit` defaults to 100. Returns an array containing up to that many leased jobs.

---

### `thing_queue_ack`

Mark a leased job as completed. Emits audit event `queue.ack`.
Supply the `leaseId` returned by claim to reject an expired or replaced lease.

```json
{ "queue": "email-queue", "id": "job-uuid", "actor": "optional", "source": "optional" }
```

**Returns:** `QueueJobResult` — `{ ok: true, job }` or `{ ok: false, reason }`

### `thing_queue_ack_batch`

Atomically complete up to 1000 leased jobs. IDs must be unique and every job must currently be leased; invalid input fails the batch without completing any jobs.

```json
{ "queue": "email-queue", "ids": ["job-1", "job-2"] }
```

Returns the completed jobs in input order.

---

### `thing_queue_nack`

Reject a leased job for retry or dead-letter routing. Emits audit event `queue.nack`.
Supply the `leaseId` returned by claim to reject an expired or replaced lease.

```json
{
  "queue": "email-queue",
  "id": "job-uuid",
  "delayMs": 5000,
  "error": "SMTP connection failed",
  "actor": "optional",
  "source": "optional"
}
```

**Returns:** `QueueJobResult`

---

### `thing_queue_list`

List all jobs in a queue across all states.

```json
{ "queue": "email-queue" }
```

**Returns:** `QueueJob[]`

---

### `thing_queue_dead`

List dead-letter jobs in a queue.

```json
{ "queue": "email-queue" }
```

**Returns:** `QueueJob[]`

---

## Count Tools

### `thing_count_objects`

Count all objects across all collections.

```json
{}
```

**Returns:** `number`

---

### `thing_count_objects_in_collection`

Count objects in a specific collection.

```json
{ "collection": "users" }
```

**Returns:** `number`

---

### `thing_count_events`

```json
{}
```

**Returns:** `number`

---

### `thing_count_events`

Count all events across all streams.

```json
{}
```

**Returns:** `number`

---

### `thing_count_active_jobs`

Count all active (non-dead) queue jobs across all queues.

```json
{}
```

**Returns:** `number`

---

### `thing_count_dead_jobs`

Count all dead-letter queue jobs across all queues.

```json
{}
```

**Returns:** `number`

---

## Discovery Tools

### `thing_list_collections`

List all object collection names.

```json
{}
```

**Returns:** `string[]`

---

### `thing_list_streams`

List all event stream names.

```json
{}
```

**Returns:** `string[]`

---

### `thing_list_queues`

List all queue names.

```json
{}
```

**Returns:** `string[]`

---

### `thing_create_index`

Create a functional index definition on a JSON body field for a collection.
Set `unique` to `true` to reject duplicate non-null values on future writes and
to validate existing data during creation. Recreating an existing index is a
no-op.

```json
{
  "collection": "users",
  "field": "email",
  "unique": true
}
```

**Returns:** `{ "created": true }`

---

### `thing_delete_index`

Delete a functional index definition without deleting object data.

```json
{
  "collection": "users",
  "field": "email"
}
```

**Returns:** `{ "deleted": true }`

---

### `thing_list_indexes`

List all custom functional indexes. Returns an array of `[collection, field]` pairs.

```json
{}
```

**Returns:** `[["users", "email"], ["orders", "status"]]`

---

## Link Tools

### `thing_link_create`

Create a directed graph link between two references. Emits audit event `link.create`.

```json
{
  "fromRef": "users/alice",
  "linkType": "authored",
  "toRef": "memories/post-1",
  "weight": 1.0,
  "metadataJson": "{\"key\": \"value\"}"
}
```

**Returns:** `Link`

---

### `thing_link_get`

Get a link by ID.

```json
{ "id": "link-uuid" }
```

**Returns:** `Link | null`

---

### `thing_link_delete`

Delete a link by ID. Emits audit event `link.delete`.

```json
{ "id": "link-uuid" }
```

**Returns:** `{ deleted: boolean }`

---

### `thing_link_neighbors`

Get all links connected to a reference, with optional direction and type filters.

```json
{
  "reference": "users/alice",
  "direction": "Outgoing",
  "linkType": "authored",
  "limit": 10
}
```

**Directions:** `Outgoing`, `Incoming`, `Both` (default)

**Returns:** `Link[]`

---

### `thing_link_count`

Count all links in the store.

```json
{}
```

**Returns:** `number`

---

## Aggregate Tools

### `thing_aggregate`

Run a count, sum, avg, min, or max aggregation over objects in a collection, with optional grouping. Read-only.

```json
{
  "collection": "sales",
  "function": "count",
  "groupBy": "region",
  "filter": { "status": "closed" }
}
```

**Functions:** `count`, `sum`, `avg`, `min`, `max`

**Returns:** `AggregateResult` — `{ total, groups: [{ key, value }] }`

---

### `thing_timeseries`

Run a time-bucketed aggregation over objects, grouped by hour/day/week/month. Read-only.

```json
{
  "collection": "sales",
  "function": "sum",
  "field": "amount",
  "bucket": "month",
  "from": "2026-01-01T00:00:00Z",
  "to": "2026-07-01T00:00:00Z"
}
```

**Buckets:** `hour`, `day`, `week`, `month`

**Returns:** `TimeSeriesResult` — `{ buckets: [{ label, value }] }`

---

## Schema Tool

### `thing_schema`

Reflect the schema of one or all collections. Returns inferred field names, types, and sample values. Read-only.

```json
{
  "collection": "optional collection name (omit for all)"
}
```

**Returns:** `CollectionSchema | CollectionSchema[]`

### `thing_schema_validate`

Parse and validate `schema.thingd` source without changing stored data.

```json
{ "source": "version 1\ncollection users {\n  id: string @id\n}\n" }
```

**Returns:** `{ schema, hash }`, where `hash` is the stable SHA-256 hash of
the canonical schema JSON.

### `thing_migrations`

List durable schema migration records and their applied hashes.

**Returns:** `MigrationRecord[]`.

---

## NLQ Tool

### `thing_nlq`

Ask a natural language question about your data. Uses an LLM to convert the question into a structured query (filter + aggregate + group by) and returns results. Read-only.

```json
{
  "question": "What were total sales by region last month?",
  "collections": ["sales"],
  "model": "optional model override"
}
```

**Returns:** `NlqResult` — `{ answer: string, data?: Record[] }`

Requires LLM configuration on the server (`nlq.enabled`, `nlq.model`, `nlq.endpoint`).

---

## Annotations

| Annotation | Meaning |
|------------|---------|
| `readOnly: true` | Tool does not modify state |
| `destructive: true` | Tool permanently removes data |
| `idempotent: true` | Same call with same args produces same result |

## Audit Trail

All write operations emit audit events to the `__thingd:mcp:audit` stream. Each audit event records:

| Field | Description |
|-------|-------------|
| `tool` | Tool name (e.g. `thing_put`) |
| `actor` | Who performed the action (if provided via optional `actor` parameter) |
| `source` | Where the action originated (if provided via optional `source` parameter) |
| `timestamp` | Unix timestamp (seconds since epoch) |
| `result` | `success` or `error` |

The `__thingd:mcp:audit` stream is protected at the engine level — events cannot be deleted or modified. Direct writes to the audit stream from MCP tools or REST endpoints are rejected. Only the internal audit mechanism can append to this stream. Audit events can be queried via `thing_events_list` with `stream: "__thingd:mcp:audit"`.

## Validation Bounds

| Tool | Parameter | Bound |
|------|-----------|-------|
| `thing_search` | `limit` | Max 100 |
| `thing_queue_push` | `maxAttempts` | Max 100 |
| `thing_objects_put_batch` | `objects` | Min 1, max 1000 |
| `thing_objects_delete_batch` | `ids` | Min 1, max 1000 |
| `thing_objects_get_batch` | `ids` | Min 1, max 1000 |
