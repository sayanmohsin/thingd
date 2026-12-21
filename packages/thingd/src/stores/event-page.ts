import type { EventPage, ListEventsPageOptions, StoredMemoryEvent } from "../types.js";

const CURSOR_VERSION = "ep1";
const MAX_PAGE_SIZE = 1_000;

function scopeHash(stream: string, since: string | undefined): string {
  let hash = 0xcbf29ce484222325n;
  const encoder = new TextEncoder();
  const bytes = [...encoder.encode(stream), 0xff, ...encoder.encode(since ?? "")];
  for (const byte of bytes) {
    hash ^= BigInt(byte);
    hash = BigInt.asUintN(64, hash * 0x100000001b3n);
  }
  return hash.toString(16).padStart(16, "0");
}

function decodeCursor(
  cursor: string,
  stream: string,
  since: string | undefined
): { highWater: number; beforeSequence: number } {
  const parts = cursor.split(".");
  if (parts.length !== 4 || parts[0] !== CURSOR_VERSION || parts[1] !== scopeHash(stream, since)) {
    throw new Error("Invalid or mismatched event page cursor");
  }
  const highWater = Number(parts[2]);
  const beforeSequence = Number(parts[3]);
  if (
    !Number.isSafeInteger(highWater) ||
    !Number.isSafeInteger(beforeSequence) ||
    highWater < 0 ||
    beforeSequence < 0 ||
    beforeSequence > highWater
  ) {
    throw new Error("Invalid event page cursor sequence");
  }
  return { highWater, beforeSequence };
}

function encodeCursor(
  stream: string,
  since: string | undefined,
  highWater: number,
  beforeSequence: number
): string {
  return `${CURSOR_VERSION}.${scopeHash(stream, since)}.${highWater}.${beforeSequence}`;
}

export function createEventPage<T extends StoredMemoryEvent>(
  storedEvents: readonly T[],
  stream: string,
  options: ListEventsPageOptions = {}
): EventPage<T> {
  if (!stream) {
    throw new Error("Event page stream is required");
  }
  const rawLimit =
    typeof options.limit === "number" && Number.isFinite(options.limit)
      ? Math.trunc(options.limit)
      : 100;
  const limit = Math.max(1, Math.min(MAX_PAGE_SIZE, rawLimit));
  const cursor = options.cursor ? decodeCursor(options.cursor, stream, options.since) : undefined;
  const highWater =
    cursor?.highWater ??
    storedEvents.reduce(
      (max, event) => (event.stream === stream ? Math.max(max, event.sequence) : max),
      0
    );
  const beforeSequence = cursor?.beforeSequence ?? Number.MAX_SAFE_INTEGER;
  const matching = [...storedEvents]
    .filter(
      (event) =>
        event.stream === stream &&
        event.sequence <= highWater &&
        event.sequence < beforeSequence &&
        (!options.since || event.createdAt >= options.since)
    )
    .sort((left, right) => right.sequence - left.sequence);
  const hasMore = matching.length > limit;
  const events = matching.slice(0, limit);
  return {
    events,
    nextCursor: hasMore
      ? encodeCursor(stream, options.since, highWater, events.at(-1)?.sequence ?? beforeSequence)
      : undefined,
    hasMore,
  };
}
