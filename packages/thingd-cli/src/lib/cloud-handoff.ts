import { cloudFetch, listInstances, secureCloudUrl } from "./cloud-api.js";
import { type CloudConfig, readCloudConfig, writeCloudConfig } from "./cloud-config.js";

const DEFAULT_CLOUD_URL = "https://api.thingd.cloud";

export function safeHandoffUrl(value: string): URL {
  return secureCloudUrl(value);
}

export function cloudHandoffSelected(
  flags: { local: boolean; path?: string; driver?: string; url?: string },
  env: Record<string, string | undefined>,
  config: CloudConfig | null
): boolean {
  if (flags.local) {
    return false;
  }
  const driver = flags.driver ?? env.THINGD_DRIVER;
  if (flags.url !== undefined && driver === "cloud") {
    throw new Error(
      "Use Cloud login and instance selection for hosted handoffs; --url targets a separate Thingd store."
    );
  }
  if (flags.path !== undefined || flags.url !== undefined || env.THINGD_PATH) {
    return false;
  }
  if (driver !== undefined) {
    return driver === "cloud";
  }
  return Boolean(env.THINGD_CLOUD_TOKEN || config);
}

export async function resolveHandoffCloud(
  config: CloudConfig | null = readCloudConfig(),
  env: Record<string, string | undefined> = process.env,
  saveConfig: (config: CloudConfig) => void = writeCloudConfig
) {
  if (env.THINGD_CLOUD_TOKEN) {
    if (!env.THINGD_CLOUD_PROJECT || !env.THINGD_CLOUD_INSTANCE) {
      throw new Error("Set THINGD_CLOUD_PROJECT and THINGD_CLOUD_INSTANCE to Cloud IDs.");
    }
    config = {
      url: env.THINGD_CLOUD_URL ?? DEFAULT_CLOUD_URL,
      userToken: env.THINGD_CLOUD_TOKEN,
      projectId: env.THINGD_CLOUD_PROJECT,
      instanceId: env.THINGD_CLOUD_INSTANCE,
    };
  }
  if (!config || !(config.userToken ?? config.token ?? config.apiKey)) {
    throw new Error("Cloud login required. Run `thingd cloud login`.");
  }
  if (!config.projectId || !(config.instanceId || config.instanceSlug)) {
    throw new Error(
      "Select a Cloud instance with `thingd cloud instance use <project> <instance>`."
    );
  }
  const base = safeHandoffUrl(config.url ?? DEFAULT_CLOUD_URL);
  if (base.search || base.hash || base.pathname !== "/") {
    throw new Error("Cloud API URL must be an origin without a query or fragment.");
  }
  let instanceId = config.instanceId;
  if (!instanceId) {
    const { instances } = await listInstances(config, config.projectId);
    const instance = instances.find((entry) => entry.slug === config.instanceSlug);
    if (!instance) {
      throw new Error(
        "Selected Cloud instance was not found. Run `thingd cloud instance use` again."
      );
    }
    instanceId = instance.id;
    saveConfig({ ...config, instanceId });
  }
  const token = config.userToken ?? config.token ?? config.apiKey ?? "";
  const root = `/projects/${segment(config.projectId)}/instances/${segment(instanceId)}`;
  return { origin: base.origin, token, root };
}

export function segment(value: string): string {
  if (!value || value === "." || value === "..") {
    throw new Error("Invalid handoff identifier.");
  }
  return encodeURIComponent(value);
}

export async function handoffRequest(
  url: URL,
  options: { method?: string; token?: string; body?: unknown; markdown?: boolean } = {},
  fetcher: typeof fetch = fetch
): Promise<unknown> {
  const headers: Record<string, string> = {};
  if (options.token) {
    headers.authorization = `Bearer ${options.token}`;
  }
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  if (options.markdown) {
    headers.accept = "text/markdown";
  }
  let response: Response;
  try {
    response = await cloudFetch(
      url,
      {
        method: options.method ?? "GET",
        headers,
        ...(options.body === undefined ? {} : { body: JSON.stringify(options.body) }),
      },
      fetcher
    );
  } catch {
    throw new Error("Cloud handoff request failed. Check connectivity and link validity.");
  }
  if (!response.ok) {
    const hint =
      response.status === 401
        ? " Run `thingd cloud login` again."
        : response.status === 409
          ? " Read the draft again before retrying."
          : "";
    throw new Error(`Cloud handoff request failed (HTTP ${response.status}).${hint}`);
  }
  try {
    return options.markdown ? await response.text() : await response.json();
  } catch {
    throw new Error("Invalid Cloud handoff response.");
  }
}

export function handoffLink(value: string, kind: "read" | "upload"): URL {
  const url = safeHandoffUrl(value);
  const pattern = new RegExp(`^/handoff-links/${kind}/[a-zA-Z0-9-]+/[a-zA-Z0-9-]+$`);
  if (!pattern.test(url.pathname) || !url.searchParams.get("token") || url.hash) {
    throw new Error("Invalid handoff URL.");
  }
  return url;
}
