import assert from "node:assert/strict";
import { createServer } from "node:http";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { homedir, tmpdir } from "node:os";
import { Readable } from "node:stream";
import test from "node:test";
import { resolveConnection, runCli } from "../dist/index.js";

const ORIGINAL_HOME = process.env.HOME;
const TEST_HOME = mkdtempSync(join(tmpdir(), "thingd-cli-cloud-test-"));
process.env.HOME = TEST_HOME;
const CLOUD_CONFIG_PATH = join(homedir(), ".thingd", "cloud-config.json");

async function run(args, env = {}, stdin) {
  let stdout = "";
  let stderr = "";

  const opts = {
    env: { THINGD_PATH: ":memory:", ...env },
    stdout: { write(c) { stdout += c; } },
    stderr: { write(c) { stderr += c; } },
  };
  if (stdin) opts.stdin = stdin;

  const code = await runCli(args, opts);

  return { code, stdout, stderr };
}

function removeCloudConfig() {
  try { unlinkSync(CLOUD_CONFIG_PATH); } catch {}
}

function withCloudConfig(token = "test-token", email = "test@example.com") {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify({ token, email }), "utf-8");
}

function connectionContext(env) {
  return {
    parsed: { tokens: [], flags: new Map(), booleans: new Set() },
    env,
    stdout: { write() {} },
    stderr: { write() {} },
    stdin: Readable.from([]),
    pretty: false,
  };
}

function listen(server) {
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
}

function close(server) {
  return new Promise((resolve, reject) => {
    server.close((error) => {
      if (error) {
        reject(error);
        return;
      }
      resolve();
    });
  });
}

test.beforeEach(() => removeCloudConfig());
test.afterEach(() => removeCloudConfig());
test.after(() => {
  if (ORIGINAL_HOME === undefined) delete process.env.HOME;
  else process.env.HOME = ORIGINAL_HOME;
  rmSync(TEST_HOME, { recursive: true, force: true });
});

test("cloud status without config shows not logged in", async () => {
  const result = await run(["cloud", "status"]);
  assert.equal(result.code, 0);
  assert.match(result.stdout, /Not logged in/);
});

test("cloud logout removes config", async () => {
  withCloudConfig();
  const result = await run(["cloud", "logout"]);
  assert.equal(result.code, 0);
  assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
});

test("base THINGD_URL preserves saved Cloud instance routing", () => {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(
    CLOUD_CONFIG_PATH,
    JSON.stringify({
      url: "https://api.thingd.cloud/",
      instanceUrl: "https://runtime.thingd.cloud/mcp",
      instanceSlug: "dev",
      token: "test-token",
    }),
    "utf-8"
  );
  const connection = resolveConnection(
    connectionContext({ THINGD_URL: "https://api.thingd.cloud" })
  );
  assert.equal(connection.path, "https://runtime.thingd.cloud");
  assert.equal(connection.instanceSlug, "dev");
});

test("cloud project list without login shows error", async () => {
  const result = await run(["cloud", "project", "list"]);
  assert.match(result.stderr, /Not logged in/);
});

