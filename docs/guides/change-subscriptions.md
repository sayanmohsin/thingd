# Change subscriptions

Thingd can retain committed object changes and appended events in a shared
database journal. Capture is disabled by default. Enable it explicitly before
subscribing. The journal applies to future writes and does not backfill history.

## Enable capture

For a sidecar, set `THINGD_CHANGE_RETENTION_GROUPS` to a number from 1 to
100000. The setting is applied when each database opens and is persisted in
that database. Setting it to `0` disables capture and removes retained groups.
Omitting the setting leaves the database's existing configuration unchanged.
For embedded Rust use `ThingStore::configure_changes(Some(1000))` or
`configure_changes(None)` to disable it. The Node SDK exposes
`db.changes.configure(1000)` for native and memory stores. Configure HTTP
databases on the server.

Retention counts transaction groups, not bytes or elapsed time. Large writes
and object bodies increase storage usage. Shrinking retention can invalidate
existing cursors. Disabling and re-enabling capture creates a new generation.

## Subscribe

```ts
const controller = new AbortController();
for await (const frame of client.changes.subscribe({
  collection: "orders",
  stream: "order-events",
  signal: controller.signal,
})) {
  if (frame.type === "snapshotStart") clearLocalView();
  if (frame.type === "snapshot") applySnapshotPage(frame.objects);
  if (frame.type === "changes") applyTransaction(frame.group.changes);
  if (frame.type === "checkpoint") saveCursor(frame.cursor);
  if (frame.type === "changes") saveCursor(frame.group.cursor);
}
```

The HTTP browser client and Node SDK expose `changes.subscribe`. Supply a
`collection`, a `stream`, or both. Names match exactly. A new collection
subscription receives a snapshot start, pages of objects, then a checkpoint.
The snapshot and cursor are captured under the same engine lock. The server
currently materializes the selected collection in memory before sending pages
of 100 objects. Size collections and server memory accordingly. A stream-only
subscription starts at the current head. Supply a saved `cursor` to replay
instead of taking a snapshot.

The sidecar splits large snapshot pages and transaction groups into SSE
`fragment` frames. Each fragment contains `kind`, `part`, and `last` fields.
Concatenate `part` strings through the final fragment, then parse the result as
the original JSON payload. Only the final fragment carries the transaction's
event ID. The SDK performs this assembly before yielding a page or group.
Discard incomplete fragments on disconnect and resume from the last delivered
cursor.

Objects use the engine wire representation with a `key` and serialized JSON
`body`. Events have `stream`, `eventType`, serialized `body`, and
`sequence`. Decode the body with `JSON.parse` as needed. A delete contains
the object key. A change group contains the matching changes from one atomic
commit. Consumers should apply the group together and save its cursor only
after processing it. Reconnection can deliver duplicates. A checkpoint can
also advance past changes outside the subscription scope.

The HTTP client reconnects after transport failures. An expired cursor raises
`ChangeFeedResetError`; discard the old cursor and start a fresh collection
snapshot. Stream-only consumers must reconcile against their own durable state.
Keep a cursor scoped to the same database and subscription. Native SDK
subscriptions use in-process wakeups and periodically check the journal as a
fallback. The sidecar wakes subscribers after successful write requests and
checks the journal periodically for other writes.

Rust applications can obtain a `ThingStore::change_notifier` handle, read its
revision before calling `read_changes`, and wait on that revision when the
feed is caught up. The handle can be used outside the engine lock. A timeout
or coalesced wakeup should always be followed by another journal read.

## Boundaries

The sidecar uses the existing authentication and tenant routing. Internal
collections and streams beginning with `__thingd` cannot be subscribed to.
Give access only to callers authorized to read the selected data. Run one
shared Thingd server for multiple application processes. Opening the same
database directory from multiple independent writers is unsupported.

The retained journal is included in physical backups and encryption-key
migration. A restored database may contain older cursors; reconcile consumers
when restoring a backup. This feed does not replace replication or backups.
The journal uses reserved keys in the existing default keyspace, so enabling it
does not add a RocksDB column family. Older versions do not consume or maintain
the journal. Disable capture before downgrading and start a new generation
after upgrading again to avoid replaying an incomplete history.
The older `/v1/events/subscribe` endpoint uses stream sequences and cannot
detect retention gaps. Use `/v1/changes/subscribe` for retained cursors and
object changes.
