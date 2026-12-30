# Architecture

Thingd is an embedded data engine with several access paths: applications can use
the Rust engine or Node.js SDK in-process, or connect to a standalone sidecar
through REST or MCP. The browser/edge HTTP client connects to a server; the
portable SDK memory implementation runs locally without durable storage.
Capabilities vary by runtime, driver, backend, and enabled features. The
[capability catalog](./capabilities.md) and [API specifications](./api-spec/index.md)
define the public contract.

## System overview

```text
Rust application ────────────────────────────────┐
Node application ── @thingd/sdk ── native addon ─┤
                       │                         │
                       ├── TypeScript memory     │
                       └── HTTP driver ──┐       │
Browser / edge ── @thingd/client ── HTTP ┤       │
CLI / agent ── MCP or HTTP ─────────────┤       │
                                        ▼       │
                           thingd-server REST + MCP
                                        │       │
                                        ▼       ▼
                            Rust ThingStore interface
                                        │
                       ┌────────────────┴────────────────┐
                       ▼                                 ▼
               MemoryEngine                PersistentEngine semantic layer
                (reference)                     │                    │
                                         ThingDB RAM         durable storage
                                                             RocksDB or ThingDB
```

The diagram shows principal paths, not a promise of identical features on every
path. The CLI can also open a local SDK store and serve MCP over stdio; it does
not require a sidecar for that path. The SDK exposes an MCP server backed by
its configured store. The sidecar implements MCP independently of REST; both
operate on the engine rather than requiring one protocol to call the other.

## Engine and storage

The Rust `ThingStore` interface composes eight traits: `ObjectStore`,
`EventLog`, `QueueStore`, `Searcher`, `LinkStore`, `AggregateStore`,
`VectorStore`, and `SchemaStore`. It also defines operations such as atomic
writes and replication-related behavior. Backend support and default methods
may differ, so implementing the traits alone does not imply complete feature
parity. See [the data model](./api-spec/data-model.md) and
[atomic writes](./guides/atomic-writes.md) for behavioral guarantees.

`PersistentEngine` provides Thingd's semantic operations over embedded storage
adapters. Native and server `:memory:` mode uses ThingDB RAM; durable storage
uses RocksDB by default, with durable ThingDB available as an experimental
opt-in. `MemoryEngine` is the portable Rust reference implementation. The SDK
also has a separate TypeScript memory store. These in-memory modes are lost when
the process exits. The standalone `thingdb` crate is a lower-level ordered
key/value engine, not the Thingd semantic API. Storage formats are distinct;
see [Storage backends](./storage-backends.md) for selection, compatibility,
and repack guidance.

For an unspecified SDK driver, a local path uses the native addon when it is
available. If it is unavailable, the SDK warns and falls back to a temporary
TypeScript memory store; explicitly selecting `native` instead fails when the
addon is unavailable. An HTTP URL selects the HTTP-backed `cloud` driver.
Applications that require persistence should explicitly select and verify the
native driver rather than assume a local path is durable.

Persistent full-text search uses a derived Tantivy index when the search feature
is enabled. For unencrypted durable storage, primary writes commit independently
of background index updates; when the index is stale, the engine can fall back
to a bounded primary-store scan. Encrypted storage keeps its search index in
memory rather than persisting a Tantivy directory. Vector search stores supplied
embeddings and currently uses exact cosine similarity. See the
[search contract](./api-spec/search.md) for semantics and limitations.

## Runtime and request paths

| Surface | Main implementation | Boundary |
| --- | --- | --- |
| Rust embedded | `crates/thingd` | Engine and storage execute in the application process. |
| Node SDK | `packages/thingd` | `ThingD` selects a native, memory, or HTTP-backed driver. |
| Native binding | `packages/thingd-native` | N-API bridge between the Node SDK and Rust engine. |
| Sidecar | `crates/thingd-server` | Standalone Rust server exposes REST and MCP, with an engine pool and runtime configuration. |
| Browser/edge client | `packages/thingd-client` | HTTP client for a reachable Thingd server; it does not embed the server. |
| CLI | `packages/thingd-cli` | Operator commands, dashboard, and MCP integration use the relevant SDK or server interfaces. |

The Node SDK and Rust sidecar expose MCP tools across objects, handoffs,
events, queues, search, graph links, aggregation, schema, NLQ, vectors, and
indexing. Scheduling tools are SDK-only. The sidecar's handoff tools use its
`ThingStore` interface. Native persistence options, including encryption, are
resolved before the store opens.

The two MCP implementations have overlapping but distinct registries. Consult
[MCP tools](./api-spec/mcp-tools.md) and [MCP server](./mcp-server.md) for
supported operations and transports, and the [REST API](./api-spec/rest-api.md)
for HTTP endpoints. The [storage guide](./storage-backends.md) describes the
portable SDK memory path and runtime-specific backend choices.

Persistent native storage can optionally use encryption. Sidecar authentication
and access controls are separate from storage encryption; logical exports have
different protection from encrypted physical backups. See the
[data model](./api-spec/data-model.md#persistence-and-encryption) and
[MCP security guidance](./mcp-server.md) for the relevant boundaries.

## Deployment and replication boundaries

A local application can embed the engine or run a sidecar; a container runs the
sidecar with storage mounted separately for persistence. The sidecar also
supports leader/follower cluster mode: a leader handles writes, while followers
forward MCP writes and pull replication events for eventually consistent local
reads. This is not a Raft consensus guarantee. See
[Docker runtime](./docker-runtime.md#bridge-mode) for configuration and limits.

Provider-neutral Thingd-to-Thingd replication is a separate protocol with
explicit source and replica roles, cursors, snapshot recovery, and conflict
handling. See the [replication contract](./api-spec/replication.md). Managed
[thingd Cloud](https://thingd.cloud) builds hosted services around public
Thingd interfaces; hosted authentication, tenancy, billing, and operations are
owned outside this repository.

Separately, optional [PostgreSQL Shadow Mode](./shadow-mode.md) asynchronously
copies committed changes from a durable local store to a recovery shadow.
The local store remains authoritative; restoring is operator-initiated and an
unsynchronized tail may be missing. It is separate from both replication modes
above and does not replace independent backups.

## Source map

| Path | Responsibility |
| --- | --- |
| `crates/thingd` | Semantic engine, store traits, storage adapters, search, and replication. |
| `crates/thingdb` | Standalone ordered key/value storage engine. |
| `crates/thingd-schema` | Schema parsing and validation. |
| `crates/thingd-server` | Sidecar configuration, REST, MCP, engine pool, and cluster mode. |
| `packages/thingd` | Node SDK, drivers, and SDK MCP implementation. |
| `packages/thingd-native` | Native Thingd N-API binding. |
| `packages/thingd-client` | Portable HTTP client. |
| `packages/thingd-cli` | CLI and dashboard. |
| `packages/thingdb-node`, `bindings/thingdb-ffi`, `bindings/go` | ThingDB Node and C bindings, and Go integration. |
| `docs/api-spec` | Public contracts for the exposed behavior. |

Keep this overview aligned with implementation changes. Detailed guarantees and
operational procedures belong in their linked specifications and guides.