test("cloud assets upload sends bounded bytes through authenticated Cloud", async () => {
  const file = join(tmpdir(), `thingd-test-${process.pid}.webp`);
  const bytes = Buffer.from("RIFF0000WEBPtest");
  writeFileSync(file, bytes);
  const calls = [];
  const asset = {
    id: "ast_0123456789abcdef0123456789abcdef",
    projectId: "p1",
    fileName: "exercise.webp",
    contentType: "image/webp",
    sizeBytes: bytes.byteLength,
    sha256: "test-sha",
    status: "ready",
    url: "https://api.thingd.cloud/v1/assets/ast_0123456789abcdef0123456789abcdef/exercise.webp",
    createdAt: "2026-09-23T00:00:00.000Z",
  };
  const server = createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    calls.push({ method: req.method, url: req.url, headers: req.headers, body: Buffer.concat(chunks) });
    res.setHeader("Content-Type", "application/json");
    if (req.method === "GET" && req.url === "/projects") {
      res.end(JSON.stringify({ projects: [{ id: "p1", slug: "nice-rep" }] }));
    } else if (req.method === "POST" && req.url === "/projects/p1/assets/uploads") {
      res.end(JSON.stringify({ uploadId: "upl_0123456789abcdef0123456789abcdef", expiresAt: "2026-09-23T00:10:00Z", maxBytes: 2097152 }));
    } else if (req.method === "PUT" && req.url === "/projects/p1/assets/uploads/upl_0123456789abcdef0123456789abcdef") {
      res.end(JSON.stringify({ asset, reused: false }));
    } else {
      res.statusCode = 404;
      res.end(JSON.stringify({ error: "not_found" }));
    }
  });
  await listen(server);
  try {
    withCloudConfig();
    const port = server.address().port;
    const config = JSON.parse(readFileSync(CLOUD_CONFIG_PATH, "utf8"));
    config.url = `http://127.0.0.1:${port}`;
    writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify(config), "utf-8");
    const result = await run(["cloud", "assets", "upload", "--project", "nice-rep", "--file", file]);
    assert.equal(result.code, 0, result.stderr);
    assert.match(result.stdout, /https:\/\/api\.thingd\.cloud\/v1\/assets/);
    assert.deepEqual(calls.map((call) => `${call.method} ${call.url}`), [
      "GET /projects",
      "POST /projects/p1/assets/uploads",
      "PUT /projects/p1/assets/uploads/upl_0123456789abcdef0123456789abcdef",
    ]);
    assert.equal(calls[2].body.toString(), bytes.toString());
    assert.equal(calls[2].headers["content-type"], "application/octet-stream");
    assert.equal(calls[2].headers.authorization, "Bearer test-token");
    assert.equal(calls[1].headers.authorization, "Bearer test-token");
    assert.equal(JSON.stringify(calls).includes("uploadUrl"), false);
    assert.doesNotMatch(result.stdout, /mock-token|uploadUrl/);
  } finally {
    unlinkSync(file);
    await close(server);
  }
});

test("cloud assets reject a mismatched local image signature before making requests", async () => {
  const file = join(tmpdir(), `thingd-invalid-image-${process.pid}.png`);
  writeFileSync(file, Buffer.from("not a png"));
  withCloudConfig();
  const originalFetch = globalThis.fetch;
  let fetchCount = 0;
  globalThis.fetch = async (...args) => {
    fetchCount += 1;
    return originalFetch(...args);
  };
  try {
    const result = await run(["cloud", "assets", "upload", "--project", "nice-rep", "--file", file]);
    assert.notEqual(result.code, 0);
    assert.match(result.stderr, /signature/);
    assert.equal(fetchCount, 0);
  } finally {
    globalThis.fetch = originalFetch;
    unlinkSync(file);
  }
});


const scopedToken = "md_user_0123456789abcdef0123_" + "a".repeat(32);
const project = { id: "prj_123", slug: "test-proj", name: "Test", createdAt: "2026-01-01T00:00:00Z" };
const device = {
  code: "a".repeat(64),
  userCode: "ABCDEF12",
  verificationUri: "http://localhost:5173/cli/auth",
};
const apiUrl = "http://127.0.0.1:8787";

async function withMockCloud(handler, action) {
  const original = globalThis.fetch;
  const calls = [];
  globalThis.fetch = async (url, options = {}) => {
    const path = new URL(url).pathname;
    const call = {
      path,
      method: options.method ?? "GET",
      headers: options.headers ?? {},
      body: options.body ? JSON.parse(options.body) : undefined,
    };
    calls.push(call);
    const result = await handler(call);
    return new Response(JSON.stringify(result.body), {
      status: result.status ?? 200,
      headers: { "content-type": "application/json" },
    });
  };
  try {
    await action(calls);
  } finally {
    globalThis.fetch = original;
  }
}

test("scoped noninteractive login validates project and discovers instances", async () => {
  await withMockCloud(({ path }) => {
    if (path === "/projects/prj_123") return { body: { project } };
    if (path === "/projects/prj_123/instances") return { body: { instances: [
      { id: "i1", slug: "one", mcpUrl: "https://example.com/one" },
      { id: "i2", slug: "two", mcpUrl: "https://example.com/two" },
    ] } };
    throw new Error("Unexpected request: " + path);
  }, async (calls) => {
    const result = await run(["cloud", "login", "--project", "prj_123", "--url", apiUrl], {
      THINGD_CLOUD_TOKEN: scopedToken,
    });
    assert.equal(result.code, 0, result.stderr);
    assert.deepEqual(calls.map((c) => c.path), ["/projects/prj_123", "/projects/prj_123/instances"]);
    assert.ok(calls.every((c) => c.headers.authorization === "Bearer " + scopedToken));
    const config = JSON.parse(readFileSync(CLOUD_CONFIG_PATH, "utf8"));
    assert.equal(config.userToken, scopedToken);
    assert.equal(config.projectId, project.id);
    assert.equal(config.instanceId, undefined);
    assert.doesNotMatch(result.stdout + result.stderr, /md_user_/);
    const status = await run(["cloud", "status"]);
    assert.match(status.stdout, /test-proj/);
    const list = await run(["cloud", "project", "list"]);
    assert.match(list.stdout, /test-proj/);
  });
});

