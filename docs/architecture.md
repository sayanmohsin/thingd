# Architecture

Thingd is an embedded data engine with several access paths: applications can use
the Rust engine or Node.js SDK in-process, or connect to a standalone sidecar
through REST or MCP. The browser/edge HTTP client connects to a server; the
portable SDK memory implementation runs locally without durable storage.
Capabilities vary by runtime, driver, backend, and enabled features. The
[capability catalog](./capabilities.md) and [API specifications](./api-spec/index.md)
define the public contract.

The opt-in change journal records object changes and event appends with the
underlying commit. Subscribers use scoped cursors and bounded replay through
the sidecar or embedded SDK. See the [subscription guide](./guides/change-subscriptions.md)
for snapshot, retention, and runtime boundaries.

## Project ownership and scope

Thingd is an Apache-2.0 open-source project built by
[Sayan Mohsin](https://sayanmohsin.com). This repository contains the public
engine, its interfaces and clients, the sidecar, deployment examples, and
documentation. The managed Thingd Cloud product is maintained separately and
builds on the public engine and interfaces.

The following are Thingd project components, developed in this repository:

| Component | Project implementation |
| --- | --- |
| Thingd engine | Rust semantic layer for objects, events, queues, links, schemas, search, vectors, and replication. |
| ThingDB | Rust embedded ordered key/value engine, with RAM and experimental durable modes; Node, C, and Go bindings are included. |
| Access and tooling | Node SDK, native binding, HTTP client, Rust sidecar, REST and MCP adapters, CLI, dashboard, and schema tooling. |
| Public operations | Self-hosting examples, release automation, API specifications, and user documentation. |

These components use third-party libraries and services. In particular,
RocksDB and Tantivy are external storage and search dependencies; Axum, Tokio,
and napi-rs provide server and native-binding infrastructure. They are not
Thingd-authored databases or frameworks. See the package manifests and
[repository history](https://github.com/sayanmohsin/thingd/commits/main/) for
dependencies and contributions.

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

The sidecar enforces its configured authentication policy on protected routes.
REST can be disabled independently of MCP. Dashboard sessions use a separate
launch credential. File connectors are disabled in multi-tenant mode and use
bounded, private staging on supported Unix hosts. See [Security](./security.md)
for configuration and platform limits.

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

## Public deployment and services

The following describes the public repository's configured release and
deployment paths. Workflow definitions show intended automation, not proof
that a particular release or deployment is currently healthy.

| Service or runtime | Role | Configuration or reference |
| --- | --- | --- |
| GitHub and GitHub Actions | Source hosting, CI, security checks, release automation, and documentation builds. | [CI](https://github.com/sayanmohsin/thingd/blob/main/.github/workflows/ci.yml), [release workflow](https://github.com/sayanmohsin/thingd/blob/main/.github/workflows/release.yml). |
| GitHub Pages | Publishes the VitePress documentation after relevant changes reach `main`; the configured public documentation URL is [engine.thingd.cloud](https://engine.thingd.cloud). | [Docs workflow](https://github.com/sayanmohsin/thingd/blob/main/.github/workflows/deploy-docs.yml). |
| npm and crates.io | Distribute the Node packages and Rust crates, including the SDK and ThingDB. | [Release process](./release.md). |
| Docker Hub | Distributes the Thingd sidecar container image. | [Docker Hub guide](./docker-hub.md). |
| Thingd Cloud | Provides a separate managed hosting product using public Thingd interfaces. | [Thingd Cloud](https://thingd.cloud). |

For self-hosting, the repository provides Docker Compose and Kubernetes
examples. Compose starts a leader and follower with separate persistent volumes
and loopback-bound host ports. Kubernetes examples show an application sidecar
and a leader/follower topology. A Caddy reverse-proxy example terminates HTTPS
in front of the sidecar; Caddy is optional and the sidecar still requires
appropriate authentication. These are deployment templates, not an inventory of
running instances. See [deployment examples](https://github.com/sayanmohsin/thingd/tree/main/deploy),
[Docker runtime](./docker-runtime.md), and [security](./security.md).

The Kubernetes examples use the `sayanmohsin/thingd` Docker Hub image. The
Caddy example forwards the sidecar's `/mcp` and `/healthz` routes. Configure
the domain and upstream for the deployment, and pin an image version when
reproducible rollouts are needed.

PostgreSQL is optional for Shadow Mode; it is not required for the embedded
engine or the default durable backend. Applications can also connect to a
remote sidecar over HTTP rather than embedding a local engine.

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
Contributor and agent workflows start in `AGENTS.md`. Public release
verification follows [the release process](./release.md). Dashboard design
guidance is in [`DESIGN.md`](https://github.com/sayanmohsin/thingd/blob/main/DESIGN.md), and verification options are in
[Testing](./testing.md).
