# Atomic writes and event listeners

Use an atomic write when an object change and its event must commit together.
The storage adapter checks all conditions before committing any part of the
request. Unsupported adapters fail closed.

## Commit a change and event

```ts
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open({ driver: "native", path: "./thingd-data" });
await db.atomicWrite({
  writes: [
    { collection: "orders", id: "o1", body: { status: "new" }, expectedVersion: 0 },
    { collection: "receipts", id: "create-o1", body: { orderId: "o1" }, expectedVersion: 0 },
  ],
  events: [
    { stream: "orders", type: "order.created", body: { orderId: "o1" }, idempotencyKey: "create-o1" },
  ],
});
await db.close();
```

`expectedVersion: 0` creates only when the object is absent. For updates, pass
the current version. A deletion uses
`{ key: { collection: "orders", id: "o1" }, expectedVersion: 1 }` in `deletes`.
The combined request is limited to 1,000 writes, deletions and events.
Conflicts leave the whole request unchanged.

A lost response leaves the outcome unknown. Read the create-only receipt and
verify it matches the original request before retrying. External side effects
need their own deduplication. Reusing an event idempotency key in the same stream
causes an atomic write to conflict while the key is retained.

## Follow events

```ts
import { listenEvents, ThingD } from "@thingd/sdk";

const db = await ThingD.open({ driver: "native", path: "./thingd-data" });
const controller = new AbortController();

try {
  for await (const event of listenEvents(db.events, "orders", {
    fromSequence: lastProcessedSequence,
    signal: controller.signal,
  })) {
    await processEvent(event);
    await saveCheckpoint(event.sequence);
  }
} finally {
  await db.close();
}
```

The listener polls forward and propagates read errors. Store the checkpoint
after successful processing and make the handler safe to repeat after a crash.
Each consumer owns its checkpoint. Retention can remove older events, so define
how to recover when a checkpoint falls outside the retained history.

## Other interfaces

The [REST endpoint](../api-spec/rest-api.md#post-v1-transactions-atomic-conditional-mutations-and-events)
and MCP tool `thing_atomic_write` accept the same request. The CLI accepts a
JSON file with `thingd atomic-write --file request.json`. For queue-based work,
see the [queue guide](./queues.md) for lease-safe acknowledgements and
`runQueueWorker`.
