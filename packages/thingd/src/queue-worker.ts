import type { MemoryQueue, QueueJob, ThingStore } from "./types.js";

export type QueueWorkerOptions = {
  signal?: AbortSignal;
  leaseMs?: number;
  pollIntervalMs?: number;
  retryDelayMs?: number;
  onHandlerError?: (error: unknown, job: QueueJob) => void;
};

/** Queue methods used by the worker. */
export type QueueWorkerSource =
  | Pick<MemoryQueue, "claim" | "ack" | "nack">
  | { store: Pick<ThingStore, "claimJob" | "ackJob" | "nackJob">; name: string };

function wait(delay: number, signal?: AbortSignal): Promise<void> {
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

/** Process queue jobs one at a time. The handler must tolerate duplicate delivery. */
export async function runQueueWorker(
  source: QueueWorkerSource,
  handle: (job: QueueJob) => Promise<void>,
  options: QueueWorkerOptions = {}
): Promise<void> {
  const queue: Pick<MemoryQueue, "claim" | "ack" | "nack"> =
    "store" in source
      ? {
          claim: (claimOptions) => source.store.claimJob(source.name, claimOptions),
          ack: (id, leaseId) => source.store.ackJob(source.name, id, leaseId),
          nack: (id, nackOptions) => source.store.nackJob(source.name, id, nackOptions),
        }
      : source;
  const pollIntervalMs = options.pollIntervalMs ?? 1000;
  if (!Number.isSafeInteger(pollIntervalMs) || pollIntervalMs < 1) {
    throw new RangeError("pollIntervalMs must be a positive integer");
  }
  if (
    options.leaseMs !== undefined &&
    (!Number.isSafeInteger(options.leaseMs) || options.leaseMs < 1)
  ) {
    throw new RangeError("leaseMs must be a positive integer");
  }
  if (
    options.retryDelayMs !== undefined &&
    (!Number.isSafeInteger(options.retryDelayMs) || options.retryDelayMs < 0)
  ) {
    throw new RangeError("retryDelayMs must be a non-negative integer");
  }
  while (!options.signal?.aborted) {
    const job = await queue.claim({ leaseMs: options.leaseMs });
    if (!job) {
      await wait(pollIntervalMs, options.signal);
      continue;
    }
    if (!job.leaseId) {
      throw new Error("Queue did not provide a lease ID; safe acknowledgement is unavailable");
    }
    const { id, leaseId } = job;
    let handlerError: unknown;
    let failed = false;
    try {
      await handle(job);
    } catch (error) {
      failed = true;
      handlerError = error;
    }
    const result = failed
      ? await queue.nack(id, { leaseId, delayMs: options.retryDelayMs })
      : await queue.ack(id, leaseId);
    if (!result.ok) {
      throw new Error(`Queue lease could not be settled: ${result.reason}`);
    }
    if (failed) {
      options.onHandlerError?.(handlerError, job);
    }
  }
}
