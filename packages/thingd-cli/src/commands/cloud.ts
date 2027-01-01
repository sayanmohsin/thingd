import { execFileSync } from "node:child_process";
import * as os from "node:os";
import { createInterface } from "node:readline/promises";
import { setTimeout as sleep } from "node:timers/promises";
import pc from "picocolors";
import { type CliContext, requiredToken, stringFlag } from "../index.js";
import {
  addOrganizationMember,
  CloudApiError,
  cleanupSessions,
  createApiKey,
  createInstance,
  createOrganization,
  createProject,
  createUserToken,
  getMe,
  getOrganization,
  getProject,
  isScopedUserToken,
  listInstances,
  listOrganizationMembers,
  listOrganizations,
  listProjects,
  listUserTokens,
  pollCliAuth,
  removeOrganizationMember,
  revokeUserToken,
  startCliAuth,
  updateUserToken,
} from "../lib/cloud-api.js";
import {
  type CloudConfig,
  readCloudConfig,
  removeCloudConfig,
  writeCloudConfig,
} from "../lib/cloud-config.js";

const POLL_INTERVAL_MS = 2_000;
const POLL_TIMEOUT_MS = 5 * 60 * 1_000;

function cliApiUrl(context: CliContext): string {
  return stringFlag(context.parsed, "url") ?? process.env.THINGD_URL ?? "https://api.thingd.cloud";
}

function sanitizeBrowserUrl(url: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return null;
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return null;
  }

  // Disallow characters that can be interpreted by cmd.exe
  if (/[%"!\r\n]/.test(url)) {
    return null;
  }

  return parsed.toString();
}

function openBrowser(url: string): void {
  const safeUrl = sanitizeBrowserUrl(url);
  if (!safeUrl) {
    return;
  }

  try {
    const platform = process.platform;
    if (platform === "darwin") {
      execFileSync("open", [safeUrl], { timeout: 5_000 });
    } else if (platform === "win32") {
      execFileSync("cmd", ["/c", "start", "", safeUrl], { timeout: 5_000 });
    } else {
      execFileSync("xdg-open", [safeUrl], { timeout: 5_000 });
    }
  } catch {
    // browser open is best-effort
  }
}

function makeBaseConfig(context: CliContext): CloudConfig {
  return { url: cliApiUrl(context) };
}

export async function runCloud(context: CliContext): Promise<void> {
  const sub = requiredToken(context.parsed, 1, "subcommand");

  switch (sub) {
    case "login":
      await runLogin(context);
      return;
    case "logout":
      await runLogout(context);
      return;
    case "status":
      await runCloudStatus(context);
      return;
    case "token":
      await runToken(context);
      return;
    case "project":
      await runProject(context);
      return;
    case "instance":
      await runInstance(context);
      return;
    case "api-key":
      context.stderr.write(
        pc.yellow(
          "Deprecated. Use `thingd cloud token create` for CLI tokens. Project API keys are managed in the dashboard.\n"
        )
      );
      await runApiKey(context);
      return;
    case "org":
      await runOrg(context);
      return;
    case "app": {
      const { runCloudApp } = await import("./cloud-app.js");
      await runCloudApp(context);
      return;
    }
    case "assets": {
      const { runCloudAssets } = await import("./cloud-assets.js");
      await runCloudAssets(context);
      return;
    }
    default:
      context.stderr.write(
        `Unknown cloud subcommand: ${sub}\n` +
          "Available: login, logout, status, token, org, project, instance, api-key, app, assets\n"
      );
  }
}

function trustedVerificationUri(apiUrl: string, value: string): string {
  const api = new URL(apiUrl);
  const uri = new URL(value);
  const loopback = ["localhost", "127.0.0.1"].includes(api.hostname);
  const expected = loopback
    ? "http://localhost:5173"
    : api.hostname.startsWith("api.")
      ? `${api.protocol}//console.${api.hostname.slice(4)}${api.port ? `:${api.port}` : ""}`
      : api.origin;
  if (
    uri.origin !== expected ||
    uri.pathname !== "/cli/auth" ||
    uri.username ||
    uri.password ||
    uri.search ||
    uri.hash ||
    (uri.protocol !== "https:" && !(loopback && uri.protocol === "http:"))
  ) {
    throw new Error("Untrusted CLI verification URL.");
  }
  return uri.toString();
}

