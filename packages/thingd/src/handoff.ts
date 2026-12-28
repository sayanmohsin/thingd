import { randomUUID } from "node:crypto";
import { z } from "zod";
import type { ThingD } from "./thingd.js";

export const HANDOFF_COLLECTION = "thingd_handoffs";
const text = z.string().min(1).max(12000);
export const handoffInputSchema = z
  .object({
    title: z.string().min(1).max(200),
    goal: text,
    current_state: text,
    done: z.array(text).max(50).default([]),
    in_progress: z.array(text).max(50).default([]),
    constraints: z.array(text).max(50).default([]),
    limitations: z.array(text).max(50).default([]),
    provenance: z.object({ source: text, reference: text.optional() }).strict().optional(),
    next_steps: z.array(text).max(50).default([]),
    open_questions: z.array(text).max(50).default([]),
    decisions: z
      .array(
        z
          .object({ text, reason: text.optional(), rejected: z.array(text).max(50).optional() })
          .strict()
      )
      .max(50)
      .default([]),
    items: z
      .array(z.object({ id: z.string().min(1).max(200), title: text, text }).strict())
      .max(10)
      .default([]),
  })
  .strict();

export async function createHandoff(db: ThingD, input: unknown) {
  const value = handoffInputSchema.parse(input);
  if (new Set(value.items.map((item) => item.id)).size !== value.items.length) {
    throw new Error("Handoff item IDs must be unique");
  }
  if (Buffer.byteLength(JSON.stringify(value)) > 256 * 1024) {
    throw new Error("Handoff exceeds 256 KiB");
  }
  const id = randomUUID();
  return db.put(
    HANDOFF_COLLECTION,
    {
      id,
      format: "thingd-handoff/v1",
      revision: 1,
      created_at: new Date().toISOString(),
      ...value,
    },
    { expectedVersion: 0 }
  );
}

export async function readHandoffBrief(db: ThingD, id: string, itemId?: string) {
  const handoff = await getHandoff(db, id);
  return buildHandoffBrief(handoff, itemId);
}

export function buildHandoffBrief(handoff: Record<string, unknown>, itemId?: string) {
  const items = handoffInputSchema.shape.items.parse(handoff.items);
  if (itemId !== undefined) {
    const item = items.find((entry) => entry.id === itemId);
    if (!item) {
      throw new Error("Handoff item not found");
    }
    return item;
  }
  let truncated = false;
  const shortenedFields = new Set<string>();
  let fieldName = "";
  const shorten = (value: string, limit: number) => {
    const chars = Array.from(value);
    if (chars.length > limit) {
      truncated = true;
      shortenedFields.add(fieldName);
    }
    return chars.slice(0, limit).join("");
  };
  fieldName = "goal";
  const goal = shorten(String(handoff.goal), 1000);
  fieldName = "current_state";
  const currentState = shorten(String(handoff.current_state), 1000);
  fieldName = "items";
  const brief: Record<string, unknown> = {
    id: handoff.id,
    format: handoff.format,
    revision: handoff.revision,
    created_at: handoff.created_at,
    title: handoff.title,
    goal,
    current_state: currentState,
    items: items.map(({ id: itemId, title }) => ({ id: itemId, title: shorten(title, 200) })),
  };
  for (const field of [
    "done",
    "in_progress",
    "constraints",
    "limitations",
    "next_steps",
    "open_questions",
  ]) {
    fieldName = field;
    const values = Array.isArray(handoff[field]) ? (handoff[field] as unknown[]) : [];
    if (values.length > 5) {
      truncated = true;
      shortenedFields.add(field);
    }
    brief[field] = values.slice(0, 5).map((value) => shorten(String(value), 500));
  }
  const decisions = Array.isArray(handoff.decisions) ? handoff.decisions : [];
  fieldName = "decisions";
  if (decisions.length > 5) {
    truncated = true;
    shortenedFields.add(fieldName);
  }
  brief.decisions = decisions.slice(0, 5).map((d) => {
    const result: Record<string, unknown> = { text: shorten(String(d.text), 500) };
    if (d.reason) {
      result.reason = shorten(String(d.reason), 500);
    }
    if (Array.isArray(d.rejected)) {
      if (d.rejected.length > 5) {
        truncated = true;
        shortenedFields.add(fieldName);
      }
      result.rejected = d.rejected.slice(0, 5).map((v: unknown) => shorten(String(v), 500));
    }
    return result;
  });
  if (handoff.provenance && typeof handoff.provenance === "object") {
    fieldName = "provenance";
    const p = handoff.provenance as { source: string; reference?: string };
    brief.provenance = {
      source: shorten(p.source, 500),
      ...(p.reference ? { reference: shorten(p.reference, 500) } : {}),
    };
  }
  return { ...brief, truncated, shortened_fields: [...shortenedFields].sort() };
}

