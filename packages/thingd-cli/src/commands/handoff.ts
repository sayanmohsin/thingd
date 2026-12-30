import { createReadStream, existsSync } from "node:fs";
import {
  createHandoff,
  createHandoffContext,
  exportHandoff,
  exportHandoffContext,
  getHandoff,
  importHandoff,
  importHandoffContext,
  listHandoffRevisions,
  listHandoffs,
  prepareHandoffImport,
  readHandoffBrief,
  readHandoffContext,
  renderHandoffContext,
  renderHandoffMarkdown,
  searchHandoff,
  searchHandoffItems,
  updateHandoffContext,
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
import { cloudConfigPath, readCloudConfig } from "../lib/cloud-config.js";
import {
  cloudHandoffSelected,
  handoffLink,
  handoffRequest,
  resolveHandoffCloud,
  segment,
} from "../lib/cloud-handoff.js";

function parseInput(content: string): unknown {
  try {
    return JSON.parse(content);
  } catch {
    throw new Error("Handoff input must be valid JSON.");
  }
}

async function readInput(context: CliContext, file: string | undefined): Promise<unknown> {
  if (!file) {
    throw new Error("Provide --file <path|->.");
  }
  const input = file === "-" ? context.stdin : createReadStream(file);
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of input) {
    const buffer = Buffer.from(chunk);
    size += buffer.length;
    if (size > 256 * 1024) {
      throw new Error("Handoff exceeds 256 KiB.");
    }
    chunks.push(buffer);
  }
  return parseInput(Buffer.concat(chunks).toString("utf8"));
}

async function readContextInput(context: CliContext, file: string | undefined): Promise<unknown> {
  if (!file) {
    throw new Error("Provide --file <path|->.");
  }
  const input = file === "-" ? context.stdin : createReadStream(file);
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of input) {
    const buffer = Buffer.from(chunk);
    size += buffer.length;
    if (size > 256 * 1024) {
      throw new Error("Handoff exceeds 256 KiB.");
    }
    chunks.push(buffer);
  }
  const content = new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
  const format =
    stringFlag(context.parsed, "input-format") ??
    (file.endsWith(".md") ? "markdown" : file.endsWith(".txt") ? "text" : "json");
  if (format === "markdown" || format === "text") {
    return { source: { format, text: content } };
  }
  if (format !== "json") {
    throw new Error("Input format must be json, markdown or text.");
  }
  return parseInput(content);
}

function numberOption(value: string | undefined, name: string): number | undefined {
  if (value === undefined) {
    return undefined;
  }
  if (!/^\d+$/.test(value) || !Number.isSafeInteger(Number(value))) {
    throw new Error(`Invalid --${name}.`);
  }
  return Number(value);
}

function localContext(context: CliContext): CliContext {
  const flags = new Map(context.parsed.flags);
  flags.delete("url");
  if (flags.get("driver")?.at(-1) === "cloud") {
    flags.delete("driver");
  }
  return {
    ...context,
    parsed: { ...context.parsed, flags },
    env: {
      ...context.env,
      THINGD_URL: undefined,
      THINGD_DRIVER: context.env.THINGD_DRIVER === "cloud" ? undefined : context.env.THINGD_DRIVER,
    },
  };
}

async function runLink(context: CliContext, action: string): Promise<void> {
  const kind = action === "upload" ? "upload" : "read";
  const url = handoffLink(requiredToken(context.parsed, 2, "handoff URL"), kind);
  const config = readCloudConfig();
  const base = context.env.THINGD_CLOUD_TOKEN
    ? (context.env.THINGD_CLOUD_URL ?? "https://api.thingd.cloud")
    : (config?.url ?? "https://api.thingd.cloud");
  let token: string | undefined;
  try {
    if (kind === "read" && new URL(base).origin === url.origin) {
      token =
        context.env.THINGD_CLOUD_TOKEN ?? config?.userToken ?? config?.token ?? config?.apiKey;
    }
  } catch {
    throw new Error("Invalid configured Cloud URL.");
  }
  let body: unknown;
  if (action === "upload") {
    body = await readContextInput(context, stringFlag(context.parsed, "file") ?? "-");
  } else if (action === "read-item") {
    url.pathname += `/items/${segment(requiredToken(context.parsed, 3, "item id"))}`;
    for (const name of ["offset", "maxBytes"]) {
      const value = numberOption(stringFlag(context.parsed, name), name);
      if (value !== undefined) {
        url.searchParams.set(name, String(value));
      }
    }
  } else if (action === "read-search") {
    url.pathname += "/search";
    body = { query: context.parsed.tokens.slice(3).join(" ") };
  }
  const markdown = action === "read" && hasFlag(context.parsed, "markdown");
  const result = await handoffRequest(url, {
    method: body === undefined ? "GET" : "POST",
    token,
    body,
    markdown,
  });
  if (markdown) {
    writeText(context.stdout, String(result));
  } else {
    writeJson(context.stdout, result, context.pretty);
  }
}

