# Agent instructions for public thingd

thingd is the public, open-source Rust data engine, Node.js SDK, browser/edge
client, sidecar MCP/REST server, CLI, native binding, and self-hosting docs.
thingd Cloud is a separate private repository built on the released public API.

## Repository boundary

- Put engine, SDK, CLI, MCP, REST, API-specification, self-hosting, and public
  contributor changes in this repository.
- Put auth, billing, tenants, hosted provisioning, Cloud operations, internal
  product planning, engine roadmap, private audits, and cross-repository
  handoff documents in `thingd-cloud`.
- A feature spanning both repositories gets its public contract here and its
  hosted integration in `thingd-cloud`.
- Never add private planning, customer data, credentials, or Cloud-only
  operational details to this public repository.

## Source of truth

- Public API contracts: `docs/api-spec/`.
- System structure and runtime boundaries: `docs/architecture.md`.
- Public contributor and integration guidance: `docs/agent-implementation-guide.md`.
- Public runtime behavior: source, tests, and user-facing docs in this repo.
- Private engine planning and cross-repository handoff: `thingd-cloud/docs/thingd/`.

## Implementation rules

For a public feature, update every affected layer: Rust engine, native binding,
sidecar REST/MCP, Node SDK, browser client, CLI, tests, and public docs. Keep
MCP independent from REST and keep Cloud concerns out of the engine crate.

Required workflow:

1. Inspect `git status` and preserve unrelated changes.
2. Consult `docs/architecture.md` for every repository task; read the applicable
   API spec and trace existing behavior before editing.
3. Update contracts, implementation, adapters, tests, and docs together.
4. Run focused checks, then the proportionate repository checks.
5. Review the diff and public-document boundary before handoff.

When a change affects design, architecture, behavior, interfaces, deployment,
or contributor workflows, update the affected public contracts, guides, and
`docs/architecture.md` in the same change. Check existing documentation for
stale claims and links; keep detailed behavior in its canonical contract or
guide rather than duplicating it in the architecture overview.

## Choose the owning guidance

- Engine, SDK, sidecar or storage changes: read `docs/architecture.md` and the
  relevant `docs/api-spec/` contract. Trace the affected adapters and tests.
- CLI and public UI changes: read the relevant public guide and existing
  component implementation before introducing a pattern. For the dashboard,
  also read `DESIGN.md`.
- Publishing or dependency changes: read `docs/release.md`. A local build or
  merged PR does not establish publication. Release Please publishes from
  `main` after the release PR merges.
- Hosted integration and private planning belong in the separate Cloud
  repository. Cloud may prepare against local changes, but must verify the
  public release before claiming adoption. Keep private evidence in Cloud.
- Run `pnpm check` for formatting and code standards, and `pnpm check:docs`
  for public documentation and boundary checks. Use the focused checks for
  affected interfaces and release metadata.

These entry instructions apply to Codex, OpenCode, Antigravity and Cursor.
Read the root instructions and any `AGENTS.md` files on the path to the
edited file. More specific instructions take precedence for that subtree.

## Commands

