import assert from "node:assert/strict";
import { createServer } from "node:http";
import test from "node:test";
import { runCli } from "../dist/index.js";

test("SQL imports request verified TLS by default", async () => {
  const requests = [];
  const server = createServer(async (request, response) => {
    if (request.method === "POST") {
      let body = "";
      for await (const chunk of request) body += chunk;
      requests.push(JSON.parse(body));
    }
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify({ data: {} }));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const sidecar = `http://127.0.0.1:${server.address().port}`;
  try {
    for (const [source, extra, expected] of [
      ["postgres://user:pass@db.example/database", [], { host: "db.example", sslMode: "require" }],
      ["mysql://user:pass@[::1]/database", [], { host: "::1", sslMode: "require" }],
      ["db.example:5432:database:user:pass", ["--type", "postgres"], { host: "db.example", sslMode: "require" }],
      ["postgres://user:pass@db.example/database?sslmode=prefer", [], { host: "db.example", sslMode: "prefer" }],
    ]) {
      const code = await runCli(["import", source, "--collection", "items", "--sidecar", sidecar, "--list-tables", ...extra], {
        env: { THINGD_PATH: ":memory:" },
        stdout: { write() {} },
        stderr: { write() {} },
      });
      assert.equal(code, 0);
      const auth = requests.at(-1).auth;
      assert.equal(auth.host, expected.host);
      assert.equal(auth.sslMode, expected.sslMode);
    }
  } finally {
    await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
  }
});