async function deviceSession(context: CliContext, config: CloudConfig): Promise<string> {
  const device = await startCliAuth(config);
  const uri = trustedVerificationUri(
    config.url ?? "https://api.thingd.cloud",
    device.verificationUri
  );
  if (uri.includes(device.code)) {
    throw new Error("Invalid CLI verification URL.");
  }
  context.stdout.write(`\n  Open ${uri} and enter code ${pc.bold(device.userCode)}\n\n`);
  if (!context.parsed.booleans.has("no-browser")) {
    openBrowser(uri);
  }
  const deadline = Date.now() + POLL_TIMEOUT_MS;
  let interval = POLL_INTERVAL_MS;
  while (Date.now() < deadline) {
    await sleep(interval);
    try {
      const result = await pollCliAuth(config, device.code);
      if ("token" in result && typeof result.token === "string" && result.token.length > 0) {
        return result.token;
      }
      if (!("status" in result) || result.status !== "pending") {
        throw new Error("Invalid CLI authorization response.");
      }
    } catch (err) {
      if (err instanceof CloudApiError && err.status === 429) {
        interval = Math.min(interval + 2_000, 15_000);
        continue;
      }
      if (err instanceof CloudApiError && err.status === 403) {
        throw new Error("CLI authorization denied.");
      }
      if (err instanceof CloudApiError && err.status === 410) {
        throw new Error("CLI authorization expired. Run thingd cloud login again.");
      }
      throw err;
    }
  }
  throw new Error("CLI authorization timed out.");
}

async function selectProject(
  context: CliContext,
  projects: Awaited<ReturnType<typeof listProjects>>["projects"]
) {
  const requested = stringFlag(context.parsed, "project");
  if (requested) {
    const project = projects.find((p) => p.id === requested || p.slug === requested);
    if (!project) {
      throw new Error("Project not found in your authorized projects.");
    }
    return project;
  }
  if (projects.length === 0) {
    throw new Error("No authorized projects found.");
  }
  const only = projects[0];
  if (projects.length === 1 && only) {
    return only;
  }
  const rl = createInterface({
    input: context.stdin as NodeJS.ReadableStream,
    output: context.stderr as NodeJS.WritableStream,
  });
  try {
    context.stderr.write("Select a project\n");
    projects.forEach((p, i) => {
      context.stderr.write(`  [${i + 1}] ${p.slug}\n`);
    });
    const choice = (await rl.question("Project number: ")).trim();
    const index = /^[0-9]+$/.test(choice) ? Number(choice) - 1 : -1;
    const project = projects[index];
    if (!project) {
      throw new Error("Invalid project selection.");
    }
    return project;
  } finally {
    rl.close();
  }
}

async function finishLogin(
  context: CliContext,
  config: CloudConfig,
  interactive = true
): Promise<void> {
  if (!config.projectId) {
    throw new Error("Project ID is required.");
  }
  const { project } = await getProject(config, config.projectId);
  if (!project?.id || !project.slug) {
    throw new Error("Invalid project response.");
  }
  config.projectId = project.id;
  config.projectSlug = project.slug;
  const { instances } = await listInstances(config, project.id);
  const available = instances.filter((instance) => instance.mcpUrl);
  const requested = stringFlag(context.parsed, "instance");
  if (requested && !available.some((i) => i.id === requested || i.slug === requested)) {
    throw new Error("Requested instance is unavailable.");
  }
  const first = available[0];
  if (first && (interactive || available.length === 1 || requested)) {
    let selected = first;
    if (requested) {
      const match = available.find((i) => i.id === requested || i.slug === requested);
      if (!match) {
        throw new Error("Requested instance is unavailable.");
      }
      selected = match;
    } else if (available.length > 1) {
      const rl = createInterface({
        input: context.stdin as NodeJS.ReadableStream,
        output: context.stderr as NodeJS.WritableStream,
      });
      try {
        context.stderr.write("Select an instance\n");
        available.forEach((inst, i) => {
          context.stderr.write(`  [${i + 1}] ${project.slug}/${inst.slug}\n`);
        });
        const choice = (await rl.question("Instance number: ")).trim();
        const index = /^[0-9]+$/.test(choice) ? Number(choice) - 1 : -1;
        const match = available[index];
        if (!match) {
          throw new Error("Invalid instance selection.");
        }
        selected = match;
      } finally {
        rl.close();
      }
    }
    config.instanceUrl = selected.mcpUrl;
    config.instanceId = selected.id;
    config.instanceSlug = selected.slug;
  }
  writeCloudConfig(config);
  context.stdout.write(pc.green(`✓ Logged in to ${project.slug}\n`));
  if (config.instanceSlug) {
    context.stdout.write(`  Instance: ${project.slug}/${config.instanceSlug}\n`);
  }
}

