import type { QueueJob, QueueJobPayload } from "./types.js";

/** Normalize Rust sidecar jobs and already-normalized SDK jobs. */
export function normalizeQueueJob(
  value: QueueJob & {
    body?: string;
    availableAtMs?: number;
    leasedAtMs?: number;
    leaseExpiresAtMs?: number;
    completedAtMs?: number;
    deadAtMs?: number;
  }
): QueueJob {
  if (typeof value.body !== "string") {
    return value;
  }
  const iso = (timestamp: number | null | undefined) =>
    timestamp == null ? undefined : new Date(timestamp).toISOString();
  return {
    ...value,
    payload: JSON.parse(value.body) as QueueJobPayload,
    availableAt: iso(value.availableAtMs) ?? value.availableAt,
    leasedAt: iso(value.leasedAtMs),
    leaseExpiresAt: iso(value.leaseExpiresAtMs),
    completedAt: iso(value.completedAtMs),
    deadAt: iso(value.deadAtMs),
  };
}