async function runCloudHandoff(context: CliContext, action: string): Promise<void> {
  const cloud = await resolveHandoffCloud(readCloudConfig(), context.env);
  const url = (suffix: string) => new URL(`${cloud.origin}${cloud.root}${suffix}`);
  const request = (suffix: string, options: Parameters<typeof handoffRequest>[1] = {}) =>
    handoffRequest(url(suffix), { ...options, token: cloud.token });
  const output = (result: unknown) => writeJson(context.stdout, result, context.pretty);
  if (action === "list") {
    const query = new URLSearchParams();
    for (const name of ["limit", "offset"]) {
      const value = numberOption(stringFlag(context.parsed, name), name);
      if (value !== undefined) {
        query.set(name, String(value));
      }
    }
    output(await request(`/handoffs?${query}`));
    return;
  }
  if (action === "create" || action === "import") {
    const input =
      action === "create"
        ? await readContextInput(context, stringFlag(context.parsed, "file"))
        : await readInput(context, stringFlag(context.parsed, "file"));
    const v2 =
      input &&
      typeof input === "object" &&
      "format" in input &&
      input.format === "thingd-handoff/v2";
    output(
      await request("/handoffs", {
        method: "POST",
        body: action === "import" && !v2 ? prepareHandoffImport(input) : input,
      })
    );
    return;
  }
  if (action === "invite") {
    output(await request("/handoff-upload-invitations", { method: "POST" }));
    return;
  }
  if (action === "endpoint") {
    output({ url: url("/handoff-mcp").toString() });
    return;
  }
  if (action === "credentials") {
    const operation = requiredToken(context.parsed, 2, "credential action");
    if (operation === "list") {
      output(await request("/handoff-credentials"));
    } else if (operation === "issue") {
      const scopes = (stringFlag(context.parsed, "scopes") ?? "").split(",");
      if (
        scopes.some((scope) => !["read", "write"].includes(scope)) ||
        new Set(scopes).size !== scopes.length
      ) {
        throw new Error("Provide --scopes read,write, read, or write.");
      }
      output(await request("/handoff-credentials", { method: "POST", body: { scopes } }));
    } else if (operation === "revoke") {
      const id = requiredToken(context.parsed, 3, "credential id");
      output(await request(`/handoff-credentials/${segment(id)}`, { method: "DELETE" }));
    } else {
      throw new Error("Use credentials issue, list, or revoke.");
    }
    return;
  }
  if (
    ![
      "get",
      "export",
      "search",
      "item",
      "review",
      "edit",
      "update",
      "restore",
      "history",
      "share",
      "revoke",
      "delete",
      "transfer",
    ].includes(action)
  ) {
    throw new Error("Unknown handoff action.");
  }
  const id = requiredToken(context.parsed, 2, "handoff id");
  const path = `/handoffs/${segment(id)}`;
  const revision = numberOption(stringFlag(context.parsed, "revision"), "revision");
  const outputFormat = stringFlag(context.parsed, "format");
  if (outputFormat !== undefined && outputFormat !== "json" && outputFormat !== "markdown") {
    throw new Error("Output format must be json or markdown.");
  }
  const query = new URLSearchParams();
  if (revision !== undefined) {
    query.set("revision", String(revision));
  }
  if (action === "review") {
    output(await request(path));
  } else if (
    action === "get" &&
    !hasFlag(context.parsed, "full") &&
    !hasFlag(context.parsed, "markdown") &&
    outputFormat === undefined
  ) {
    const item = stringFlag(context.parsed, "item");
    if (item !== undefined) {
      output(await request(`${path}/items/${segment(item)}?${query}`));
    } else {
      const maxBytes = numberOption(stringFlag(context.parsed, "maxBytes"), "maxBytes");
      if (maxBytes !== undefined) {
        query.set("maxBytes", String(maxBytes));
      }
      const brief = await request(`${path}/brief?${query}`);
      if (
        brief &&
        typeof brief === "object" &&
        "format" in brief &&
        brief.format === "thingd-handoff/v2" &&
        !hasFlag(context.parsed, "json") &&
        maxBytes === undefined
      ) {
        query.set("format", "markdown");
        writeText(
          context.stdout,
          String(await request(`${path}/brief?${query}`, { markdown: true }))
        );
      } else {
        output(brief);
      }
    }
  } else if (action === "export" || action === "get" || action === "transfer") {
    if (action === "get" && stringFlag(context.parsed, "item") !== undefined) {
      throw new Error("Choose --item or --full/--markdown.");
    }
    const markdown =
      outputFormat === "markdown" ||
      (outputFormat === undefined && hasFlag(context.parsed, "markdown"));
    query.set("format", markdown ? "markdown" : "json");
    const result = await request(`${path}/export?${query}`, { markdown });
    if (action === "transfer") {
      if (stringFlag(context.parsed, "to") !== "local" || markdown) {
        throw new Error("Cloud transfer requires --to local and JSON output.");
      }
      const v2 =
        result &&
        typeof result === "object" &&
        "format" in result &&
        result.format === "thingd-handoff/v2";
      await withDb(localContext(context), async (db) =>
        output(v2 ? await importHandoffContext(db, result) : await importHandoff(db, result))
      );
    } else if (markdown) {
      writeText(context.stdout, String(result));
    } else if (action === "get") {
      if (
        result &&
        typeof result === "object" &&
        "format" in result &&
        result.format === "thingd-handoff/v2"
      ) {
        output(result);
        return;
      }
      const portable = result as {
        format: string;
        revision: number;
        id: string;
        created_at: string;
        handoff: Record<string, unknown>;
      };
      const { handoff, ...metadata } = portable;
      output({ ...metadata, ...handoff });
    } else {
      output(result);
    }
  } else if (action === "item") {
    const item = requiredToken(context.parsed, 3, "item id");
    for (const name of ["offset", "maxBytes"]) {
      const value = numberOption(stringFlag(context.parsed, name), name);
      if (value !== undefined) {
        query.set(name, String(value));
      }
    }
    output(await request(`${path}/items/${segment(item)}?${query}`));
  } else if (action === "search") {
    output(
      await request(`${path}/search`, {
        method: "POST",
        body: { query: context.parsed.tokens.slice(3).join(" "), revision },
      })
    );
  } else if (action === "history") {
    for (const name of ["before", "limit"]) {
      const value = numberOption(stringFlag(context.parsed, name), name);
      if (value !== undefined) {
        query.set(name, String(value));
      }
    }
    output(await request(`${path}/draft-history?${query}`));
  } else if (action === "update" || action === "restore") {
    const expectedRevision = numberOption(
      stringFlag(context.parsed, "expected-revision"),
      "expected-revision"
    );
    if (!expectedRevision) {
      throw new Error("Provide --expected-revision <n>.");
    }
    if (action === "restore") {
      if (!revision) {
        throw new Error("Provide --revision <n>.");
      }
      output(
        await request(`${path}/draft-restore`, {
          method: "POST",
          body: { expectedRevision, revision },
        })
      );
    } else {
      output(
        await request(`${path}/draft-revision`, {
          method: "PUT",
          body: {
            expectedRevision,
            handoff: await readContextInput(context, stringFlag(context.parsed, "file")),
          },
        })
      );
    }
  } else if (action === "edit") {
    const version = numberOption(stringFlag(context.parsed, "version"), "version");
    if (!version) {
      throw new Error("Review the draft and provide --version <n>.");
    }
    output(
      await request(`${path}/draft`, {
        method: "PUT",
        body: {
          version,
          handoff: await readContextInput(context, stringFlag(context.parsed, "file")),
        },
      })
    );
  } else if (action === "share") {
    const version = numberOption(stringFlag(context.parsed, "version"), "version");
    if (!version) {
      throw new Error("Review the draft and provide --version <n>.");
    }
    const itemIds = context.parsed.flags.get("item");
    output(
      await request(`${path}/share`, {
        method: "POST",
        body: {
          version,
          mode: hasFlag(context.parsed, "bearer") ? "bearer" : "authenticated",
          itemIds,
        },
      })
    );
  } else if (action === "revoke") {
    const grant = requiredToken(context.parsed, 3, "grant id");
    output(await request(`${path}/grants/${segment(grant)}`, { method: "DELETE" }));
  } else if (action === "delete") {
    output(await request(path, { method: "DELETE" }));
  }
}