async function runLogin(context: CliContext): Promise<void> {
  const base = makeBaseConfig(context);
  const token = stringFlag(context.parsed, "token") ?? context.env.THINGD_CLOUD_TOKEN;
  const projectId = stringFlag(context.parsed, "project");
  if (stringFlag(context.parsed, "code") || context.parsed.tokens[2]) {
    throw new Error(
      "The old code login is unsupported. Use device login or a scoped token and --project."
    );
  }
  if (token) {
    if (!projectId || !isScopedUserToken(token)) {
      throw new Error(
        "Provide a project-scoped user token and --project for noninteractive login."
      );
    }
    await finishLogin(context, { ...base, userToken: token, projectId }, false);
    return;
  }
  const jwt = await deviceSession(context, base);
  const session = { ...base, token: jwt };
  const { projects } = await listProjects(session);
  const project = await selectProject(context, projects);
  const { user } = await getMe(session);
  const { token: userToken, userToken: metadata } = await createUserToken(
    session,
    `cli-${os.hostname()}`,
    project.id
  );
  try {
    if (!isScopedUserToken(userToken) || !metadata?.id) {
      throw new Error("Invalid scoped token response.");
    }
    await finishLogin(context, {
      ...base,
      userToken,
      tokenId: metadata.id,
      projectId: project.id,
      email: user.email,
    });
  } catch (err) {
    const id = metadata?.id;
    if (id) {
      try {
        await revokeUserToken(session, id);
      } catch {
        context.stderr.write(
          "The newly created token may still be active. Revoke it in the dashboard.\n"
        );
      }
    }
    throw err;
  }
}

async function runLogout(context: CliContext): Promise<void> {
  if (context.parsed.booleans.has("revoke") && context.parsed.booleans.has("local")) {
    throw new Error("Choose either --revoke or --local.");
  }
  const config = readCloudConfig();
  if (config?.userToken) {
    let id = config.tokenId;
    let revoke = context.parsed.booleans.has("revoke");
    if (
      !revoke &&
      !context.parsed.booleans.has("local") &&
      (context.stdin as NodeJS.ReadStream).isTTY
    ) {
      const rl = createInterface({
        input: context.stdin as NodeJS.ReadableStream,
        output: context.stderr as NodeJS.WritableStream,
      });
      try {
        revoke = /^(y|yes)$/i.test(
          (await rl.question("Sign in again to revoke this token? [y/N] ")).trim()
        );
      } finally {
        rl.close();
      }
    }
    let revoked = false;
    if (revoke) {
      try {
        const token = await deviceSession(context, { url: config.url });
        if (!id && isScopedUserToken(config.userToken)) {
          const { userTokens } = await listUserTokens({ url: config.url, token });
          const prefix = config.userToken.slice(0, 16);
          const matches = userTokens.filter(
            (t) => !t.revokedAt && t.prefix === prefix && t.projectAccess === config.projectId
          );
          const match = matches[0];
          if (matches.length === 1 && match && (context.stdin as NodeJS.ReadStream).isTTY) {
            const rl = createInterface({
              input: context.stdin as NodeJS.ReadableStream,
              output: context.stderr as NodeJS.WritableStream,
            });
            try {
              if (
                /^(y|yes)$/i.test(
                  (
                    await rl.question(`Revoke matching token ${match.name} (${match.id})? [y/N] `)
                  ).trim()
                )
              ) {
                id = match.id;
              }
            } finally {
              rl.close();
            }
          }
        }
        if (!id) {
          throw new Error("No confirmed token ID.");
        }
        await revokeUserToken({ url: config.url, token }, id);
        revoked = true;
      } catch {
        context.stderr.write("Could not revoke the remote token.\n");
      }
    }
    if (!revoked) {
      context.stderr.write("The remote token may remain active. Revoke it in the dashboard.\n");
    }
  }
  removeCloudConfig();
  context.stdout.write(pc.green("✓ Logged out locally\n"));
}

