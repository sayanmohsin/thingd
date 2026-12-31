# Nice Code project context

Thingd is a public embedded data engine with a Rust core, Node.js SDK,
browser client, sidecar, and CLI. Hosted product behavior belongs in the
separate Thingd Cloud repository.

## Guidance

- [Agent instructions](./AGENTS.md) describe repository ownership, coding
  conventions, and verification commands.
- [Architecture](./docs/architecture.md) maps components and runtime boundaries.
- [Capabilities](./docs/capabilities.md) indexes public behavior and its sources.
- [API specifications](./docs/api-spec/index.md) own public contracts.
- [Integration guidance](./docs/agent-implementation-guide.md) covers contributor
  and agent workflows.
- [Security](./docs/security.md) and the [release process](./docs/release.md)
  describe public operational and publication guidance.
- [Dashboard design](./DESIGN.md), [testing](./docs/testing.md), and
  [contributor guidance](./CONTRIBUTING.md) cover their respective workflows.
- [Security policy](./SECURITY.md) explains private vulnerability reporting.

## Review priorities

Check public API changes across affected engine, binding, SDK, client, sidecar,
tests, and documentation layers. Keep MCP independent of REST. Verify public
release artifacts before describing a separate integration as adopting them.
Keep private planning and hosted operations out of this public repository.

Run `pnpm check:docs` for the project documentation checks and Nice Code
guidance checks. Nice Code's link findings are advisory and require review
against the repository's documentation conventions.