export async function getHandoff(db: ThingD, id: string) {
  const result = await db.get(HANDOFF_COLLECTION, id);
  if (result?.format !== "thingd-handoff/v1") {
    throw new Error("Handoff not found");
  }
  const fields = [
    "title",
    "goal",
    "current_state",
    "done",
    "in_progress",
    "constraints",
    "limitations",
    "provenance",
    "next_steps",
    "open_questions",
    "decisions",
    "items",
  ];
  const parsed = handoffInputSchema.safeParse(
    Object.fromEntries(
      fields.filter((field) => result[field] !== undefined).map((field) => [field, result[field]])
    )
  );
  if (
    !parsed.success ||
    new Set(parsed.data.items.map((item) => item.id)).size !== parsed.data.items.length ||
    Buffer.byteLength(JSON.stringify(parsed.data)) > 256 * 1024
  ) {
    throw new Error("Invalid stored handoff");
  }
  return result;
}

export async function listHandoffs(db: ThingD, limit = 20, offset = 0) {
  if (
    !Number.isInteger(limit) ||
    limit < 1 ||
    limit > 100 ||
    !Number.isInteger(offset) ||
    offset < 0
  ) {
    throw new Error("Limit must be 1–100 and offset must be nonnegative");
  }
  const records: Array<Record<string, unknown>> = [];
  let cursor = 0;
  while (records.length < offset + limit) {
    const page = await db.listObjects(HANDOFF_COLLECTION, { limit: 100, offset: cursor });
    records.push(
      ...page.filter(
        (record) =>
          !record.id.startsWith("handoff-revision:") &&
          (record.format === "thingd-handoff/v1" || record.format === "thingd-handoff/v2")
      )
    );
    cursor += page.length;
    if (page.length < 100) {
      break;
    }
  }
  return records.slice(offset, offset + limit).map((record) => ({
    id: record.id,
    title: record.title ?? (record.fields as Record<string, unknown> | undefined)?.title,
    created_at: record.created_at,
    revision: record.revision,
  }));
}

export function exportHandoff(record: Record<string, unknown>) {
  const fields = [
    "title",
    "goal",
    "current_state",
    "done",
    "in_progress",
    "constraints",
    "limitations",
    "provenance",
    "next_steps",
    "open_questions",
    "decisions",
    "items",
  ];
  return {
    format: record.format,
    revision: record.revision,
    id: record.id,
    created_at: record.created_at,
    handoff: handoffInputSchema.parse(
      Object.fromEntries(
        fields.filter((field) => record[field] !== undefined).map((field) => [field, record[field]])
      )
    ),
  };
}

export const portableHandoffSchema = z
  .object({
    format: z.literal("thingd-handoff/v1"),
    revision: z.literal(1),
    id: z.string().min(1),
    created_at: z.string().min(1),
    handoff: handoffInputSchema,
  })
  .strict();

