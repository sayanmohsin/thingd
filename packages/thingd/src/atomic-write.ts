import type {
  AtomicWriteRequest,
  AtomicWriteResult,
  StoredMemoryEvent,
  StoredMemoryObject,
} from "./types.js";

type WireResult = {
  objects: Array<{
    key: { collection: string; id: string };
    body: string;
    version: number;
    createdAt: string;
    updatedAt: string;
  }>;
  deleted: Array<{ collection: string; id: string }>;
  events: Array<{
    stream: string;
    eventType: string;
    body: string;
    sequence: number;
    createdAt: string;
    idempotencyKey: string;
  }>;
};

/** Encode the engine response for REST and MCP servers. */
export function encodeAtomicWriteResult(result: AtomicWriteResult): WireResult {
  return {
    objects: result.objects.map(({ collection, id, version, createdAt, updatedAt, ...body }) => ({
      key: { collection, id },
      body: JSON.stringify({ ...body, id }),
      version,
      createdAt,
      updatedAt,
    })),
    deleted: result.deleted,
    events: result.events.map(
      ({ stream, type, sequence, createdAt, idempotencyKey, id: _id, ...body }) => ({
        stream,
        eventType: type,
        body: JSON.stringify(body),
        sequence,
        createdAt,
        idempotencyKey: idempotencyKey ?? "",
      })
    ),
  };
}

/** Convert the engine response shared by native, REST and MCP transports. */
export function decodeAtomicWriteResult(result: WireResult): AtomicWriteResult {
  return {
    objects: result.objects.map((object) => ({
      ...JSON.parse(object.body),
      ...object.key,
      version: object.version,
      createdAt: object.createdAt,
      updatedAt: object.updatedAt,
    })),
    deleted: result.deleted,
    events: result.events.map((event) => ({
      ...JSON.parse(event.body),
      type: event.eventType,
      stream: event.stream,
      id: String(event.sequence),
      sequence: event.sequence,
      createdAt: event.createdAt,
      ...(event.idempotencyKey ? { idempotencyKey: event.idempotencyKey } : {}),
    })),
  };
}

/** Prepare a memory transaction without changing the store. */
export function prepareAtomicWrite(
  request: AtomicWriteRequest,
  read: (collection: string, id: string) => StoredMemoryObject | undefined,
  hasEventKey: (stream: string, key: string) => boolean,
  sequence: (stream: string) => number
): AtomicWriteResult {
  const { writes = [], deletes = [], events = [] } = request;
  const count = writes.length + deletes.length + events.length;
  if (count < 1 || count > 1000) {
    throw new Error("Atomic write must contain 1 to 1000 items");
  }
  const keys = new Set<string>();
  for (const item of [
    ...writes,
    ...deletes.map((item) => ({ ...item.key, expectedVersion: item.expectedVersion })),
  ]) {
    const key = JSON.stringify([item.collection, item.id]);
    if (
      !item.collection ||
      item.collection.startsWith("__thingd") ||
      !item.id ||
      keys.has(key) ||
      !Number.isSafeInteger(item.expectedVersion) ||
      item.expectedVersion < 0
    ) {
      throw new Error("Invalid or duplicate atomic object key or version");
    }
    keys.add(key);
    const actual = read(item.collection, item.id)?.version ?? 0;
    if (actual !== item.expectedVersion) {
      throw new Error("Conflict: atomic object version mismatch");
    }
  }
  if (deletes.some((item) => item.expectedVersion === 0)) {
    throw new Error("A deletion requires an existing version");
  }
  const eventKeys = new Set<string>();
  for (const event of events) {
    if (
      !event.stream ||
      event.stream.startsWith("__thingd") ||
      !event.type ||
      !event.body ||
      typeof event.body !== "object" ||
      Array.isArray(event.body)
    ) {
      throw new Error("Invalid atomic event");
    }
    if (event.idempotencyKey) {
      const key = JSON.stringify([event.stream, event.idempotencyKey]);
      if (eventKeys.has(key) || hasEventKey(event.stream, event.idempotencyKey)) {
        throw new Error("Conflict: event idempotency key already exists");
      }
      eventKeys.add(key);
    }
  }
  for (const write of writes) {
    if (!write.body || typeof write.body !== "object" || Array.isArray(write.body)) {
      throw new Error("Invalid atomic object body");
    }
  }
  const now = new Date().toISOString();
  const objects: StoredMemoryObject[] = writes.map((write) => ({
    ...write.body,
    id: write.id,
    collection: write.collection,
    version: write.expectedVersion + 1,
    createdAt: read(write.collection, write.id)?.createdAt ?? now,
    updatedAt: now,
  }));
  const storedEvents: StoredMemoryEvent[] = events.map((event) => {
    const next = sequence(event.stream);
    return {
      ...event.body,
      type: event.type,
      stream: event.stream,
      id: String(next),
      sequence: next,
      createdAt: now,
      ...(event.idempotencyKey ? { idempotencyKey: event.idempotencyKey } : {}),
    };
  });
  return { objects, deleted: deletes.map((item) => item.key), events: storedEvents };
}