export async function runHandoff(context: CliContext): Promise<void> {
  const action = requiredToken(context.parsed, 1, "handoff action");
  for (const name of [
    "path",
    "driver",
    "url",
    "file",
    "item",
    "limit",
    "offset",
    "revision",
    "version",
    "expected-revision",
    "before",
    "maxBytes",
    "to",
    "scopes",
  ]) {
    if (context.parsed.booleans.has(name)) {
      throw new Error(`Provide a value for --${name}.`);
    }
  }
  if (action === "share") {
    if (context.parsed.tokens.length !== 3) {
      throw new Error("Share requires exactly one handoff ID.");
    }
    const allowed = new Set([
      "version",
      "item",
      "bearer",
      "pretty",
      "json",
      "local",
      "path",
      "driver",
      "url",
    ]);
    for (const name of [...context.parsed.flags.keys(), ...context.parsed.booleans]) {
      if (!allowed.has(name)) {
        throw new Error(`Unknown share option --${name}.`);
      }
    }
  }
  if (["upload", "read", "read-item", "read-search"].includes(action)) {
    await runLink(context, action);
    return;
  }
  const destination = {
    local: hasFlag(context.parsed, "local"),
    path: stringFlag(context.parsed, "path"),
    driver: stringFlag(context.parsed, "driver"),
    url: stringFlag(context.parsed, "url"),
  };
  const config = readCloudConfig();
  if (
    !config &&
    existsSync(cloudConfigPath()) &&
    cloudHandoffSelected(destination, context.env, {})
  ) {
    throw new Error("Cloud configuration is invalid. Run `thingd cloud login` again.");
  }
  const selected = cloudHandoffSelected(destination, context.env, config);
  const transferTarget = action === "transfer" ? stringFlag(context.parsed, "to") : undefined;
  if (action === "transfer" && transferTarget !== "local" && transferTarget !== "cloud") {
    throw new Error("Provide --to local or --to cloud.");
  }
  // For transfers, --path identifies the local side of the copy.
  if (transferTarget === "local" || (action !== "transfer" && selected)) {
    await runCloudHandoff(context, action);
    return;
  }
  context =
    hasFlag(context.parsed, "local") ||
    stringFlag(context.parsed, "path") !== undefined ||
    context.env.THINGD_PATH ||
    (stringFlag(context.parsed, "driver") && stringFlag(context.parsed, "driver") !== "cloud") ||
    (context.env.THINGD_DRIVER && context.env.THINGD_DRIVER !== "cloud")
      ? localContext(context)
      : context;
  if (action === "transfer") {
    if (stringFlag(context.parsed, "to") !== "cloud") {
      throw new Error("Local transfer requires --to cloud.");
    }
    const id = requiredToken(context.parsed, 2, "handoff id");
    const cloud = await resolveHandoffCloud(readCloudConfig(), context.env);
    await withDb(localContext(context), async (db) => {
      const record = await readHandoffContext(db, id);
      const portable =
        record.format === "thingd-handoff/v2"
          ? exportHandoffContext(record)
          : prepareHandoffImport(exportHandoff(await getHandoff(db, id)));
      writeJson(
        context.stdout,
        await handoffRequest(new URL(`${cloud.origin}${cloud.root}/handoffs`), {
          method: "POST",
          token: cloud.token,
          body: portable,
        }),
        context.pretty
      );
    });
    return;
  }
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
  if (action === "update" || action === "restore") {
    const id = requiredToken(context.parsed, 2, "handoff id");
    const expected = numberOption(
      stringFlag(context.parsed, "expected-revision"),
      "expected-revision"
    );
    if (!expected) {
      throw new Error("Provide --expected-revision <n>.");
    }
    let input =
      action === "restore"
        ? numberOption(stringFlag(context.parsed, "revision"), "revision")
        : await readContextInput(context, stringFlag(context.parsed, "file"));
    if (input === undefined) {
      throw new Error("Provide --revision <n>.");
    }
    if (
      action === "update" &&
      input &&
      typeof input === "object" &&
      !("fields" in input) &&
      !("source" in input)
    ) {
      input = { fields: input };
    }
    await withDb(context, async (db) => {
      writeJson(
        context.stdout,
        await updateHandoffContext(db, id, expected, input, action === "restore"),
        context.pretty
      );
    });
    return;
  }
  if (action === "create" || action === "import") {
    const input =
      action === "import"
        ? await readInput(context, stringFlag(context.parsed, "file"))
        : await readContextInput(context, stringFlag(context.parsed, "file"));
    await withDb(context, async (db) => {
      writeJson(
        context.stdout,
        action === "import"
          ? input &&
            typeof input === "object" &&
            "format" in input &&
            input.format === "thingd-handoff/v2"
            ? await importHandoffContext(db, input)
            : await importHandoff(db, input)
          : input && typeof input === "object" && !("fields" in input) && !("source" in input)
            ? await createHandoff(db, input)
            : await createHandoffContext(db, input),
        context.pretty
      );
    });
    return;
  }
  if (action === "history") {
    const id = requiredToken(context.parsed, 2, "handoff id");
    await withDb(context, async (db) => {
      writeJson(
        context.stdout,
        await listHandoffRevisions(
          db,
          id,
          numberOption(stringFlag(context.parsed, "limit"), "limit"),
          numberOption(stringFlag(context.parsed, "offset"), "offset")
        ),
        context.pretty
      );
    });
    return;
  }
  if (!["export", "get", "search"].includes(action)) {
    throw new Error(
      "This handoff action requires Cloud. Run `thingd cloud login` and select an instance."
    );
  }
  const id = requiredToken(context.parsed, 2, "handoff id");
  await withDb(context, async (db) => {
    if (action === "export") {
      const record = await readHandoffContext(db, id);
      writeJson(
        context.stdout,
        record.format === "thingd-handoff/v2"
          ? exportHandoffContext(record)
          : exportHandoff(await getHandoff(db, id)),
        context.pretty
      );
    } else if (action === "get") {
      if (hasFlag(context.parsed, "full") && stringFlag(context.parsed, "item") !== undefined) {
        throw new Error("Choose --full or --item");
      }
      if (stringFlag(context.parsed, "item") !== undefined && hasFlag(context.parsed, "markdown")) {
        throw new Error("Use JSON output to read a single item");
      }
      const revision = numberOption(stringFlag(context.parsed, "revision"), "revision");
      const handoff = await readHandoffContext(db, id, revision);
      const format = stringFlag(context.parsed, "format");
      if (format !== undefined && format !== "markdown" && format !== "json") {
        throw new Error("Output format must be json or markdown.");
      }
      if (
        (format === "markdown" ||
          (format === undefined &&
            (handoff.format === "thingd-handoff/v2" || hasFlag(context.parsed, "markdown")))) &&
        !hasFlag(context.parsed, "json") &&
        !hasFlag(context.parsed, "full") &&
        !stringFlag(context.parsed, "item")
      ) {
        writeText(
          context.stdout,
          handoff.format === "thingd-handoff/v2"
            ? renderHandoffContext(handoff)
            : renderHandoffMarkdown(handoff)
        );
      } else {
        const itemId = stringFlag(context.parsed, "item");
        if (itemId !== undefined && handoff.format === "thingd-handoff/v2") {
          const item = (handoff.fields as { items?: Array<{ id: string }> }).items?.find(
            (entry) => entry.id === itemId
          );
          if (!item) {
            throw new Error("Handoff item not found.");
          }
          writeJson(context.stdout, item, context.pretty);
        } else {
          writeJson(
            context.stdout,
            handoff.format === "thingd-handoff/v1" &&
              revision === undefined &&
              !hasFlag(context.parsed, "full")
              ? await readHandoffBrief(db, id, itemId)
              : handoff,
            context.pretty
          );
        }
      }
    } else if (action === "search") {
      const query = context.parsed.tokens.slice(3).join(" ");
      const record = await readHandoffContext(db, id);
      const results =
        record.format === "thingd-handoff/v2"
          ? searchHandoffItems((record.fields as { items?: unknown }).items, query)
          : await searchHandoff(db, id, query);
      writeJson(context.stdout, results, context.pretty);
    } else {
      throw new Error("Unknown handoff action. Use create, get, search, list, export, or import.");
    }
  });
}
