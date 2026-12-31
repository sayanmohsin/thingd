# Public capability catalog

This catalog maps Thingd capabilities to their authoritative contracts and usage
guides. The linked specifications define behavior and limitations. Availability
also depends on the runtime, storage backend, and enabled features described in
those specifications.

| ID | Capability | Interfaces | Contract | Guide | Availability |
| --- | --- | --- | --- | --- | --- |
| `objects` | Store and retrieve versioned JSON objects | SDK, REST, MCP | [Data model](api-spec/data-model.md) | [Quick start](quickstart.md) | Backend-dependent persistence |
| `queues` | Claim, acknowledge, and retry jobs | SDK, REST, MCP | [Data model](api-spec/data-model.md) | [Queues](guides/queues.md) | Durable with persistent storage |
| `events` | Append and read event streams | SDK, REST, MCP | [Data model](api-spec/data-model.md) | [Atomic writes](guides/atomic-writes.md) | See [change subscriptions](guides/change-subscriptions.md) for opt-in retention |
| `links` | Create and traverse object relationships | SDK, REST, MCP | [Data model](api-spec/data-model.md) | — | See the data model |
| `search` | Search indexed objects | SDK, REST, MCP | [Search](api-spec/search.md) | — | Index support depends on the runtime |
| `vectors` | Store supplied vectors and search by similarity | SDK, REST, MCP | [Search](api-spec/search.md) | — | See search and backend limitations |
| `handoffs` | Save and retrieve portable agent task briefings | CLI, MCP | [Handoff format](api-spec/handoff.md) | [Agent handoffs](guides/agent-handoffs.md) | Local store permissions apply |
| `replication` | Replicate data between Thingd instances | REST | [Replication](api-spec/replication.md) | — | See replication prerequisites |
| `scheduling` | Schedule recurring work | SDK, MCP | [Scheduler](api-spec/scheduler.md) | [Scheduler recipes](guides/scheduler-recipes.md) | See scheduler requirements |
| `thingdb` | Use the standalone keyspace engine | Rust, SDK | [ThingDB](api-spec/thingdb.md) | [Storage backends](storage-backends.md) | Durable backend integration is experimental |

For command syntax, see the [CLI reference](cli-reference.md). For runtime and
backend choices, see [Storage backends](storage-backends.md).