test("failed scoped validation never replaces existing credentials", async () => {
  withCloudConfig("previous");
  const previous = readFileSync(CLOUD_CONFIG_PATH, "utf8");
  await withMockCloud(() => ({ status: 403, body: { error: "forbidden" } }), async () => {
    const result = await run(["cloud", "login", "--project", "other", "--token", scopedToken, "--url", apiUrl]);
    assert.notEqual(result.code, 0);
    assert.equal(readFileSync(CLOUD_CONFIG_PATH, "utf8"), previous);
    assert.doesNotMatch(result.stdout + result.stderr, /md_user_/);
  });
});

test("device login scopes the issued token and keeps polling secret out of output", async () => {
  await withMockCloud(({ path, body }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") {
      assert.equal(body.code, device.code);
      return { body: { token: "temporary-session" } };
    }
    if (path === "/projects") return { body: { projects: [project] } };
    if (path === "/users/me") return { body: { user: { email: "test@example.com" } } };
    if (path === "/auth/user-tokens") {
      assert.equal(body.projectAccess, project.id);
      return { body: { token: scopedToken, userToken: { id: "utk_123" } } };
    }
    if (path === "/projects/prj_123") return { body: { project } };
    if (path === "/projects/prj_123/instances") return { body: { instances: [] } };
    throw new Error("Unexpected request: " + path);
  }, async () => {
    const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
    assert.equal(result.code, 0, result.stderr);
    assert.match(result.stdout, /ABCDEF12/);
    assert.doesNotMatch(result.stdout + result.stderr, new RegExp(device.code));
    assert.equal(JSON.parse(readFileSync(CLOUD_CONFIG_PATH, "utf8")).tokenId, "utk_123");
  });
});

test("device login rejects legacy and untrusted verification responses", async () => {
  for (const response of [{ code: device.code }, { ...device, verificationUri: "https://evil.example/cli/auth" }]) {
    await withMockCloud(() => ({ body: response }), async (calls) => {
      const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
      assert.notEqual(result.code, 0);
      assert.equal(calls.length, 1);
      assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
      assert.doesNotMatch(result.stdout + result.stderr, new RegExp(device.code));
    });
  }
});

test("device denial does not save credentials", async () => {
  await withMockCloud(({ path }) => path === "/auth/cli/start"
    ? { body: device }
    : { status: 403, body: { error: "access_denied" } }, async () => {
    const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
    assert.notEqual(result.code, 0);
    assert.match(result.stderr, /denied/i);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
  });
});

test("logout reauthenticates before revoking the saved record ID", async () => {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify({ userToken: scopedToken, tokenId: "utk_123", url: apiUrl }));
  await withMockCloud(({ path, method, headers }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") return { body: { token: "temporary-session" } };
    if (path === "/auth/user-tokens/utk_123" && method === "DELETE") {
      assert.equal(headers.authorization, "Bearer temporary-session");
      return { body: { ok: true } };
    }
    throw new Error("Unexpected request: " + path);
  }, async () => {
    const result = await run(["cloud", "logout", "--revoke", "--no-browser"]);
    assert.equal(result.code, 0, result.stderr);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
    assert.doesNotMatch(result.stderr, /remain active/);
  });
});

test("local logout warns about the remote token", async () => {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify({ userToken: scopedToken, tokenId: "utk_123" }));
  const result = await run(["cloud", "logout", "--local"]);
  assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
  assert.match(result.stderr, /remote token may remain active/);
});

test("expired device authorization fails without saving", async () => {
  await withMockCloud(({ path }) => path === "/auth/cli/start"
    ? { body: device }
    : { status: 410, body: { error: "invalid_code" } }, async () => {
    const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
    assert.notEqual(result.code, 0);
    assert.match(result.stderr, /expired/i);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
  });
});

