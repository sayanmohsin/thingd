import { readFileSync } from "node:fs";
import {
  createHandoff,
  exportHandoff,
  getHandoff,
  importHandoff,
  listHandoffs,
  readHandoffBrief,
  renderHandoffMarkdown,
  searchHandoff,
} from "@thingd/sdk";
import {
  type CliContext,
  hasFlag,
  requiredToken,
  stringFlag,
  withDb,
  writeJson,
  writeText,
} from "../index.js";

export async function runHandoff(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "handoff action");
  if (action === "list") {
    await withDb(context, async (db) => {
      writeJson(
        context.stdout,
        await listHandoffs(
          db,
          Number(stringFlag(context.parsed, "limit") ?? 20),
          Number(stringFlag(context.parsed, "offset") ?? 0)
        ),
        context.pretty
      );
    });
    return;
  }
  if (action === "create" || action === "import") {
    const file = stringFlag(context.parsed, "file");
    if (!file) {
      throw new Error("handoff create requires --file <path|->");
    }
    let content: string;
    if (file === "-") {
      const chunks: Buffer[] = [];
      let size = 0;
      for await (const chunk of context.stdin) {
        const buffer = Buffer.from(chunk);
        size += buffer.length;
        if (size > 256 * 1024) {
          throw new Error("Handoff exceeds 256 KiB");
        }
        chunks.push(buffer);
      }
      content = Buffer.concat(chunks).toString("utf8");
    } else {
      content = readFileSync(file, "utf8");
    }
    const input: unknown = JSON.parse(content);
    await withDb(context, async (db) => {
      writeJson(
        context.stdout,
        action === "import" ? await importHandoff(db, input) : await createHandoff(db, input),
        context.pretty
      );
    });
    return;
  }
  const id = requiredToken(context.parsed, 2, "handoff id");
  await withDb(context, async (db) => {
    if (action === "export") {
      writeJson(context.stdout, exportHandoff(await getHandoff(db, id)), context.pretty);
    } else if (action === "get") {
      if (hasFlag(context.parsed, "full") && stringFlag(context.parsed, "item") !== undefined) {
        throw new Error("Choose --full or --item");
      }
      if (stringFlag(context.parsed, "item") !== undefined && hasFlag(context.parsed, "markdown")) {
        throw new Error("Use JSON output to read a single item");
      }
      const handoff = hasFlag(context.parsed, "full")
        ? await getHandoff(db, id)
        : await readHandoffBrief(db, id, stringFlag(context.parsed, "item"));
      if (hasFlag(context.parsed, "markdown")) {
        writeText(context.stdout, renderHandoffMarkdown(handoff));
      } else {
        writeJson(context.stdout, handoff, context.pretty);
      }
    } else if (action === "search") {
      const query = context.parsed.tokens.slice(3).join(" ");
      writeJson(context.stdout, await searchHandoff(db, id, query), context.pretty);
    } else {
      throw new Error("Unknown handoff action. Use create, get, search, list, export, or import.");
    }
  });
}