async function runCloudStatus(context: CliContext): Promise<void> {
  const config = readCloudConfig();
  if (!config) {
    context.stdout.write("Not logged in. Run thingd cloud login\n");
    return;
  }
  if (!config.projectId) {
    context.stderr.write("Saved credentials lack a project. Run thingd cloud login again.\n");
    return;
  }
  const { project } = await getProject(config, config.projectId);
  context.stdout.write(`Project: ${project.slug}\n`);
  context.stdout.write(`API: ${config.url ?? "https://api.thingd.cloud"}\n`);
  if (config.instanceSlug && config.instanceUrl) {
    context.stdout.write(
      `Instance: ${project.slug}/${config.instanceSlug}\n  ${config.instanceUrl}\n`
    );
  } else {
    context.stdout.write("Instance: none\n");
  }
}

function formatTimeAgo(iso: string): string {
  const ms = Date.now() - new Date(iso).getTime();
  const s = Math.floor(ms / 1000);
  if (s < 5) {
    return "just now";
  }
  if (s < 60) {
    return `${s}s ago`;
  }
  const m = Math.floor(s / 60);
  if (m < 60) {
    return `${m}m ago`;
  }
  const h = Math.floor(m / 60);
  if (h < 24) {
    return `${h}h ago`;
  }
  const d = Math.floor(h / 24);
  return `${d}d ago`;
}

// ── Token subcommands ────────────────────────────────────────────────

async function managementSession(context: CliContext): Promise<CloudConfig> {
  const saved = readCloudConfig();
  const base = { url: stringFlag(context.parsed, "url") ?? saved?.url ?? cliApiUrl(context) };
  const token = await deviceSession(context, base);
  return { ...base, token };
}

async function runToken(context: CliContext): Promise<void> {
  const sub = context.parsed.tokens[2];
  if (!sub || !["list", "create", "revoke", "restrict", "cleanup"].includes(sub)) {
    throw new Error(
      "Usage: thingd cloud token <list|create|revoke|restrict|cleanup>. Unrestricted tokens are unsupported."
    );
  }
  const id =
    sub === "revoke" || sub === "restrict" ? requiredToken(context.parsed, 3, "token-id") : "";
  const projectArg = sub === "restrict" ? requiredToken(context.parsed, 4, "project") : undefined;
  const session = await managementSession(context);
  if (sub === "list") {
    const { userTokens } = await listUserTokens(session);
    for (const t of userTokens.filter((t) => !t.revokedAt)) {
      context.stdout.write(
        t.id +
          "  " +
          t.name +
          "  " +
          t.prefix +
          "  " +
          t.projectAccess +
          "  " +
          formatTimeAgo(t.createdAt) +
          "\n"
      );
    }
    if (!userTokens.some((t) => !t.revokedAt)) {
      context.stdout.write("No active CLI tokens found.\n");
    }
    return;
  }
  if (sub === "create") {
    const { projects } = await listProjects(session);
    const project = await selectProject(context, projects);
    const name = context.parsed.tokens[3] ?? "cli-token";
    const { token } = await createUserToken(session, name, project.id);
    if (!isScopedUserToken(token)) {
      throw new Error("Invalid scoped token response.");
    }
    context.stdout.write(`Token created for ${project.slug}. Save it now.\n${token}\n`);
    return;
  }
  if (sub === "revoke") {
    await revokeUserToken(session, id);
    context.stdout.write(`Token revoked: ${id}\n`);
    return;
  }
  if (sub === "restrict") {
    const { projects } = await listProjects(session);
    const project = projects.find((p) => p.id === projectArg || p.slug === projectArg);
    if (!project) {
      throw new Error("Project not found in your authorized projects.");
    }
    await updateUserToken(session, id, { projectAccess: project.id });
    context.stdout.write(`Token restricted to ${project.slug}\n`);
    return;
  }
  const { removed } = await cleanupSessions(session);
  context.stdout.write(`Cleaned up ${removed} expired sessions\n`);
}

// ── Org helpers ──────────────────────────────────────────────────────

