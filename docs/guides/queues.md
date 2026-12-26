# Queue Deep Dive — Durable Background Jobs

thingd queues provide at-least-once background job processing with leases,
retries, delays, idempotency keys, and dead-letter handling.

---

## Why queues

You need queues when:

- Processing a user action triggers slow side effects (embedding, indexing, email)
- A background job may fail and needs retry with backoff
- Multiple workers coordinate on the same workload
- You want to decouple request handling from async processing

thingd queues are built into the engine — no Redis, no SQS, no sidekiq.

---

## Push a job

Every queue is a named collection of jobs. Push a job with a payload:

```bash
thingd queues push embed --payload '{ "docId": "doc-1" }'
```

Or with the Node.js SDK:

```ts
const db = await ThingD.open({ driver: "native" });

await db.queue("embed").push(
  { docId: "doc-1", source: "upload" },
  { idempotencyKey: "embed:doc-1:v1", maxAttempts: 3 }
);
```

### Idempotency key

The `idempotencyKey` ensures the same job isn't pushed twice. If a push
succeeds but the client times out before receiving the response, retrying
with the same key returns the existing job instead of creating a duplicate.
The key is scoped to the queue and remains reserved while that job is retained,
including after it has completed or moved to the dead-letter queue. A retry does
not change the existing payload, lease, or status.

### Delayed jobs

Set `delayMs` to schedule a job for later:

```ts
await db.queue("email").push(
  { to: "user@example.com", template: "welcome" },
  { delayMs: 3_600_000 }
);
```

---

## Claim and process

Workers claim a batch of jobs. Each claimed job gets a lease — other workers
won't see it until the lease expires.

```bash
thingd queues claim embed --lease-ms 30000
```

```ts
const queue = db.queue("embed");
const jobs = await queue.claimMany(5, { leaseMs: 30_000 });

for (const job of jobs) {
  if (!job.leaseId) throw new Error("Lease-safe acknowledgement unavailable");
  try {
    await processJob(job.payload);
  } catch {
    // Mark failed (will retry).
    const rejected = await queue.nack(job.id, { leaseId: job.leaseId });
    if (!rejected.ok) throw new Error(`Reject failed: ${rejected.reason}`);
    continue;
  }
  const completed = await queue.ack(job.id, job.leaseId);
  if (!completed.ok) throw new Error(`Acknowledgement failed: ${completed.reason}`);
}
```

### Leases

When a job is claimed, it gets a lease duration (default 30 seconds). The
worker must ack or nack before the lease expires. If the worker crashes, the
lease expires and the job becomes available for other workers.

Use the returned `leaseId` when acknowledging or rejecting a job. The store
rejects a lease that has expired or has been replaced by another claim.
ID-only acknowledgement remains available for compatibility and cannot
distinguish an old worker from a newer claim. Handlers should be idempotent
because jobs can be processed more than once.

The SDK also provides `runQueueWorker` to poll a queue, run an async handler
and acknowledge with the claim's lease ID:

```ts
import { runQueueWorker } from "@thingd/sdk";

const controller = new AbortController();
await runQueueWorker(db.queue("embed"), async (job) => {
  await processJob(job.payload);
}, { signal: controller.signal });
```

Handler failures reject the job for retry. Queue errors and stale lease results
stop the worker. Aborting stops polling after any current handler finishes.
For the browser-compatible store, pass `{ store, name: "embed" }` as the
first argument instead of a queue facade.

Choose a lease duration long enough for the handler. The CLI's ID-only
acknowledgement does not fence stale claims. Use the SDK, REST or MCP lease ID
for workers that must safely settle a claim.

---

## Ack and nack

| Action | Behavior |
|---|---|
| `ack` | Mark job as completed. Removed from the active queue. |
| `nack` | Mark job as failed. Increments attempt count. If attempts < max, requeues with optional delay. If attempts >= max, moves to dead-letter queue. |

```ts
// These are alternative outcomes for a claimed job with a lease ID.
const queue = db.queue("embed");
if (!job.leaseId) throw new Error("Lease-safe acknowledgement unavailable");
const completed = await queue.ack(job.id, job.leaseId);
if (!completed.ok) throw new Error(completed.reason);

// On failure, use instead
// await queue.nack(job.id, { leaseId: job.leaseId, delayMs: 10_000 });
```

### Retry behavior

| Attempt | Default behavior |
|---|---|
| 1 | Job processed normally |
| 2 | Failed — nack with no delay → immediate retry |
| 3 | Failed — reaches maxAttempts → dead-letter |
| ... | If maxAttempts > 3, continues until exhausted |

Set `maxAttempts` per job (default 3). Once exhausted, the job moves to the
dead-letter queue and requires manual intervention.

---

## Dead-letter queue

Jobs that exceed `maxAttempts` land in the dead-letter queue. Inspect them:

```bash
thingd queues dead embed
```

A dead-letter queue is a queue of last resort — you must review and decide
what to do with each job (re-queue, discard, or investigate).

---

## Monitor queues

List all queues:

```bash
thingd queues
```

```txt
Queue        Active   Dead   Last push
──────────── ─────── ────── ────────────────
embed        3        1      2 minutes ago
email        0        0      1 hour ago
index        12       0      30 seconds ago
```

Or via SDK:

```ts
const queues = await db.listQueues();
console.log(queues);

const activeCount = await db.countActiveJobs("embed");
const deadCount = await db.countDeadJobs("embed");
```

The [dashboard](../quickstart.md#3-try-the-cli) (`thingd dashboard`) also shows
queue state in real time.

---

## CLI reference

| Command | Description |
|---|---|
| `thingd queues push <name> --payload '<json>'` | Push a job |
| `thingd queues claim <name> [--lease-ms <n>]` | Claim a job |
| `thingd queues ack <name> <id>` | Complete a job without lease fencing |
| `thingd queues nack <name> <id>` | Retry a job without lease fencing |
| `thingd queues list <name>` | List active jobs |
| `thingd queues dead <name>` | List dead-letter jobs |
| `thingd queues list-all` | List all queues |

---

## SDK reference

See [api-spec/rest-api.md#queue](../api-spec/rest-api.md#queue) for the full
REST endpoint reference and [api-spec/mcp-tools.md](../api-spec/mcp-tools.md)
for MCP tool schemas.

## Next steps

- [Architecture: queues](../architecture.md) — how queuing works in the engine
- [Agent patterns: scheduler](../agent-patterns.md) — recurring jobs without cron
- [Operations: queue recovery](../operations.md) — maintenance and recovery
