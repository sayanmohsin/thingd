# Quickstart — your first Thingd application

Store and search your first objects with the Node.js SDK, then choose whether to
persist your data, use the CLI, or connect an AI agent. The first example uses
disposable memory and does not need a server.

Bun 1.5 can use the same SDK with the in-process Rust native driver. See the
[Bun native SDK guide](./bun-native.md) for a Bun-first setup and AOT example.

## Choose your starting point

- **Build with Node.js:** follow the SDK example below.
- **Run a server:** see the [Docker runtime guide](./docker-runtime.md).
- **Connect an AI agent:** see [agent setup](./agent-setup.md).

## 1. Install the SDK {#_1-install}

Requires Node.js >= 24.0.0.

```bash
npm install @thingd/sdk
```

## 2. Put your first object

Save the following as `quickstart.mjs` in the same directory:

```js
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open({ driver: "memory" });

// Store a JSON object — no schema required
await db.put("notes", {
  id: "hello-world",
  text: "My first thingd object",
  tags: ["demo", "quickstart"],
});

// Read it back
const note = await db.get("notes", "hello-world");
console.log(note);

// Full-text search
const hits = await db.search("hello", { collections: ["notes"] });
console.log(hits);

// Append an event
await db.events.append("audit:notes", {
  type: "note.created",
  text: "hello-world was created",
});
const eventPage = await db.events.listPage("audit:notes", { limit: 20 });
console.log(eventPage.events, eventPage.hasMore);

// Enqueue a background job
await db.queue("index").push(
  { noteId: "hello-world" },
  { idempotencyKey: "index:hello-world", maxAttempts: 3 }
);

await db.close();
```

Run it with `node quickstart.mjs`. You should see the saved note and search results containing it (the exact output includes additional fields).

To follow a stream, use the SDK's polling listener:

```ts
import { listenEvents } from "@thingd/sdk";

const controller = new AbortController();
for await (const event of listenEvents(db.events, "audit:notes", {
  fromSequence: lastProcessedSequence,
  signal: controller.signal,
})) {
  await processEvent(event);
  // Persist event.sequence only after processing succeeds.
}
```

For an object change and event that must succeed together, use an atomic write.

```ts
await db.atomicWrite({
  writes: [{ collection: "notes", id: "n2", body: { text: "Hello" }, expectedVersion: 0 }],
  events: [{ stream: "notes", type: "note.created", body: { noteId: "n2" } }],
});
```