export function prepareHandoffImport(data: unknown) {
  const portable = portableHandoffSchema.parse(data);
  return {
    ...portable.handoff,
    provenance: portable.handoff.provenance ?? {
      source: "Imported handoff",
      reference: `${portable.id} revision ${portable.revision} at ${portable.created_at}`,
    },
  };
}

export async function importHandoff(db: ThingD, data: unknown) {
  return createHandoff(db, prepareHandoffImport(data));
}

export async function searchHandoff(db: ThingD, id: string, query: string) {
  const handoff = await getHandoff(db, id);
  return searchHandoffItems(handoff.items, query);
}

export function searchHandoffItems(input: unknown, query: string) {
  if (!query.trim() || Array.from(query).length > 1000) {
    throw new Error("Query must contain 1 to 1000 characters");
  }
  const items = handoffInputSchema.shape.items.parse(input ?? []);
  const terms = query.toLowerCase().split(/\s+/).filter(Boolean);
  return items
    .map((item) => {
      const score = terms.filter((term) =>
        `${item.title} ${item.text}`.toLowerCase().includes(term)
      ).length;
      const chars = Array.from(item.text);
      const match = terms
        .map((term) => item.text.toLowerCase().indexOf(term))
        .find((index) => index >= 0);
      const prefixLength =
        match === undefined ? 0 : Array.from(item.text.toLowerCase().slice(0, match)).length;
      let lowerLength = 0;
      let position = 0;
      while (position < chars.length && lowerLength < prefixLength) {
        lowerLength += Array.from(chars[position]?.toLowerCase() ?? "").length;
        position++;
      }
      const start = Math.min(Math.max(0, position - 80), Math.max(0, chars.length - 300));
      const excerpt = chars.slice(start, start + 300).join("");
      return {
        id: item.id,
        title: item.title,
        excerpt,
        truncated: start > 0 || start + 300 < chars.length,
        score,
      };
    })
    .filter((item) => item.score > 0)
    .sort((a, b) => b.score - a.score)
    .slice(0, 5);
}

export function renderHandoffMarkdown(record: Record<string, unknown>): string {
  const sections = [
    `# Handoff: ${String(record.title)}`,
    `Format: ${String(record.format)} · Revision: ${String(record.revision)}`,
    `## Goal\n\n${String(record.goal)}`,
    `## Current state\n\n${String(record.current_state)}`,
  ];
  for (const [key, heading] of [
    ["done", "Done"],
    ["in_progress", "In progress"],
    ["constraints", "Constraints"],
    ["limitations", "Limitations"],
    ["next_steps", "Next steps"],
    ["open_questions", "Open questions"],
  ] as const) {
    const values = record[key];
    if (Array.isArray(values) && values.length) {
      sections.push(`## ${heading}\n\n${values.map((v) => `- ${String(v)}`).join("\n")}`);
    }
  }
  if (Array.isArray(record.decisions) && record.decisions.length) {
    sections.push(
      `## Decisions\n\n${record.decisions
        .map(
          (d) =>
            `- ${String(d.text)}${d.reason ? ` — ${String(d.reason)}` : ""}${Array.isArray(d.rejected) && d.rejected.length ? ` (Rejected: ${d.rejected.join(", ")})` : ""}`
        )
        .join("\n")}`
    );
  }
  if (Array.isArray(record.items) && record.items.length) {
    sections.push(
      `## Supporting context\n\n${record.items
        .map(
          (i) => `### ${String(i.title)} (${String(i.id)})${i.text ? `\n\n${String(i.text)}` : ""}`
        )
        .join("\n\n")}`
    );
  }
  if (record.provenance && typeof record.provenance === "object") {
    const provenance = record.provenance as { source?: string; reference?: string };
    sections.push(
      `## Provenance\n\n${String(provenance.source)}${provenance.reference ? ` — ${provenance.reference}` : ""}`
    );
  }
  return `${sections.join("\n\n")}\n`;
}
