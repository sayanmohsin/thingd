import { randomUUID } from "node:crypto";
import { z } from "zod";
import {
  getHandoff,
  HANDOFF_COLLECTION,
  handoffInputSchema,
  renderHandoffMarkdown,
} from "./handoff.js";
import type { ThingD } from "./thingd.js";

const boundedText = z
  .string()
  .min(1)
  .refine((s) => Array.from(s).length <= 12000);
export const handoffContextInput = z
  .object({
    fields: z
      .object({
        title: z
          .string()
          .min(1)
          .refine((s) => Array.from(s).length <= 200)
          .optional(),
        goal: boundedText.optional(),
        current_state: boundedText.optional(),
        next_steps: z.array(boundedText).max(50).optional(),
        constraints: z.array(boundedText).max(50).optional(),
        done: z.array(boundedText).max(50).optional(),
        in_progress: z.array(boundedText).max(50).optional(),
        limitations: z.array(boundedText).max(50).optional(),
        open_questions: z.array(boundedText).max(50).optional(),
        decisions: z
          .array(
            z
              .object({
                text: boundedText,
                reason: boundedText.optional(),
                rejected: z.array(boundedText).max(50).optional(),
              })
              .strict()
          )
          .max(50)
          .optional(),
        items: z
          .array(
            z
              .object({
                id: z
                  .string()
                  .min(1)
                  .refine((s) => Array.from(s).length <= 200),
                title: boundedText,
                text: boundedText,
              })
              .strict()
          )
          .max(10)
          .optional(),
        provenance: z
          .object({ source: boundedText, reference: boundedText.optional() })
          .strict()
          .optional(),
      })
      .strict()
      .optional(),
    source: z
      .object({ format: z.enum(["markdown", "text"]), text: boundedText })
      .strict()
      .optional(),
  })
  .strict()
  .refine((v) => Boolean(v.source || Object.keys(v.fields ?? {}).length));

export function normalizeHandoffContext(input: unknown) {
  const value = handoffContextInput.parse(input);
  if (
    value.fields?.items &&
    new Set(value.fields.items.map((item) => item.id)).size !== value.fields.items.length
  ) {
    throw new Error("Handoff item IDs must be unique");
  }
  if (Buffer.byteLength(JSON.stringify(value)) > 256 * 1024) {
    throw new Error("Handoff exceeds 256 KiB");
  }
  const extracted: Record<string, string | string[]> = {};
  if (value.source?.format === "markdown") {
    const headings = new Map(
      Object.entries({
        title: "title",
        goal: "goal",
        "current state": "current_state",
        "next steps": "next_steps",
        constraints: "constraints",
        done: "done",
      })
    );
    let section: string | undefined;
    for (const line of value.source.text.split(/\r?\n/)) {
      let level = 0;
      while (line[level] === "#") {
        level++;
      }
      const heading =
        level >= 1 && level <= 6 && line[level] === " " ? line.slice(level + 1).trim() : "";
      if (heading) {
        section = headings.get(heading.toLowerCase());
        if (level === 1 && !section) {
          extracted.title ??= heading;
        }
      } else if (section && line.trim()) {
        const content = line.trim().replace(/^[-*]\s+/, "");
        if (["next_steps", "constraints", "done"].includes(section)) {
          if (!extracted[section]) {
            extracted[section] = [];
          }
          const list = extracted[section] as string[];
          list.push(content);
        } else {
          extracted[section] = [extracted[section], content].filter(Boolean).join("\n");
        }
      }
    }
  }
  if (typeof extracted.title === "string" && Array.from(extracted.title).length > 200) {
    delete extracted.title;
  }
  for (const key of ["next_steps", "constraints", "done"]) {
    const value = extracted[key];
    if (Array.isArray(value)) {
      extracted[key] = value.slice(0, 50);
    }
  }
  const fields = { ...extracted, ...value.fields };
  const conflicts = Object.keys(value.fields ?? {}).filter(
    (key) =>
      key in extracted &&
      JSON.stringify(extracted[key]) !==
        JSON.stringify(value.fields?.[key as keyof typeof value.fields])
  );
  return { fields, ...(value.source ? { source: value.source } : {}), conflicts: conflicts.sort() };
}