An expected version of zero creates an object only if it is absent. A conflict
leaves all mutations and events unchanged. Include a create-only receipt object
when retries must be resolved after a lost response. See the
[atomic write contract](api-spec/rest-api.md#post-v1-transactions-atomic-conditional-mutations-and-events).

The listener polls for events after the given sequence. It stops when aborted
and propagates read errors. The caller owns checkpoint storage and must handle
repeated events after a restart.

That's object storage, search, events, and queues in one script.
The explicit `memory` driver is the portable TypeScript/reference store. In
Node.js, `ThingD.open(":memory:")` uses the ThingDB RAM engine when the native
addon is available and never creates durable files; data is lost on process
exit.
For direct Rust usage, see the [standalone ThingDB API contract](./api-spec/thingdb.md).

## 3. Optional: persist data and use the CLI {#_3-try-persistent-storage-and-the-cli}

The example above uses process-local memory, so the CLI cannot see its data.
To share a local database, install the CLI and change the `ThingD.open` line in
`quickstart.mjs` to use the native driver:

```bash
npm install -g @thingd/cli
```

```js
const db = await ThingD.open({ driver: "native", path: "./thingd-data" });
```

Run `node quickstart.mjs` again and wait for it to close the database. Then run
the CLI from the same directory, pointing it at the same path:

```bash
export THINGD_PATH="$(pwd)/thingd-data"
thingd objects list notes
```

The output should include `hello-world`. Close one process before opening the
same local database in another. The CLI defaults to `~/.thingd/data.db` when
no path is specified; see [storage backends](./storage-backends.md) for driver
and durability details.

For optional native encryption, see the [security guide](./security.md). The
encryption key must be supplied whenever an encrypted database is reopened.

The CLI gives you the same primitives from the terminal:

```bash
# Show engine status
thingd status

# Search across all collections
thingd search "hello"

# List objects in a collection
thingd objects list notes

# Show queue state
thingd queues
```

```bash
# Launch the interactive inspector dashboard
thingd dashboard
```

Opens a dark-mode browser dashboard at `http://localhost:8758`. Browse collections, event streams, search queries, and queue jobs interactively.

### Optional schema files

For an explicit, version-controlled data contract, add a `schema.thingd` file
and validate it before committing:

```bash
thingd schema check schema.thingd
```

Schema files are optional; the normal object API remains schemaless. See the
[schema files guide](/schema) for syntax and the current validation boundary.

## 4. Optional: connect your editor (MCP) {#_4-connect-your-editor-mcp}

The Node MCP server and Rust sidecar expose tools for working with your data.
Connect your editor to search, read, write, and queue data from your agent.
These instructions use the CLI installed in the previous section; see the
[MCP reference](./api-spec/mcp-tools.md) for the tools available in each server.

If the native database is encrypted, configure `THINGD_ENCRYPTION_KEY` in the
host process before starting MCP. The editor's MCP configuration and tool calls
remain unchanged, and the editor never receives the database key.

### Cursor

Run:

```bash
thingd install
```

Copy the printed Cursor MCP JSON block into **Settings → Features → MCP**.

Or add it manually:

| Field | Value |
|---|---|
| Name | `thingd` |
| Type | `command` |
| Command | `thingd mcp --driver native` |

### Claude Desktop

`thingd install` writes the config automatically on macOS. For manual entry:

```json
{
  "mcpServers": {
    "thingd": {
      "command": "thingd",
      "args": ["mcp", "--driver", "native"]
    }
  }
}
```

### VS Code (GitHub Copilot / Cline)

In `.vscode/mcp.json` at your project root:

```json
{
  "servers": {
    "thingd": {
      "type": "stdio",
      "command": "thingd",
      "args": ["mcp", "--driver", "native"]
    }
  }
}
```

### Verify

```bash
thingd doctor
```

The diagnostic reports the Node version, the selected driver and local path, or remote connectivity when configured. Check your editor’s MCP status separately to confirm that it connected.

Once connected to the Node MCP server, your agent can use tools for search, objects, events, queues, links, aggregation, schema, vectors, indexing, scheduling, and discovery.

**Example: agent searches before writing**

```json
// thing_search
{ "query": "auth middleware refactor", "collections": ["tasks"] }

// → found existing task
// → thing_put to update instead of duplicating
```

Full tool reference: [api-spec/mcp-tools.md](./api-spec/mcp-tools.md)

### thingd Cloud

Prefer hosted? [thingd Cloud](https://thingd.cloud) runs thingd for you — managed MCP endpoint, API keys, team dashboard, and backups.

See [agent setup](./agent-setup.md) for connection instructions.

For a React Native or Expo application that does not need a custom API server,
follow the [Nice Rep CLI-first mobile setup](./nice-rep.md). It covers the
declarative app definition, `schema.thingd`, Publish lifecycle, publishable-key
configuration, and the `createThingdAppClient` flow.

## Troubleshooting

- **Node version or command not found:** run `node --version` and check that the global npm bin directory is on your PATH. The SDK requires Node.js 24 or newer.
- **Native addon unavailable:** run `thingd doctor --driver native` and check its addon output. See [storage backends](./storage-backends.md) for native and portable options.
- **Objects missing in the CLI:** the memory example disappears when its process exits. For a persistent database, check that the SDK and CLI use the same absolute path and that the SDK process has closed it.
- **Editor cannot connect:** run `thingd doctor`, check the command and path in your editor’s MCP configuration, then restart the editor. See [MCP setup](./mcp-server.md) for more connection options.

## 5. Optional: secure your deployment {#_5-secure-your-deployment-optional}

```bash
# Set an auth token
export THINGD_AUTH_TOKEN="$(openssl rand -hex 32)"

# Create a backup
thingd backup --out ./backups/thingd-$(date +%Y-%m-%d).db

# Check database integrity
thingd db integrity
```

See [Security](./security.md) and [Operations](./operations.md) for full documentation.

## What's next

- **Why thingd?** — the full rationale: [why-thingd.md](./why-thingd.md)
- **Queue deep dive** — durable background jobs: [guides/queues.md](./guides/queues.md)
- **Why agents use thingd** — agent value proposition: [why-agents.md](./why-agents.md)
- **Mobile app backend** — CLI-first Expo setup: [nice-rep.md](./nice-rep.md)
- **Agent patterns** — scheduler, multi-agent blackboard, search-before-put: [agent-patterns.md](./agent-patterns.md)
- **MCP server** — hardening, bridge mode, env reference: [mcp-server.md](./mcp-server.md)
- **API spec** — REST and MCP reference: [api-spec/](./api-spec/)
- **thingd Cloud** — managed hosting: [thingd.cloud](https://thingd.cloud)
