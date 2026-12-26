import type { ListEventsOptions, StoredMemoryEvent } from "./types.js";

/** An event source compatible with `ThingDConnection.events`. */
export type EventListenerSource =
  | {
      list<T = StoredMemoryEvent>(stream?: string, options?: ListEventsOptions): Promise<T[]>;
    }
  | {
      listEvents<T = StoredMemoryEvent>(stream?: string, options?: ListEventsOptions): Promise<T[]>;
    };

/** Options for polling an event stream. */
export type EventListenerOptions = {
  /** Resume after this sequence. Save a sequence only after processing its event. */
  fromSequence?: number;
  /** Maximum events per request. Defaults to 100. */
  batchSize?: number;
  /** Delay between empty reads in milliseconds. Defaults to 1000. */
  pollIntervalMs?: number;
  /** Stop the listener. An in-flight read cannot necessarily be cancelled. */
  signal?: AbortSignal;
};

function waitForPoll(delay: number, signal?: AbortSignal): Promise<void> {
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
    const timer = setTimeout(finish, delay);
    signal?.addEventListener("abort", finish, { once: true });
  });
}

/**
 * Follow a stream using forward reads. Processing and checkpoint storage are
 * the caller's responsibility. Read errors propagate to the caller.
 */
export async function* listenEvents<T extends StoredMemoryEvent = StoredMemoryEvent>(
  events: EventListenerSource,
  stream: string,
  options: EventListenerOptions = {}
): AsyncGenerator<T> {
  const batchSize = options.batchSize ?? 100;
  const pollIntervalMs = options.pollIntervalMs ?? 1000;
  let sequence = options.fromSequence ?? 0;
  if (!stream || !Number.isSafeInteger(sequence) || sequence < 0) {
    throw new RangeError("A stream and a non-negative safe integer sequence are required");
  }
  if (!Number.isSafeInteger(batchSize) || batchSize < 1 || batchSize > 1000) {
    throw new RangeError("batchSize must be an integer between 1 and 1000");
  }
  if (!Number.isSafeInteger(pollIntervalMs) || pollIntervalMs < 1) {
    throw new RangeError("pollIntervalMs must be a positive integer");
  }
  while (!options.signal?.aborted) {
    const request = { fromSequence: sequence, limit: batchSize };
    const batch =
      "list" in events
        ? await events.list<T>(stream, request)
        : await events.listEvents<T>(stream, request);
    for (const event of batch) {
      if (options.signal?.aborted) {
        return;
      }
      if (!Number.isSafeInteger(event.sequence) || event.sequence <= sequence) {
        throw new Error("Event source returned an invalid or out-of-order sequence");
      }
      sequence = event.sequence;
      yield event;
    }
    if (batch.length < batchSize) {
      await waitForPoll(pollIntervalMs, options.signal);
    }
  }
}