const revisionId = (id: string, revision: number) => `handoff-revision:${id}:${revision}`;

export class HandoffRevisionConflict extends Error {
  constructor(readonly currentRevision: number) {
    super(`Handoff revision conflict: current revision ${currentRevision}`);
    this.name = "HandoffRevisionConflict";
  }
}

export async function createHandoffContext(db: ThingD, input: unknown) {
  const context = normalizeHandoffContext(input);
  const id = randomUUID();
  const now = new Date().toISOString();
  const record = {
    id,
    format: "thingd-handoff/v2",
    revision: 1,
    created_at: now,
    updated_at: now,
    ...context,
  };
  await db.atomicWrite({
    writes: [
      { collection: HANDOFF_COLLECTION, id, body: record, expectedVersion: 0 },
      {
        collection: HANDOFF_COLLECTION,
        id: revisionId(id, 1),
        body: { ...record, id: revisionId(id, 1), handoff_id: id },
        expectedVersion: 0,
      },
    ],
  });
  return record;
}

export async function readHandoffContext(
  db: ThingD,
  id: string,
  revision?: number
): Promise<Record<string, unknown>> {
  if (id.startsWith("handoff-revision:")) {
    throw new Error("Invalid handoff ID");
  }
  if (revision !== undefined) {
    if (!Number.isSafeInteger(revision) || revision < 1) {
      throw new Error("Invalid handoff revision");
    }
    const historical = await db.get(HANDOFF_COLLECTION, revisionId(id, revision));
    if (historical) {
      const { handoff_id: _handoffId, ...record } = historical;
      return { ...record, id };
    }
    const legacy = await db.get(HANDOFF_COLLECTION, id);
    if (revision === 1 && legacy?.format === "thingd-handoff/v1") {
      return getHandoff(db, id);
    }
    throw new Error("Handoff revision not found");
  }
  const record = await db.get(HANDOFF_COLLECTION, id);
  if (record?.format === "thingd-handoff/v2") {
    return record;
  }
  return getHandoff(db, id);
}

export async function updateHandoffContext(
  db: ThingD,
  id: string,
  expectedRevision: number,
  input: unknown,
  restore = false
) {
  if (id.startsWith("handoff-revision:")) {
    throw new Error("Invalid handoff ID");
  }
  const head = await db.get(HANDOFF_COLLECTION, id);
  if (!head || !["thingd-handoff/v1", "thingd-handoff/v2"].includes(String(head.format))) {
    throw new Error("Handoff not found");
  }
  if (!Number.isSafeInteger(expectedRevision) || expectedRevision !== head.revision) {
    throw new HandoffRevisionConflict(Number(head.revision));
  }
  const previous: Record<string, unknown> | undefined = restore
    ? ((await readHandoffContext(db, id, Number(input))) as Record<string, unknown>)
    : undefined;
  const context = previous
    ? previous.format === "thingd-handoff/v2"
      ? { fields: previous.fields, source: previous.source, conflicts: previous.conflicts }
      : normalizeHandoffContext({
          fields: Object.fromEntries(
            Object.keys(handoffInputSchema.shape)
              .filter((key) => previous[key] !== undefined)
              .map((key) => [key, previous[key]])
          ),
        })
    : normalizeHandoffContext(input);
  const revision = expectedRevision + 1;
  const record = {
    id,
    format: "thingd-handoff/v2",
    revision,
    created_at: head.created_at,
    updated_at: new Date().toISOString(),
    ...context,
  };
  const writes: Array<{
    collection: string;
    id: string;
    body: Record<string, unknown>;
    expectedVersion: number;
  }> = [
    { collection: HANDOFF_COLLECTION, id, body: record, expectedVersion: head.version },
    {
      collection: HANDOFF_COLLECTION,
      id: revisionId(id, revision),
      body: { ...record, id: revisionId(id, revision), handoff_id: id },
      expectedVersion: 0,
    },
  ];
  if (head.format === "thingd-handoff/v1") {
    writes.push({
      collection: HANDOFF_COLLECTION,
      id: revisionId(id, 1),
      body: { ...head, id: revisionId(id, 1), handoff_id: id },
      expectedVersion: 0,
    });
  }
  try {
    await db.atomicWrite({ writes });
  } catch (error) {
    const current = await db.get(HANDOFF_COLLECTION, id);
    if (current && current.revision !== expectedRevision) {
      throw new HandoffRevisionConflict(Number(current.revision));
    }
    throw error;
  }
  return record;
}

