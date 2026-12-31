import { readFileSync } from "node:fs";
import { defineConfig } from "vitepress";

import { MCP_TOOL_COUNT as mcpToolCount } from "../../packages/thingd/src/constants";

const packageVersion = JSON.parse(
  readFileSync(new URL("../../package.json", import.meta.url), "utf8")
).version as string;

export default defineConfig({
  title: "thingd — Open-Source Rust Data Engine for AI Agents",
  description: `thingd is an open-source Rust data engine for AI agents. Object-shaped storage, durable queues, event streams, full-text search, and MCP access. Deploy via Docker, embed in Node.js, or run as a sidecar. Built by Sayan Mohsin.`,
  base: "/",
  lang: "en-US",

  head: [
    ["link", { rel: "icon", type: "image/svg+xml", href: "/favicon.svg" }],
    ["meta", { name: "theme-color", content: "#07090b" }],
    [
      "meta",
      { property: "og:title", content: "thingd — Open-Source Rust Data Engine for AI Agents" },
    ],
    [
      "meta",
      {
        property: "og:description",
        content: `Object-shaped storage, durable queues, event streams, full-text search, and MCP access. Built by Sayan Mohsin.`,
      },
    ],
    ["meta", { name: "twitter:card", content: "summary_large_image" }],
  ],
  transformHead({ pageData }) {
    const path = pageData.relativePath.replace(/(^|\/)index\.md$/, "$1").replace(/\.md$/, ".html");
    return [["link", { rel: "canonical", href: `https://engine.thingd.cloud/${path}` }]];
  },

  themeConfig: {
    mcpToolCount,
    packageVersion,
    logo: "/logo.svg",
    siteTitle: "",

    search: {
      provider: "local",
    },

    nav: [
      { text: "Get Started", link: "/quickstart" },
      { text: "API Reference", link: "/api-spec/" },
      {
        text: "Explore",
        items: [
          { text: "CLI Reference", link: "/cli-reference" },
          { text: "Docker Setup", link: "/docker-hub" },
          { text: "MCP Server", link: "/mcp-server" },
          { text: "Agent Setup", link: "/agent-setup" },
          { text: "Operations", link: "/operations" },
          { text: "ThingDB", link: "/storage-backends#thingdb" },
          { text: "Storage Backends", link: "/storage-backends" },
          { text: "PostgreSQL Shadow Mode", link: "/shadow-mode" },
          { text: "Shadow Provider Guide", link: "/shadow-provider-guide" },
          { text: "Security", link: "/security" },
          { text: "FAQ", link: "/faq" },
        ],
      },
      {
        text: "Links",
        items: [
          {
            text: "GitHub",
            link: "https://github.com/sayanmohsin/thingd",
          },
          {
            text: "npm (SDK)",
            link: "https://www.npmjs.com/package/@thingd/sdk",
          },
          {
            text: "npm (ThingDB)",
            link: "https://www.npmjs.com/package/@thingd/thingdb",
          },
          {
            text: "Docker Hub",
            link: "https://hub.docker.com/r/sayanmohsin/thingd",
          },
          {
            text: "thingd Cloud",
            link: "https://thingd.cloud",
          },
        ],
      },
    ],

    sidebar: [
      {
        text: "Getting Started",
        items: [
          { text: "Quick Start", link: "/quickstart" },
          { text: "Schema Files", link: "/schema" },
          { text: "Why thingd?", link: "/why-thingd" },
          { text: "Capability catalog", link: "/capabilities" },
          { text: "FAQ", link: "/faq" },
          { text: "Release Process", link: "/release" },
        ],
      },
      {
        text: "Guides",
        items: [
          { text: "Embed locally", link: "/quickstart" },
          { text: "Run a sidecar", link: "/docker-runtime" },
          { text: "Connect an agent", link: "/agent-setup" },
          { text: "Agent handoffs", link: "/guides/agent-handoffs" },
          { text: "Bun native SDK", link: "/bun-native" },
          { text: "Bun and Hono", link: "/bun-hono" },
          { text: "Atomic Writes and Events", link: "/guides/atomic-writes" },
          { text: "Change Subscriptions", link: "/guides/change-subscriptions" },
          { text: "Queue Deep Dive", link: "/guides/queues" },
          { text: "Clipboard history", link: "/use-cases/clipbuf" },
          { text: "Desktop agent", link: "/use-cases/desktop-agent" },
          { text: "Cloud backup", link: "/use-cases/cloud-backup" },
        ],
      },
      {
        text: "API Reference",
        items: [
          { text: "Overview", link: "/api-spec/" },
          { text: "REST API", link: "/api-spec/rest-api" },
          { text: "Data Model", link: "/api-spec/data-model" },
          { text: "MCP Tools", link: "/api-spec/mcp-tools" },
          { text: "Handoff Format", link: "/api-spec/handoff" },
          { text: "Scheduler", link: "/api-spec/scheduler" },
          { text: "App Backend", link: "/app-backend" },
          { text: "Replication", link: "/api-spec/replication" },
          { text: "Standalone ThingDB", link: "/api-spec/thingdb" },
          { text: "Search", link: "/api-spec/search" },
          { text: "Errors", link: "/api-spec/errors" },
        ],
      },
      {
        text: "Tools & Integrations",
        items: [
          { text: "CLI Reference", link: "/cli-reference" },
          { text: "Schema Files", link: "/schema" },
          { text: "Nice Rep / Expo Setup", link: "/nice-rep" },
          { text: "Docker Runtime", link: "/docker-runtime" },
          { text: "Docker Hub", link: "/docker-hub" },
          { text: "MCP Server Setup", link: "/mcp-server" },
        ],
      },
      {
        text: "Agent Guides",
        items: [
          { text: "Agent Setup", link: "/agent-setup" },
          { text: "Implementation Guide", link: "/agent-implementation-guide" },
          { text: "Nice Code Review", link: "/nice-code" },
          { text: "Agent Patterns", link: "/agent-patterns" },
          { text: "Why Agents?", link: "/why-agents" },
        ],
      },
      {
        text: "Production",
        items: [
          { text: "Operations", link: "/operations" },
          { text: "Security", link: "/security" },
          { text: "Runtime Environment", link: "/runtime-env" },
          { text: "Storage Backends", link: "/storage-backends" },
          { text: "PostgreSQL Shadow Mode", link: "/shadow-mode" },
          { text: "Shadow Provider Guide", link: "/shadow-provider-guide" },
          { text: "Sidecar & Cluster", link: "/docker-runtime#bridge-mode" },
        ],
      },
      {
        text: "Reference",
        items: [
          { text: "Architecture", link: "/architecture" },
          { text: "Benchmarks", link: "/benchmarks" },
        ],
      },
      {
        text: "thingd Cloud",
        link: "https://thingd.cloud",
      },
    ],

    socialLinks: [{ icon: "github", link: "https://github.com/sayanmohsin/thingd" }],

    footer: {
      message:
        "Built by <a href='https://sayanmohsin.com'>Sayan Mohsin</a> · Rust core · Apache-2.0",
      copyright:
        "© 2026 Sayan Mohsin. <a href='https://thingd.cloud'>thingd Cloud</a> — managed hosting for thingd.",
    },
  },
});
