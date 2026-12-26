# @thingd/sdk

[![npm](https://img.shields.io/npm/v/@thingd/sdk?label=@thingd/sdk&logo=npm&color=ff6a00)](https://www.npmjs.com/package/@thingd/sdk)

Node.js and Bun 1.5 SDK for [thingd](https://github.com/sayanmohsin/thingd) — a fast object-first data engine for applications and AI agents. Bun 1.5 can use the in-process Rust native driver on supported platforms.

## Install

```bash
npm install @thingd/sdk
```

## Quick start

```typescript
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open();
await db.put("notes", { id: "hello", text: "Hello world" });
const obj = await db.get("notes", "hello");
console.log(obj); // { id: "hello", text: "Hello world", collection: "notes", version: 1, ... }
```

## Bun 1.5 native runtime

Bun 1.5 can use the same SDK package and run the Rust engine in process through
the native Node-API addon. Select the `native` driver for durable local storage:

```ts
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open({ driver: "native", path: "./data/thingd" });
await db.put("notes", { id: "bun", text: "Stored by Thingd's Rust engine." });
console.log(await db.get("notes", "bun"));
await db.close();
```

See the [Bun native SDK guide](https://github.com/sayanmohsin/thingd/blob/development/docs/bun-native.md)
for Bun checks, tests, and the AOT example.

### Optional native storage encryption

Native persistent storage accepts a 64-character hexadecimal representation of
a 32-byte encryption key:

```typescript
const db = await ThingD.open({
  driver: "native",
  path: "./thingd-data",
  encryption: { key: process.env.THINGD_ENCRYPTION_KEY },
});
```

The key is required every time an encrypted database is reopened. Memory and
cloud drivers reject this local option. Do not commit keys or put them in MCP
configuration; inject them through the deployment environment. Storage
encryption does not change object, event, queue, graph, vector, search, REST,
or MCP APIs.

Native persistence uses RocksDB by default. The experimental Rust-native
ThingDB backend can be selected with `THINGD_STORAGE_BACKEND=thingdb`; it uses
a separate format and requires logical repack when changing an existing store.
For disposable Node.js memory mode, `ThingD.open(":memory:")` uses ThingDB RAM
when the native addon is available; the explicit `memory` subpath remains the
portable TypeScript/reference implementation. ThingDB RAM is the full
process-local Thingd database; for a smaller TTL/LRU key/value cache, use the
separate ThingDB cache API. Both modes lose data when the process exits.

## Subpath imports

```typescript
// Full SDK (Node.js and Bun 1.5: MCP + REST + stores + native binding)
import { ThingD } from "@thingd/sdk";

// Lightweight HTTP client (Node.js + Bun, works in browsers via @thingd/client)
import { openThingD, HttpThingStore } from "@thingd/sdk/client";

// Pure in-memory store (browser + Node.js + Bun)
import { openMemoryThingD, InMemoryThingStore } from "@thingd/sdk/memory";

// Types only (for type-safe dependency injection)
import type { ThingDConnection } from "@thingd/sdk/types";
```

## Atomic writes and listeners

Use `db.atomicWrite` to commit conditional object changes and events together.
Include a create-only receipt when a lost response could make a retry ambiguous.
`listenEvents` follows a stream using caller-managed checkpoints, and
`runQueueWorker` settles jobs with their lease IDs. See the
[atomic write guide](https://engine.thingd.cloud/guides/atomic-writes) and
[queue guide](https://engine.thingd.cloud/guides/queues) for examples and recovery
semantics.

## Newest-first event paging

Use `events.listPage` to read a bounded newest-first page and continue with its
opaque cursor. A traversal keeps the high-water sequence captured by its first
request, so events appended later appear in a new traversal.

```ts
const firstPage = await db.events.listPage("audit", { limit: 100 });
if (firstPage.hasMore && firstPage.nextCursor) {
  const nextPage = await db.events.listPage("audit", {
    limit: 100,
    cursor: firstPage.nextCursor,
  });
  console.log(nextPage.events);
}
```

## Browser / Edge

For browser, Cloudflare Workers, and other edge runtimes, use the standalone
`@thingd/client` package — a zero-dependency REST client:

```bash
npm install @thingd/client
```

```ts
import { ThingdClient } from "@thingd/client";

const db = new ThingdClient({
  url: "https://api.thingd.cloud",
  authToken: "sk-...",
});
```

Or use the subpath import (works in Node.js and Bun, bundled for browser):

```ts
import { HttpThingStore } from "@thingd/sdk/client";
const store = await HttpThingStore.open({
  url: "http://localhost:8757",
  authToken: process.env.THINGD_AUTH_TOKEN,
});
```

## API

Full reference: [docs/api-spec/](https://github.com/sayanmohsin/thingd/tree/main/docs/api-spec)
