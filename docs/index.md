---
layout: home
title: thingd — Data for applications and agents
description: Build with objects, search, queues, events, and agent tools in one open-source data engine.
hero:
  name: thingd
  text: Give your software a place to remember.
  tagline: An open-source data engine for applications and AI agents. Store objects, find what matters, and keep work moving — from a local process to a self-hosted sidecar.
  actions:
    - theme: brand
      text: Start building →
      link: /quickstart
    - theme: alt
      text: Explore the API
      link: /api-spec/
    - theme: alt
      text: GitHub
      link: https://github.com/sayanmohsin/thingd
features:
  - title: Store useful things
    details: Organize JSON objects in collections, connect related records, and keep versioned state close to your application.
  - title: Find the right context
    details: Search text and vectors alongside your data, with tools that let agents discover and work with it.
  - title: Keep work moving
    details: Record events and run background jobs with queues, leases, retries, and dead-letter handling.
---

<div class="home-content">
  <section class="home-section" aria-labelledby="build-title">
    <p class="home-eyebrow">ONE ENGINE · MANY POSSIBILITIES</p>
    <h2 id="build-title">Build on a useful set of primitives.</h2>
    <p class="home-lede">A record is only the beginning. Give your application a searchable knowledge base, an event history, and a reliable way to hand off work.</p>
    <div class="home-grid">
      <article class="home-card"><span>01 / APPLICATIONS</span><h3>Keep context together</h3><p>Store notes, tasks, or customer records as objects, link related information, and search when you need it.</p><a href="/capabilities.html">Explore capabilities →</a></article>
      <article class="home-card"><span>02 / BACKGROUND WORK</span><h3>Turn intent into action</h3><p>Queue jobs for workers and use events to record what happened along the way.</p><a href="/guides/queues.html">Explore queues →</a></article>
      <article class="home-card"><span>03 / AI AGENTS</span><h3>Carry work between agents</h3><p>Save Markdown, text or JSON context, read a brief, and restore earlier revisions through the CLI or MCP.</p><a href="/guides/agent-handoffs.html">Explore agent handoffs →</a></article>
    </div>
  </section>

  <section class="home-section home-paths" aria-labelledby="paths-title">
    <div><p class="home-eyebrow">START WHERE YOU ARE</p><h2 id="paths-title">Choose your way in.</h2><p class="home-lede">Try the portable in-memory SDK first, embed a durable local store, or run a server beside your application.</p></div>
    <div class="home-path-list">
      <a href="/quickstart.html"><strong>Embed in Node.js</strong><span>Start with memory, then choose your local storage</span><b aria-hidden="true">↗</b></a>
      <a href="/bun-native.html"><strong>Use Bun 1.5</strong><span>Run the Rust native engine in your Bun process</span><b aria-hidden="true">↗</b></a>
      <a href="/docker-runtime.html"><strong>Run a sidecar</strong><span>Use the self-hosted REST and MCP server</span><b aria-hidden="true">↗</b></a>
      <a href="/agent-setup.html"><strong>Connect your agent</strong><span>Set up an MCP client and discover tools</span><b aria-hidden="true">↗</b></a>
      <a href="/guides/agent-handoffs.html"><strong>Hand off a task</strong><span>Save and retrieve context for another agent</span><b aria-hidden="true">↗</b></a>
    </div>
  </section>

  <section class="home-section home-storage" aria-labelledby="storage-title">
    <p class="home-eyebrow">UNDER THE HOOD</p>
    <h2 id="storage-title">Start local. Choose your storage.</h2>
    <p>Use disposable memory for experiments or the native engine for durable local data. RocksDB is the default durable backend; ThingDB is an experimental opt-in.</p>
    <div class="home-storage-links"><a href="/storage-backends.html">Compare storage modes →</a><a href="/architecture.html">Explore the architecture →</a><a href="/api-spec/thingdb.html">Explore standalone ThingDB →</a></div>
    <p class="home-note">ThingDB is also available as an embedded Rust key-value database. Its durable format is experimental and has no pre-1.0 stability promise.</p>
  </section>

  <section class="home-section home-cloud" aria-labelledby="cloud-title">
    <div><p class="home-eyebrow">PREFER MANAGED HOSTING?</p><h2 id="cloud-title">Meet thingd Cloud.</h2><p>Explore hosted access, MCP endpoints, and managed backups for your Thingd projects.</p></div>
    <a class="home-cloud-link" href="https://thingd.cloud">Explore thingd Cloud →</a>
  </section>
</div>