async function resolveOrg(
  config: CloudConfig,
  slugOrId: string
): Promise<{ id: string; name: string; slug: string }> {
  // Try direct ID lookup first, then assume it's a slug and list
  try {
    const { organization } = await getOrganization(config, slugOrId);
    return organization;
  } catch {
    // Fall through to slug resolution
  }

  const { organizations } = await listOrganizations(config);
  const found = organizations.find((o) => o.slug === slugOrId);
  if (!found) {
    throw new Error(`Organization not found: ${slugOrId}`);
  }
  return found;
}

async function runOrg(context: CliContext): Promise<void> {
  const saved = await requireConfig(context);
  const config = await managementSession(context);
  const action = context.parsed.tokens[2];

  if (!action || action === "list") {
    const { organizations } = await listOrganizations(config);
    if (organizations.length === 0) {
      context.stdout.write("No organizations found.\n");
      return;
    }
    for (const org of organizations) {
      const active = org.id === saved.organizationId ? pc.green(" ●") : "";
      context.stdout.write(`${pc.cyan(org.slug)}  ${org.name}${active}\n`);
    }
    return;
  }

  if (action === "create") {
    const name = requiredToken(context.parsed, 3, "name");
    const { organization } = await createOrganization(config, name);
    context.stdout.write(pc.green(`✓ Created organization: ${organization.slug}\n`));
    return;
  }

  if (action === "use") {
    const slugOrId = requiredToken(context.parsed, 3, "organization");
    const org = await resolveOrg(config, slugOrId);
    saved.organizationId = org.id;
    writeCloudConfig(saved);
    context.stdout.write(pc.green(`✓ Active organization: ${org.slug}\n`));
    return;
  }

  if (action === "members") {
    await runOrgMembers(context, config);
    return;
  }

  context.stderr.write(`Unknown org action: ${action}. Available: list, create, use, members\n`);
}

async function runOrgMembers(context: CliContext, config: CloudConfig): Promise<void> {
  const sub = context.parsed.tokens[3];

  if (!sub || sub === "list") {
    const orgSlug = requiredToken(context.parsed, 4, "organization");
    const org = await resolveOrg(config, orgSlug);
    const { members } = await listOrganizationMembers(config, org.id);
    if (members.length === 0) {
      context.stdout.write("No members found.\n");
      return;
    }
    for (const m of members) {
      context.stdout.write(`${pc.cyan(m.userId)}  ${m.role}\n`);
    }
    return;
  }

  if (sub === "add") {
    const orgSlug = requiredToken(context.parsed, 4, "organization");
    const userId = requiredToken(context.parsed, 5, "user-id");
    const role = stringFlag(context.parsed, "role") ?? "member";
    const org = await resolveOrg(config, orgSlug);
    const { member } = await addOrganizationMember(config, org.id, userId, role);
    context.stdout.write(pc.green(`✓ Added ${member.userId} as ${member.role}\n`));
    return;
  }

  if (sub === "remove") {
    const orgSlug = requiredToken(context.parsed, 4, "organization");
    const userId = requiredToken(context.parsed, 5, "user-id");
    const org = await resolveOrg(config, orgSlug);
    await removeOrganizationMember(config, org.id, userId);
    context.stdout.write(pc.green(`✓ Removed ${userId}\n`));
    return;
  }

  context.stderr.write(`Unknown members action: ${sub}. Available: list, add, remove\n`);
}

async function requireConfig(context: CliContext): Promise<CloudConfig> {
  const config = readCloudConfig();
  if (!config) {
    context.stderr.write(`Not logged in. Run ${pc.cyan("thingd cloud login")} first.\n`);
    throw new Error("not_logged_in");
  }
  return config;
}

async function runProject(context: CliContext): Promise<void> {
  const config = await requireConfig(context);
  const action = requiredToken(context.parsed, 2, "action");

  if (action === "list") {
    const { projects } = await listProjects(config);
    if (projects.length === 0) {
      context.stdout.write("No projects found.\n");
      return;
    }
    for (const p of projects) {
      context.stdout.write(`${pc.cyan(p.slug)}  ${p.name}  ${pc.dim(p.createdAt.slice(0, 10))}\n`);
    }
    return;
  }

  if (action === "create") {
    const name = requiredToken(context.parsed, 3, "name");
    const session = await managementSession(context);

    // Optional --org flag for team projects
    let organizationId: string | undefined;
    const orgSlug = stringFlag(context.parsed, "org");
    if (orgSlug) {
      const org = await resolveOrg(session, orgSlug);
      organizationId = org.id;
    }

    const { project } = await createProject(session, name, organizationId);
    const ctxNote = organizationId ? ` (under org ${orgSlug})` : "";
    context.stdout.write(pc.green(`✓ Created project: ${project.slug}${ctxNote}\n`));
    return;
  }

  context.stderr.write(`Unknown project action: ${action}. Available: list, create\n`);
}

