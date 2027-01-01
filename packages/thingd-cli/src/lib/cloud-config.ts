import { existsSync, readFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { defaultThingdDir, ensureThingdDir } from "../paths.js";
import { replacePrivateFileSync } from "./private-files.js";

const CONFIG_FILE = "cloud-config.json";

export type CloudConfig = {
  /** Primary credential — user token (md_user_*) created on login. */
  userToken?: string;
  /** Server-assigned token record ID, when created by this CLI. */
  tokenId?: string;
  /** Email of the logged-in user. */
  email?: string;
  /** API base URL (defaults to https://api.thingd.cloud). */
  url?: string;
  /** Currently active organization context (set by `thingd cloud org use`). */
  organizationId?: string;
  /** Resolved MCP URL for the active cloud instance (auto-discovered or set by `thingd cloud instance use`). */
  instanceUrl?: string;
  /** Active project ID (set when instanceUrl is resolved). */
  projectId?: string;
  /** Active project slug (set when instanceUrl is resolved). */
  projectSlug?: string;
  /** Active instance slug (set when instanceUrl is resolved). */
  instanceSlug?: string;
  /** Active Cloud instance ID, used by hosted handoff routes. */
  instanceId?: string;
  /** @deprecated Old JWT — still read as fallback if no userToken. */
  token?: string;
  /** @deprecated Old project API key — still read as fallback if no userToken or token. */
  apiKey?: string;
};

export function cloudConfigPath(): string {
  return join(defaultThingdDir(), CONFIG_FILE);
}

export function readCloudConfig(): CloudConfig | null {
  const path = cloudConfigPath();
  if (!existsSync(path)) {
    return null;
  }
  try {
    return JSON.parse(readFileSync(path, "utf-8")) as CloudConfig;
  } catch {
    return null;
  }
}

export function writeCloudConfig(config: CloudConfig): void {
  ensureThingdDir();
  replacePrivateFileSync(cloudConfigPath(), JSON.stringify(config, null, 2));
}

/**
 * Returns the best available cloud MCP URL from saved config.
 * Only returns URL when a concrete instance endpoint is available
 * (instanceUrl) — the bare API url is not enough for MCP connections.
 */
export function resolveCloudUrl(config: CloudConfig): string | undefined {
  if (config.instanceUrl) {
    return config.instanceUrl;
  }
  return undefined;
}

export function removeCloudConfig(): void {
  try {
    unlinkSync(cloudConfigPath());
  } catch {
    // File may not exist
  }
}