test("token management uses a fresh session and rejects unrestricted creation", async () => {
  await withMockCloud(({ path, method, headers, body }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") return { body: { token: "temporary-session" } };
    if (path === "/projects") {
      assert.equal(headers.authorization, "Bearer temporary-session");
      return { body: { projects: [project] } };
    }
    if (path === "/auth/user-tokens" && method === "POST") {
      assert.equal(headers.authorization, "Bearer temporary-session");
      assert.equal(body.projectAccess, project.id);
      return { body: { token: scopedToken, userToken: { id: "utk_123" } } };
    }
    throw new Error("Unexpected request: " + path);
  }, async (calls) => {
    const rejected = await run(["cloud", "token", "unrestricted", "utk_123", "--url", apiUrl]);
    assert.notEqual(rejected.code, 0);
    assert.equal(calls.length, 0);
    const result = await run(["cloud", "token", "create", "automation", "--project", project.id, "--no-browser", "--url", apiUrl]);
    assert.equal(result.code, 0, result.stderr);
    assert.ok(result.stdout.includes(scopedToken));
  });
});

test("failed revocation still clears local credentials and warns", async () => {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify({ userToken: scopedToken, tokenId: "utk_123", url: apiUrl }));
  await withMockCloud(({ path }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") return { body: { token: "temporary-session" } };
    return { status: 404, body: { error: "not_found" } };
  }, async () => {
    const result = await run(["cloud", "logout", "--revoke", "--no-browser"]);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
    assert.match(result.stderr, /remote token may remain active/);
  });
});

test("organization selection uses a fresh session without saving it", async () => {
  mkdirSync(join(homedir(), ".thingd"), { recursive: true });
  writeFileSync(CLOUD_CONFIG_PATH, JSON.stringify({ userToken: scopedToken, projectId: project.id, url: apiUrl }));
  await withMockCloud(({ path, headers }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") return { body: { token: "temporary-session" } };
    if (path === "/organizations/org_123") {
      assert.equal(headers.authorization, "Bearer temporary-session");
      return { body: { organization: { id: "org_123", slug: "team", name: "Team" } } };
    }
    throw new Error("Unexpected request: " + path);
  }, async () => {
    const result = await run(["cloud", "org", "use", "org_123", "--no-browser"]);
    assert.equal(result.code, 0, result.stderr);
    const saved = JSON.parse(readFileSync(CLOUD_CONFIG_PATH, "utf8"));
    assert.equal(saved.userToken, scopedToken);
    assert.equal(saved.token, undefined);
    assert.equal(saved.organizationId, "org_123");
  });
});

test("device polling backs off after throttling", async () => {
  let polls = 0;
  await withMockCloud(({ path }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") {
      polls++;
      return polls === 1
        ? { status: 429, body: { error: "slow_down" } }
        : { status: 403, body: { error: "access_denied" } };
    }
    throw new Error("Unexpected request: " + path);
  }, async () => {
    const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
    assert.equal(polls, 2);
    assert.match(result.stderr, /denied/i);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
  });
});

test("failed project validation revokes a newly issued token", async () => {
  await withMockCloud(({ path, method, headers }) => {
    if (path === "/auth/cli/start") return { body: device };
    if (path === "/auth/cli/poll") return { body: { token: "temporary-session" } };
    if (path === "/projects") return { body: { projects: [project] } };
    if (path === "/users/me") return { body: { user: { email: "test@example.com" } } };
    if (path === "/auth/user-tokens" && method === "POST") {
      return { body: { token: scopedToken, userToken: { id: "utk_123" } } };
    }
    if (path === "/projects/prj_123") return { status: 403, body: { error: "forbidden" } };
    if (path === "/auth/user-tokens/utk_123" && method === "DELETE") {
      assert.equal(headers.authorization, "Bearer temporary-session");
      return { body: { ok: true } };
    }
    throw new Error("Unexpected request: " + path);
  }, async (calls) => {
    const result = await run(["cloud", "login", "--no-browser", "--url", apiUrl]);
    assert.notEqual(result.code, 0);
    assert.equal(existsSync(CLOUD_CONFIG_PATH), false);
    assert.ok(calls.some((c) => c.method === "DELETE" && c.path === "/auth/user-tokens/utk_123"));
  });
});