export async function listHandoffRevisions(db: ThingD, id: string, limit = 20, offset = 0) {
  if (
    !Number.isSafeInteger(limit) ||
    limit < 1 ||
    limit > 100 ||
    !Number.isSafeInteger(offset) ||
    offset < 0
  ) {
    throw new Error("Limit must be 1–100 and offset must be nonnegative");
  }
  const head = await readHandoffContext(db, id);
  const revision = Number(head.revision);
  if (!Number.isSafeInteger(revision) || revision < 1) {
    throw new Error("Invalid stored handoff revision");
  }
  const result = [];
  for (let n = revision - offset; n >= 1 && result.length < limit; n--) {
    const snapshot = await readHandoffContext(db, id, n);
    result.push({ revision: n, created_at: snapshot.updated_at ?? snapshot.created_at });
  }
  return result;
}

export function exportHandoffContext(record: Record<string, unknown>) {
  if (record.format !== "thingd-handoff/v2") {
    throw new Error("Expected a v2 handoff");
  }
  return {
    format: "thingd-handoff/v2",
    id: record.id,
    revision: record.revision,
    created_at: record.created_at,
    input: {
      fields: record.fields,
      ...(record.source ? { source: record.source } : {}),
    },
  };
}

export async function importHandoffContext(db: ThingD, portable: unknown) {
  const schema = z
    .object({
      format: z.literal("thingd-handoff/v2"),
      id: z.string().min(1),
      revision: z.number().int().positive(),
      created_at: z.string().min(1),
      input: handoffContextInput,
    })
    .strict();
  const value = schema.parse(portable);
  return createHandoffContext(db, value.input);
}

export function renderHandoffContext(record: Record<string, unknown>): string {
  if (record.format === "thingd-handoff/v1") {
    return renderHandoffMarkdown(record);
  }
  const fields = record.fields as Record<string, unknown>;
  const sections = [
    `# ${String(fields.title ?? "Handoff")}`,
    `ID: ${String(record.id)} · Revision: ${String(record.revision)}`,
  ];
  for (const [key, label] of [
    ["goal", "Goal"],
    ["current_state", "Current state"],
    ["done", "Done"],
    ["in_progress", "In progress"],
    ["constraints", "Constraints"],
    ["limitations", "Limitations"],
    ["next_steps", "Next steps"],
    ["open_questions", "Open questions"],
  ] as const) {
    const value = fields[key];
    if (value) {
      sections.push(
        `## ${label}\n\n${Array.isArray(value) ? value.map((v) => `- ${String(v)}`).join("\n") : String(value)}`
      );
    }
  }
  if (Array.isArray(fields.decisions) && fields.decisions.length) {
    sections.push(
      `## Decisions\n\n${fields.decisions
        .map(
          (d: { text: string; reason?: string; rejected?: string[] }) =>
            `- ${d.text}${d.reason ? ` — ${d.reason}` : ""}${d.rejected?.length ? ` (Rejected: ${d.rejected.join(", ")})` : ""}`
        )
        .join("\n")}`
    );
  }
  if (Array.isArray(fields.items) && fields.items.length) {
    sections.push(
      `## Supporting context\n\n${fields.items
        .map((i: { id: string; title: string }) => `- ${i.title} (${i.id})`)
        .join("\n")}`
    );
  }
  if (fields.provenance && typeof fields.provenance === "object") {
    const p = fields.provenance as { source: string; reference?: string };
    sections.push(`## Provenance\n\n${p.source}${p.reference ? ` · ${p.reference}` : ""}`);
  }
  if (record.source) {
    sections.push(`## Original source\n\n${String((record.source as { text: string }).text)}`);
  }
  const rendered = `${sections.join("\n\n")}\n`;
  const characters = Array.from(rendered);
  return characters.length > 4000
    ? `${characters.slice(0, 4000).join("")}\n\n[Brief shortened. Request JSON for the full handoff.]\n`
    : rendered;
}
