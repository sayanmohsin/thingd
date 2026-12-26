# @thingd/client

Zero-dependency HTTP client for thingd — works in **browsers**, Cloudflare Workers, AWS Lambda, Bun, Deno, and Node.js 18+.

For mobile and web application backends, use `createThingdAppClient` rather
than the raw `ThingdClient` shown below. The raw client is for operator/runtime
access to a Thingd REST endpoint; it must not receive a Cloud CLI token, secret
project API key, or engine runtime token in an Expo or browser bundle.

```ts
import { ThingdClient } from "@thingd/client";

const client = new ThingdClient({
  url: "https://api.thingd.cloud",
  authToken: "md_pk_...",
});

await client.put("notes", { id: "1", text: "Hello world" });
const note = await client.get("notes", "1");
```

## Why this package?

`@thingd/client` is a **pure fetch-based** client with zero runtime dependencies (~5KB). Use it when you need to call the thingd REST API from environments where Node.js packages aren't available or desirable.

## Install

```bash
npm install @thingd/client
```

## Usage

Connect to any thingd instance — local sidecar, Docker, or thingd.cloud. A
local runtime token and a Cloud project API key are both sent as Bearer
credentials, but they are issued and managed by different systems:

```ts
const client = new ThingdClient({
  url: "http://localhost:8757",             // local sidecar
  // url: "https://api.thingd.cloud",       // thingd.cloud
  authToken: "your-api-key",
});
```

### Mobile and web app backends

Use the app client for a project-user backend. It works with browsers,
React Native/Expo, Node.js, and other runtimes with `fetch`:

```ts
import { createThingdAppClient } from "@thingd/client";

const app = createThingdAppClient({
  baseUrl: "https://api.thingd.cloud",
  publishableKey: "pk_...",
  expectedIdentity: { projectId: "...", appId: "...", instanceId: "..." },
});

await app.auth.signUp({ email, password, name });
const profile = await app.actions.invoke("createProfile", { timezone: "UTC" }, {
  idempotencyKey: "profile:create:user-1",
});
const sessions = await app.objects.list("workout_sessions", { limit: 100 });
```

The publishable key is safe for app bundles. Do not use a secret Cloud API key
or engine runtime token in a browser or mobile application. See the public
[app backend contract](https://sayanmohsin.github.io/thingd/app-backend) and
[Nice Rep mobile setup](https://sayanmohsin.github.io/thingd/nice-rep).

`actions` is the canonical app API. `functions` remains available as a
deprecated compatibility alias for existing clients; both APIs invoke the
same published action routes.

`app.objects.list(collection, { limit, offset })` performs an exact, paginated
collection read through the published app policy. Ownership and readable-field
projection are enforced by the hosted service. Use `app.search(query, options)`
for full-text retrieval, not as a substitute for listing history or records.

`expectedIdentity` is optional. When set, `app.manifest()` checks the returned
project, app, and instance IDs before the app proceeds. `app.actions.getUsage(name)`
returns the authenticated user's configured lifetime limit, successful uses,
and remaining uses; it does not reserve quota for a later invocation.

Failures are `ThingdAppError` values with `status`, stable `code`, safe
`message`, optional `requestId`, and optional sanitized `details`. The client
reads request IDs from the response body or `X-Request-Id` and accepts the
legacy string-valued `error` envelope during Cloud rollout.

### Objects

```ts
await client.put("users", { id: "user-1", name: "Alice" });
const user = await client.get("users", "user-1");
const deleted = await client.delete("users", "user-1");
const users = await client.listObjects("users", {
  filter: { role: "admin" },
  sortBy: { field: "created_at", direction: "desc" },
  limit: 10,
});
```

### Search

```ts
const results = await client.search("alice", {
  collections: ["users", "notes"],
  limit: 5,
});
```

### Events

```ts
await client.events.append("audit", {
  type: "user.login",
  text: "Alice logged in",
});
const events = await client.events.list("audit", { limit: 10 });
const page = await client.events.listPage("audit", { limit: 100 });
if (page.hasMore && page.nextCursor) {
  const nextPage = await client.events.listPage("audit", {
    limit: 100,
    cursor: page.nextCursor,
  });
  console.log(nextPage.events);
}
```

Use `client.atomicWrite` to commit conditional object changes and events in one
request. A lost response has an unknown outcome. See the
[atomic write guide](https://engine.thingd.cloud/guides/atomic-writes) for
receipt and retry guidance.

### Queues

```ts
await client.queue("email").push(
  { to: "alice@example.com" },
  { idempotencyKey: "email:user-1", maxAttempts: 3 }
);

const job = await client.queue("email").claim({ leaseMs: 30_000 });
if (job) {
  if (!job.leaseId) throw new Error("Lease-safe acknowledgement unavailable");
  const result = await client.queue("email").ack(job.id, job.leaseId);
  if (!result.ok) throw new Error(result.reason);
}

const jobs = await client.queue("email").claimMany(64, { leaseMs: 30_000 });
for (const job of jobs) {
  if (!job.leaseId) throw new Error("Lease-safe acknowledgement unavailable");
  await processEmail(job.payload);
  const result = await client.queue("email").ack(job.id, job.leaseId);
  if (!result.ok) throw new Error(result.reason);
}
```

To retry a failed job, call `nack(job.id, { leaseId: job.leaseId, delayMs })`.
ID-only and batch acknowledgements do not fence stale claims. Handlers should
tolerate duplicate delivery.

### Links

```ts
await client.links.create("users/alice", "authored", "notes/1");
const neighbors = await client.links.neighbors("users/alice", "Outgoing");
```

### Aggregation

```ts
const count = await client.aggregate.count("sales", {
  groupBy: "region",
});
const revenue = await client.aggregate.sum("sales", "amount");
```

### NLQ (Natural Language Query)

```ts
const result = await client.nlq.query("What were total sales by region?");
```

## API

| Method | Description |
|--------|-------------|
| `put(collection, object)` | Create or replace an object |
| `get(collection, id)` | Get an object by ID |
| `delete(collection, id)` | Delete an object |
| `listObjects(collection, opts)` | List/filter/sort objects |
| `search(query, opts)` | Full-text search |
| `events.append(stream, event)` | Append an event |
| `events.list(stream?, opts)` | List events |
| `events.listPage(stream, opts)` | Page newest events with a cursor and `hasMore` |
| `queue(name).push(payload, opts)` | Push a queue job |
| `queue(name).claim(opts)` | Claim a job |
| `queue(name).claimMany(limit, opts)` | Atomically claim up to 1000 jobs |
| `queue(name).ack(jobId, leaseId)` | Acknowledge the current claim |
| `queue(name).ackMany(jobIds)` | Atomically acknowledge up to 1000 jobs without lease fencing |
| `queue(name).nack(jobId, opts)` | Nack a job |
| `links.create(from, type, to)` | Create a graph link |
| `links.neighbors(ref, dir)` | Get linked references |
| `aggregate.count/sum/avg/min/max` | Aggregation queries |
| `timeseries(collection, opts)` | Time-bucketed aggregation |
| `schema(collection?)` | Reflect collection schema |
| `nlq.query(question)` | Natural language query |
| `listCollections()` | List all collections |
| `listStreams()` | List all event streams |
| `listQueues()` | List all queues |
| `close()` | Clean up |

## thingd.cloud

Connect to thingd Cloud using a project-scoped API key:

```ts
const client = new ThingdClient({
  url: "https://api.thingd.cloud",
  authToken: "md_pk_...",
});
```

## License

Apache-2.0