async function runInstance(context: CliContext): Promise<void> {
  const config = await requireConfig(context);
  const action = requiredToken(context.parsed, 2, "action");

  if (action === "list") {
    const projectSlug = requiredToken(context.parsed, 3, "project");
    const { projects } = await listProjects(config);
    const project = projects.find((p) => p.slug === projectSlug || p.id === projectSlug);
    if (!project) {
      context.stderr.write(pc.red(`Project not found: ${projectSlug}\n`));
      return;
    }
    const { instances } = await listInstances(config, project.id);
    if (instances.length === 0) {
      context.stdout.write("No instances found.\n");
      return;
    }
    for (const inst of instances) {
      const active = inst.mcpUrl && inst.mcpUrl === config.instanceUrl ? pc.green(" ●") : "";
      context.stdout.write(
        `${pc.cyan(inst.slug)}  ${inst.name}  ${pc.dim(inst.mcpUrl || "no URL")}${active}\n`
      );
    }
    return;
  }

  if (action === "use") {
    const projectSlug = requiredToken(context.parsed, 3, "project");
    const instanceSlug = requiredToken(context.parsed, 4, "instance");
    const { projects } = await listProjects(config);
    const project = projects.find((p) => p.slug === projectSlug || p.id === projectSlug);
    if (!project) {
      context.stderr.write(pc.red(`Project not found: ${projectSlug}\n`));
      return;
    }
    const { instances } = await listInstances(config, project.id);
    const instance = instances.find((i) => i.slug === instanceSlug || i.id === instanceSlug);
    if (!instance) {
      context.stderr.write(pc.red(`Instance not found: ${instanceSlug}\n`));
      return;
    }
    if (!instance.mcpUrl) {
      context.stderr.write(pc.red("Instance has no MCP URL. Is it running?\n"));
      return;
    }
    config.instanceUrl = instance.mcpUrl;
    config.projectId = project.id;
    config.projectSlug = project.slug;
    config.instanceSlug = instance.slug;
    config.instanceId = instance.id;
    writeCloudConfig(config);
    context.stdout.write(
      pc.green(`✓ Active instance: ${pc.cyan(project.slug)}/${pc.cyan(instance.slug)}\n`) +
        `  ${pc.dim(instance.mcpUrl)}\n`
    );
    return;
  }

  if (action === "create") {
    const projectSlug = requiredToken(context.parsed, 3, "project");
    const name = requiredToken(context.parsed, 4, "name");
    const { projects } = await listProjects(config);
    const project = projects.find((p) => p.slug === projectSlug || p.id === projectSlug);
    if (!project) {
      context.stderr.write(pc.red(`Project not found: ${projectSlug}\n`));
      return;
    }
    const { instance } = await createInstance(config, project.id, name);
    context.stdout.write(pc.green(`✓ Created instance: ${instance.slug}\n`));
    return;
  }

  context.stderr.write(`Unknown instance action: ${action}. Available: list, use, create\n`);
}

async function runApiKey(context: CliContext): Promise<void> {
  await requireConfig(context);
  const action = requiredToken(context.parsed, 2, "action");

  if (action === "create") {
    const config = await managementSession(context);
    const projectSlug = requiredToken(context.parsed, 3, "project");
    const name = context.parsed.tokens[4];
    const { projects } = await listProjects(config);
    const project = projects.find((p) => p.slug === projectSlug || p.id === projectSlug);
    if (!project) {
      context.stderr.write(pc.red(`Project not found: ${projectSlug}\n`));
      return;
    }
    const { key } = await createApiKey(config, project.id, name);
    context.stdout.write(
      pc.green(`✓ Created API key: ${key.prefix}\n`) +
        `${pc.yellow("Save this token — it won't be shown again:")}\n` +
        `${pc.bold(key.token ?? "(token not returned)")}\n`
    );
    return;
  }

  context.stderr.write(`Unknown api-key action: ${action}. Available: create\n`);
}
