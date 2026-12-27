# thingd API Specification

This is the language-neutral public contract for thingd. This repository
provides Node.js and Rust interfaces; other clients can implement the documented
wire contracts independently.

thingd is a fast, object-first data engine for applications and AI agents. It supports in-memory, file-based (persistent), Docker, and hosted HTTP instances.

## Storage encryption boundary

Persistent native databases may opt into authenticated encryption at process
startup. The encryption key is supplied through the native SDK, CLI, or sidecar
configuration before the database opens; it is never part of REST or MCP
request payloads. REST and MCP schemas remain unchanged after an encrypted
engine has opened successfully. See [Errors](errors.md#storage-and-encryption-errors)
and [MCP Tools](mcp-tools.md#encrypted-storage-and-mcp) for the runtime and
failure contract.

The hosted mobile/web app backend contract is documented in
[App Backend](../app-backend.md). The [Nice Rep setup guide](../nice-rep.md)
shows the CLI-first Expo integration pattern. The public client and CLI provide
the integration path; thingd Cloud supplies hosted authentication, project
users, and policy enforcement. Confirm that the target Cloud deployment has the
compatible release and passes the documented smoke flow before relying on it.
This contract does not add Cloud tenancy or authentication to the open-source
engine.
The published `thingd.app/v1` manifest is an immutable project/app/instance
snapshot. Its canonical named-action field and client API are `actions`; the
SDK's `functions` name is a deprecated compatibility alias backed by the same
routes, not a separate registry.

## Sections

- [Data Model](data-model.md) — entity definitions: objects, events, queues, links
- [REST API](rest-api.md) — HTTP endpoints for app SDKs
- [MCP Tools](mcp-tools.md) — tool schemas for AI agents
- [Handoff Format](handoff.md) — local snapshots and retrieval limits
- [Search](search.md) — Tantivy query syntax, filters, scoring
- [Errors](errors.md) — error codes, HTTP mapping, MCP error format
- [Scheduler](scheduler.md) — Node SDK scheduler API and MCP tools
- [Replication](replication.md) — provider-neutral Thingd-to-Thingd synchronization
- [Standalone ThingDB](thingdb.md) — low-level Rust keyspace and durability API

## Architecture

```
┌─────────────────────────────────────────────────────┐
│              thingd (Rust engine)                    │
│  ObjectStore, EventLog, QueueStore, Searcher,       │
│  LinkStore — in-memory + persistent implementations      │
└──────────────────────┬──────────────────────────────┘
                       │
          ┌────────────┼────────────┬────────────┬────────────┐
          │            │            │            │            │
    ┌─────▼────┐ ┌─────▼────┐ ┌────▼─────┐ ┌───▼──────┐ ┌───▼──────┐
    │ thingd   │ │ thingd-  │ │ thingd-  │ │ thingd   │ │ thingd   │
    │ (Node)   │ │ client   │ │ server   │ │ (Rust)   │ │ CLI      │
    │ napi-rs  │ │ fetch    │ │ REST/MCP │ │ direct   │ │ MCP      │
    └─────┬────┘ └─────┬────┘ └────┬─────┘ └───┬──────┘ └───┬──────┘
          │            │            │            │            │
          ▼            ▼            ▼            ▼            ▼
    ┌─────────────────────────────────────────────────────────────┐
    │           Protocol Adapters (per-language)                   │
    │  REST API (/v1/*)  │  MCP Server (46 sidecar / 56 Node tools) │
    └─────────────────────────┬───────────────────────────────────┘
                              │
                  ┌───────────┼───────────┐
                  │           │           │
           ┌──────▼──┐  ┌─────▼─────┐ ┌──▼──────┐
           │ CLI     │  │ MCP       │ │ Apps   │
           │ + TUI   │  │ clients   │ │        │
           │         │  │           │ │        │
           └─────────┘  └───────────┘ └─────────┘
```

## Response Format

Successful responses use a `data` envelope. List responses may also include a
`total` field when the endpoint supports totals:

**Success:**
```json
{ "data": <payload> }
```

**List success:**
```json
{ "data": [<items>], "total": <number> }
```

The Rust sidecar and TypeScript REST adapter use different error envelopes.
The Rust sidecar returns:
```json
{ "error": { "type": "not_found", "title": "Not Found", "status": 404, "detail": "Object was not found" } }
```

The TypeScript adapter returns:
```json
{ "error": { "code": "not_found", "message": "Object was not found" } }
```

The hosted app routes documented in [App Backend](../app-backend.md) also
include an optional top-level `requestId`, and app validation errors may
include bounded safe `details`. `@thingd/client` additionally reads
`X-Request-Id` while Cloud migrates to the body field.

## Authentication

REST API endpoints require a Bearer token when `THINGD_AUTH_TOKEN` is set:

```
Authorization: Bearer <token>
```

MCP server endpoints use the same Bearer token scheme.

## Quick Reference

| Protocol | Endpoint | Purpose |
|----------|----------|---------|
| REST | `GET /v1/health` | Basic health status |
| REST | `GET /v1/counts/objects` | Count objects |
| REST | `GET /v1/counts/events` | Count events |
| REST | `GET /v1/counts/links` | Count links |
| REST | `GET /v1/objects/:collection/:id` | Read object |
| REST | `PUT /v1/objects/:collection/:id` | Create/replace object |
| REST | `DELETE /v1/objects/:collection/:id` | Delete object |
| REST | `GET /v1/objects?collection=` | List objects |
| REST | `PUT /v1/objects/batch?collection=` | Batch create |
| REST | `POST /v1/objects/batch?collection=` | Batch read (legacy GET alias retained) |
| REST | `POST /v1/search` | Full-text search |
| REST | `POST /v1/events/:stream` | Append event |
| REST | `GET /v1/events?stream=` | List events |
| REST | `POST /v1/queues/:queue/push` | Push job |
| REST | `POST /v1/queues/:queue/claim` | Claim job |
| REST | `POST /v1/queues/:queue/claim-batch` | Atomically claim jobs |
| REST | `POST /v1/queues/:queue/ack` | Ack job |
| REST | `POST /v1/queues/:queue/ack-batch` | Atomically acknowledge jobs |
| REST | `POST /v1/queues/:queue/nack` | Nack job |
| REST | `GET /v1/queues/:queue/jobs` | List jobs |
| REST | `GET /v1/queues/:queue/dead` | Dead-letter jobs |
| REST | `GET /v1/indexes` | List indexes |
| REST | `POST /v1/indexes` | Create index |
| REST | `POST /v1/links` | Create link |
| REST | `GET /v1/links?id=` | Get link |
| REST | `GET /v1/links?reference=` | Get neighbors |
| REST | `DELETE /v1/links/:id` | Delete link |
| MCP | `thing_search` | Search objects + events |
| MCP | `thing_get` | Get object |
| MCP | `thing_put` | Put object |
| MCP | `thing_delete` | Delete object |
| MCP | `thing_events_append` | Append event |
| MCP | `thing_events_list` | List events |
| MCP | `thing_events_page` | Page newest events in one stream |
| MCP | `thing_queue_push` | Push job |
| MCP | `thing_queue_claim` | Claim job |
| MCP | `thing_queue_claim_batch` | Claim multiple jobs |
| MCP | `thing_queue_ack` | Ack job |
| MCP | `thing_queue_ack_batch` | Acknowledge multiple jobs |
| MCP | `thing_queue_nack` | Nack job |
| MCP | `thing_queue_list` | List jobs |
| MCP | `thing_queue_dead` | Dead-letter jobs |
| MCP | `thing_objects_list` | List objects |
| MCP | `thing_objects_put_batch` | Batch put |
| MCP | `thing_objects_delete_batch` | Batch delete |
| MCP | `thing_objects_get_batch` | Batch read |
| MCP | `thing_link_create` | Create link |
| MCP | `thing_link_delete` | Delete link |
| MCP | `thing_link_get` | Get link |
| MCP | `thing_link_neighbors` | Get neighbors |
| MCP | `thing_link_count` | Count links |
| MCP | `thing_count_objects` | Count objects |
| MCP | `thing_count_events` | Count events |
| MCP | `thing_count_active_jobs` | Count active jobs |
| MCP | `thing_count_dead_jobs` | Count dead jobs |
| MCP | `thing_list_collections` | List collections |
| MCP | `thing_list_streams` | List streams |
| MCP | `thing_list_queues` | List queues |
| MCP | `thing_create_index` | Create functional index |
| MCP | `thing_list_indexes` | List functional indexes |
