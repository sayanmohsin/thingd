/** A position in a retained Thingd change feed. */
export type ChangeCursor = { generation: string; position: number };
/** The committed Rust object representation on the wire. */
export type ChangeObject = {
  key: { collection: string; id: string };
  body: string;
  version: number;
  createdAt: string;
  updatedAt: string;
  vector?: number[];
};
/** Changes from one committed transaction. */
export type StoreChange =
  | { type: "objectUpsert"; object: ChangeObject }
  | { type: "objectDelete"; key: { collection: string; id: string } }
  | {
      type: "eventAppend";
      event: {
        stream: string;
        eventType: string;
        body: string;
        sequence: number;
        createdAt: string;
        idempotencyKey: string;
      };
    };
export type ChangeGroup = { cursor: ChangeCursor; changes: StoreChange[] };
export type ChangePage = { head: ChangeCursor; groups: ChangeGroup[] };
export type ChangeFrame =
  | { type: "snapshotStart" }
  | { type: "snapshot"; objects: ChangeObject[] }
  | { type: "checkpoint"; cursor: ChangeCursor }
  | { type: "changes"; group: ChangeGroup };
export type ChangeSubscriptionOptions = {
  collection?: string;
  stream?: string;
  cursor?: ChangeCursor;
  signal?: AbortSignal;
};

/** The retained cursor expired. Start a fresh snapshot to continue. */
export class ChangeFeedResetError extends Error {
  constructor() {
    super("Change feed expired; reload the snapshot");
    this.name = "ChangeFeedResetError";
  }
}

function pause(signal?: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve();
      return;
    }
    const finish = () => {
      clearTimeout(timer);
      signal?.removeEventListener("abort", finish);
      resolve();
    };
    const timer = setTimeout(finish, 1000);
    signal?.addEventListener("abort", finish, { once: true });
  });
}

/** In-process wakeups supplement the retained journal. */
export class ChangeWakeups {
  revision = 0;
  private readonly listeners = new Set<() => void>();

  notify(): void {
    this.revision++;
    for (const listener of this.listeners) {
      listener();
    }
  }

  wait(revision: number, signal?: AbortSignal): Promise<void> {
    if (revision !== this.revision || signal?.aborted) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      const finish = () => {
        clearTimeout(timer);
        this.listeners.delete(finish);
        signal?.removeEventListener("abort", finish);
        resolve();
      };
      const timer = setTimeout(finish, 1000);
      this.listeners.add(finish);
      signal?.addEventListener("abort", finish, { once: true });
    });
  }
}

function validCursor(value: ChangeCursor): boolean {
  return (
    typeof value?.generation === "string" &&
    /^[0-9a-f-]{36}$/i.test(value.generation) &&
    Number.isSafeInteger(value.position) &&
    value.position >= 0
  );
}

/** Follow an embedded store using its retained journal. */
export async function* subscribeLocalChanges(
  store: {
    readChanges(cursor: ChangeCursor | undefined, limit: number): Promise<ChangePage>;
    changeSnapshot(collection: string): Promise<[ChangeCursor, ChangeObject[]]>;
    wakeups?: ChangeWakeups;
  },
  options: ChangeSubscriptionOptions
): AsyncGenerator<ChangeFrame> {
  if (!options.collection && !options.stream) {
    throw new RangeError("A collection or stream is required");
  }
  let cursor = options.cursor;
  if (!cursor && options.collection) {
    const [head, objects] = await store.changeSnapshot(options.collection);
    yield { type: "snapshotStart" };
    for (let offset = 0; offset < objects.length; offset += 100) {
      yield { type: "snapshot", objects: objects.slice(offset, offset + 100) };
    }
    yield { type: "checkpoint", cursor: head };
    cursor = head;
  } else if (!cursor) {
    cursor = (await store.readChanges(undefined, 0)).head;
    yield { type: "checkpoint", cursor };
  }
  while (!options.signal?.aborted) {
    const revision = store.wakeups?.revision;
    let page: ChangePage;
    try {
      page = await store.readChanges(cursor, 100);
    } catch (error) {
      if (error instanceof Error && error.message.includes("cursor expired")) {
        throw new ChangeFeedResetError();
      }
      throw error;
    }
    for (const group of page.groups) {
      const changes = group.changes.filter((change) => {
        if (change.type === "objectUpsert") {
          return change.object.key.collection === options.collection;
        }
        if (change.type === "objectDelete") {
          return change.key.collection === options.collection;
        }
        return change.event.stream === options.stream;
      });
      cursor = group.cursor;
      if (changes.length) {
        yield { type: "changes", group: { cursor, changes } };
      } else {
        yield { type: "checkpoint", cursor };
      }
    }
    if (page.groups.length < 100) {
      if (store.wakeups && revision !== undefined) {
        await store.wakeups.wait(revision, options.signal);
      } else {
        await pause(options.signal);
      }
    }
  }
}