```bash
pnpm check
pnpm build
pnpm test:node
pnpm test:cli
pnpm test:rust
pnpm test:browser # Install Chromium first; see docs/build-performance.md
pnpm check:workflows # Requires Go and ShellCheck
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

Use `pnpm check:docs` for documentation and public-boundary validation.
See `docs/testing.md` for choosing focused and broader checks.

## External actions

Do not commit, push, open GitHub issues, deploy, or contact external systems
unless the user explicitly requests it. Record an engine friction point in the
private Cloud handoff/audit log when working from Cloud, then ask before filing
an external issue.

## Documentation boundary

- **TypeScript**: ESM only (`"type": "module"`), no CJS (biome `noCommonJs: error`)
- **Formatting**: double quotes, semicolons always, trailing commas es5, line width 100
- **Braces**: all if/for/while must use `{}` (even single-body lines, biome `useBlockStatements: error`)
- **Imports**: no unused imports (error)
- **Rust**: edition 2024, `cargo fmt` must pass
- **Commits**: conventionalcommits (`fix:`, `feat:`, `refactor:`, `BREAKING CHANGE:`) for Release Please

## Keeping AGENTS.md healthy

This file should stay useful but not become a dump. Rules:

1. **Update alongside code** — add learnings in the same commit as the change, not later.
2. **Prune aggressively** — when a section drifts from "hard-won lesson" to "encyclopedia reference", extract it into its own doc and link to it.
3. **Use small sections** — if a section exceeds 15-20 lines, it needs its own doc file.
4. **No binary files** — paths to screenshots/diagrams go elsewhere (issue comments, design docs).
5. **Delete stale entries** — when you upgrade deps or fix a workaround, remove the old guidance.

## Branch and pull request workflow

Use `main` as the integration branch in this repo. Create feature branches from
`main` and open every feature, fix, documentation, or maintenance pull request
against `main`. Squash-merge completed work into `main`; `main` remains the
production and release branch.

Use semantic branch prefixes such as `feature/<name>`, `fix/<name>`,
`docs/<name>`, `refactor/<name>`, `test/<name>`, or `chore/<name>`.

## Common miss patterns

- **Release dependency sync** — run `pnpm check:cargo-versions`; Release Please uses `scripts/sync-cargo-local-dependency-versions.mjs` to update every local Cargo path dependency, including `thingd-schema`.
- **MCP tool count** — update in `packages/thingd/src/constants.ts` only; VitePress docs use `{{ $themeConfig.mcpToolCount }}` from `docs/.vitepress/config.ts`
- **Sidecar REST gap** — every REST endpoint in `docs/api-spec/rest-api.md` must exist in `crates/thingd-server/src/rest.rs`
- **CLI import for DBs** — `thingd import <connection-string>` calls sidecar `POST /v1/connectors/{type}/pull`. Document flags in `docs/cli-reference.md`.

- **Sidecar MCP sync** — every MCP tool added to `packages/thingd/src/mcp/tools.ts` must also exist in `crates/thingd-server/src/mcp.rs`
- **Native binding type** — update `NativeThingStoreBinding` in `native-thing-store.ts` when adding napi methods
- **Sort/filter params** — Rust `ListObjectsOptions` changes must propagate to native binding `list_objects_json` and TypeScript `listObjects`

## Lessons from sidecar hardening session (June 2026)

### Doc audit after every change

Use `docs/capabilities.md` as the public capability index. When behavior changes,
update the owning API contract or guide and adjust the index if availability or
interfaces change. Search existing docs before adding a page. Link to the
canonical explanation and remove superseded copies after checking references.
When adding a capability, register its source paths in the catalog checker.
Run `pnpm check:docs` and `pnpm test:docs-governance`. Review advisory duplicate
and source-change findings against the implementation. `NICE-CODE.md` links
review context, and `pnpm check:docs` runs its configured guidance checks.
Review advisory link findings against the existing documentation checks. Keep
private planning and hosted business rules outside this repository.

After any implementation, audit public docs for staleness. Derive MCP tool
counts from the registries and generated metadata; historical counts are not
the current contract. Check REST response shapes, SDK errors, and endpoint paths
against their implementations.

Checklist of files to audit:
- `AGENTS.md` — remove stale claims about stubs or incomplete features
- `docs/api-spec/rest-api.md` — response shapes, error format, endpoint paths
- `docs/api-spec/mcp-tools.md` — tool count, breakdown, schemas
- `docs/api-spec/errors.md` — error codes, SDK error types
- `docs/api-spec/search.md` — search behavior and syntax
- `docs/api-spec/data-model.md` — entity shapes
- `README.md` — tool count badge, feature descriptions
- `docs/mcp-server.md` — status, tool descriptions
- `docs/faq.md` — tool count, feature questions
- `docs/cli-reference.md` — CLI commands and flags (`thingd mcp connect`, `install --antigravity`)
- `docs/agent-setup.md` — cloud MCP setup path
- `docs/quickstart.md` — cloud setup path

### Version specifier propagation

When `[workspace.package].version` bumps in `Cargo.toml`, path deps with exact version specs must follow:
Read the current dependency versions from the manifests and synchronize them
with `pnpm check:cargo-versions` after a workspace version bump.
Search with `rg 'version = "0\.xx"' crates/ packages/` after every version bump.

### Rust patterns learned

| Pattern | Do this | Not this |
|---------|---------|----------|
| Static data with `json!()` | `static FOO: LazyLock<Vec<T>> = LazyLock::new(\|\| vec![...])` | `const FOO: &[T] = &[...]` — `json!()` is not const-compatible |
| Auth middleware | Read token from `AppState` (set once at startup from config) | `std::env::var("THINGD_AUTH_TOKEN")` per request (TOCTOU race) |
| Middleware using `State` | `middleware::from_fn_with_state(Arc::clone(&state), handler)` | `middleware::from_fn(handler)` — won't compile with State extractor |
| Request timeout in axum 0.8 | `ServiceBuilder::new().layer(HandleErrorLayer::new(...)).layer(TimeoutLayer::new(...)).into_inner()` | Bare `TimeoutLayer` — error type is incompatible with axum's Router |
| CI formatting failure | Run `cargo fmt --all` and rerun the failed check | Bypassing checks with `--no-verify` |

### CLI testability

- All commands must use `writeJson(context.stdout, data, context.pretty)` not `console.log()`
- TUI should call `db.listQueues()` instead of accessing `store.queues` via `as unknown as` casts
- The `call_mcp_with()` test helper pattern in `mcp.rs` is reusable for new MCP tool tests

## Docker

The image contains a static Rust binary on `scratch`. CI compiles the binary
and copies it into the build context before `docker buildx`.

## Publishing

Releases via Release Please on main. All five npm packages (`@thingd/sdk`,
`@thingd/cli`, `@thingd/native`, `@thingd/client`, and `@thingd/thingdb`) and the
Rust crates `thingd`, `thingdb`, and `thingdb-ffi` publish in lockstep. Version
tag format: `thingd-v${version}`. Release Please opens a release PR; merging it
triggers the publication workflow. See `docs/release.md` for the full process.

Manual first publish (for new scoped packages):
```bash
pnpm --filter @thingd/sdk publish --access public --no-git-checks
pnpm --filter @thingd/cli publish --access public --no-git-checks
pnpm --filter @thingd/native publish --access public --no-git-checks
cargo publish -p thingd --features persistent,search
```

## Skills

- `/skill upgrade-deps-and-benchmark` — audit all deps, bump to latest, run benchmarks

> Audit-after-change is not a skill — use the checklist under "Doc audit after every change" above.
Public docs may explain Cloud as a product and document public Cloud endpoints,
but must not expose private roadmap status, internal audits, customer/tenant
operations, or private implementation plans. Run the boundary checker before
handoff. Do not add a second private planning copy here.
