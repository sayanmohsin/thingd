import type { StoredMemoryEvent } from "./types.js";

export type EventSubscriptionOptions = {
  fromSequence?: number;
  signal?: AbortSignal;
};

/** Follow a sidecar stream. On disconnect, reconnect using the last processed sequence. */
export async function* subscribeHttpEvents(
  base: string,
  stream: string,
  options: EventSubscriptionOptions = {},
  headers: Record<string, string> = {}
): AsyncGenerator<StoredMemoryEvent> {
  const sequence = options.fromSequence ?? 0;
  if (!stream || !Number.isSafeInteger(sequence) || sequence < 0) {
    throw new RangeError("A stream and a non-negative safe integer sequence are required");
  }
  const controller = new AbortController();
  const abort = () => controller.abort();
  if (options.signal?.aborted) {
    controller.abort();
  }
  options.signal?.addEventListener("abort", abort, { once: true });
  const url = `${base.replace(/\/$/, "")}/events/subscribe?${new URLSearchParams({ stream, fromSequence: String(sequence) })}`;
  const hasCredentials = new Headers(headers).has("authorization");
  validateCredentialUrl(url, hasCredentials);
  let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  try {
    const response = await fetch(url, {
      headers,
      signal: controller.signal,
      redirect: hasCredentials ? "error" : "follow",
    });
    if (!response.ok || !response.body) {
      throw new Error(`Event subscription failed (HTTP ${response.status})`);
    }
    if (!response.headers.get("content-type")?.includes("text/event-stream")) {
      throw new Error("Event subscription returned an unexpected content type");
    }
    reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let previous = sequence;
    while (true) {
      const part = await reader.read();
      if (part.done) {
        break;
      }
      buffer += decoder.decode(part.value, { stream: true });
      if (buffer.length > 16 * 1024 * 1024) {
        throw new Error("Event subscription frame is too large");
      }
      let boundary = buffer.indexOf("\n\n");
      while (boundary >= 0) {
        const frame = buffer.slice(0, boundary);
        buffer = buffer.slice(boundary + 2);
        const lines = frame.split("\n");
        if (lines.includes("event: event")) {
          const data = lines
            .filter((line) => line.startsWith("data:"))
            .map((line) => line.slice(5).trimStart())
            .join("\n");
          const event = JSON.parse(data) as StoredMemoryEvent;
          if (
            event.stream !== stream ||
            !Number.isSafeInteger(event.sequence) ||
            event.sequence <= previous
          ) {
            throw new Error("Event subscription returned an invalid sequence or stream");
          }
          previous = event.sequence;
          yield event;
        }
        boundary = buffer.indexOf("\n\n");
      }
    }
  } finally {
    options.signal?.removeEventListener("abort", abort);
    controller.abort();
    if (reader) {
      await reader.cancel().catch(() => {});
    }
  }
}

import { validateCredentialUrl } from "./credential-url.js";