/** Follow a scoped feed, reconnecting from the last delivered checkpoint. */
export async function* subscribeHttpChanges(
  base: string,
  options: ChangeSubscriptionOptions,
  headers: Record<string, string> = {}
): AsyncGenerator<ChangeFrame> {
  if (!options.collection && !options.stream) {
    throw new RangeError("A collection or stream is required");
  }
  if (options.cursor && !validCursor(options.cursor)) {
    throw new RangeError("Invalid change cursor");
  }
  const params = new URLSearchParams();
  if (options.collection) {
    params.set("collection", options.collection);
  }
  if (options.stream) {
    params.set("stream", options.stream);
  }
  const url = `${base.replace(/\/$/, "")}/changes/subscribe?${params}`;
  const hasCredentials = new Headers(headers).has("authorization");
  validateCredentialUrl(url, hasCredentials);
  let cursor = options.cursor;
  while (!options.signal?.aborted) {
    let response: Response;
    try {
      response = await fetch(url, {
        redirect: hasCredentials ? "error" : "follow",
        headers: {
          ...headers,
          ...(cursor ? { "last-event-id": `${cursor.generation}:${cursor.position}` } : {}),
        },
        signal: options.signal,
      });
    } catch {
      await pause(options.signal);
      continue;
    }
    if (response.status === 409) {
      throw new ChangeFeedResetError();
    }
    if (response.status >= 500) {
      await pause(options.signal);
      continue;
    }
    if (
      !response.ok ||
      !response.body ||
      !response.headers.get("content-type")?.includes("text/event-stream")
    ) {
      throw new Error(`Change subscription failed (HTTP ${response.status})`);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      while (true) {
        let part: ReadableStreamReadResult<Uint8Array>;
        try {
          part = await reader.read();
        } catch {
          break;
        }
        if (part.done) {
          break;
        }
        buffer += decoder.decode(part.value, { stream: true }).replace(/\r\n/g, "\n");
        if (buffer.length > 16 * 1024 * 1024) {
          throw new Error("Change subscription frame is too large");
        }
        let boundary = buffer.indexOf("\n\n");
        while (boundary >= 0) {
          const lines = buffer.slice(0, boundary).split("\n");
          buffer = buffer.slice(boundary + 2);
          const kind = lines.find((line) => line.startsWith("event: "))?.slice(7);
          const data = lines
            .filter((line) => line.startsWith("data:"))
            .map((line) => line.slice(5).trimStart())
            .join("\n");
          if (kind === "reset") {
            throw new ChangeFeedResetError();
          }
          if (kind === "snapshotStart") {
            yield { type: "snapshotStart" };
          } else if (kind === "snapshot") {
            yield { type: "snapshot", objects: JSON.parse(data) as ChangeObject[] };
          } else if (kind === "checkpoint") {
            const next = JSON.parse(data) as ChangeCursor;
            if (!validCursor(next)) {
              throw new Error("Invalid change checkpoint");
            }
            yield { type: "checkpoint", cursor: next };
            cursor = next;
          } else if (kind === "changes") {
            const group = JSON.parse(data) as ChangeGroup;
            if (!validCursor(group.cursor) || !Array.isArray(group.changes)) {
              throw new Error("Invalid change group");
            }
            yield { type: "changes", group };
            cursor = group.cursor;
          }
          boundary = buffer.indexOf("\n\n");
        }
      }
    } finally {
      await reader.cancel().catch(() => {});
    }
    await pause(options.signal);
  }
}

import { validateCredentialUrl } from "./credential-url.js";
