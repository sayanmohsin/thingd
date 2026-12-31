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

function validCursor(value: ChangeCursor): boolean {
  return (
    typeof value?.generation === "string" &&
    /^[0-9a-f-]{36}$/i.test(value.generation) &&
    Number.isSafeInteger(value.position) &&
    value.position >= 0
  );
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
    let fragment: { kind: "snapshot" | "changes"; parts: string[] } | undefined;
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
        let boundary = buffer.indexOf("\n\n");
        while (boundary >= 0) {
          if (boundary > 16 * 1024 * 1024) {
            throw new Error("Change subscription frame is too large");
          }
          const lines = buffer.slice(0, boundary).split("\n");
          buffer = buffer.slice(boundary + 2);
          let kind = lines.find((line) => line.startsWith("event: "))?.slice(7);
          let data = lines
            .filter((line) => line.startsWith("data:"))
            .map((line) => line.slice(5).trimStart())
            .join("\n");
          if (kind === "fragment") {
            const part = JSON.parse(data) as { kind: string; part: string; last: boolean };
            if (
              (part.kind !== "snapshot" && part.kind !== "changes") ||
              typeof part.part !== "string" ||
              typeof part.last !== "boolean" ||
              (fragment && fragment.kind !== part.kind)
            ) {
              throw new Error("Invalid change subscription fragment");
            }
            fragment ??= { kind: part.kind, parts: [] };
            fragment.parts.push(part.part);
            if (!part.last) {
              boundary = buffer.indexOf("\n\n");
              continue;
            }
            kind = fragment.kind;
            data = fragment.parts.join("");
            fragment = undefined;
          } else if (fragment) {
            throw new Error("Incomplete change subscription fragment");
          }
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
        if (buffer.length > 16 * 1024 * 1024) {
          throw new Error("Change subscription frame is too large");
        }
      }
    } finally {
      await reader.cancel().catch(() => {});
    }
    await pause(options.signal);
  }
}

import { validateCredentialUrl } from "./credential-url.js";
