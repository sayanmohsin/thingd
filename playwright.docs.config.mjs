import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "./tests/docs",
  use: { baseURL: "http://127.0.0.1:4179", ...devices["Desktop Chrome"] },
  webServer: {
    command: "pnpm --dir docs dev --host 127.0.0.1 --port 4179",
    url: "http://127.0.0.1:4179/",
    reuseExistingServer: false,
    timeout: 30_000,
  },
});
