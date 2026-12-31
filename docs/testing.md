# Testing

Use focused tests while developing, then run the broader checks appropriate to
the change. Commands run from the repository root unless noted otherwise.
Test results describe the environment and artifacts tested; record skipped
tests and any missing services in the handoff.

## Common checks

| Change | Starting checks |
| --- | --- |
| Documentation and guidance | `pnpm check:docs` and `pnpm test:docs-governance` |
| TypeScript and workspace formatting | `pnpm check` and the affected package build |
| SDK, browser client, or native binding | `pnpm test:node` |
| CLI or dashboard | `pnpm test:cli`; run `pnpm test:browser` for browser behavior |
| Rust engine or sidecar | Focused Cargo tests, then `pnpm verify:rust` for workspace coverage |
| Published package layout | `pnpm test:package` and `pnpm test:publish-manifests` |

`pnpm verify:local` runs the fast repository and documentation checks. It does
not run the Rust or Node test suites. `pnpm verify:pr` runs the broader local
PR checks, including Rust, Node, CLI, package, and browser tests.

## Prerequisites and limits

Some tests open temporary loopback servers. Native builds may need a C/C++
toolchain and libclang. Browser tests need Playwright Chromium. See
[build performance](./build-performance.md) for installation, scoped commands,
the sidecar integration test, and CI details. A successful build alone does not
establish that an optional integration test ran.

Storage and performance changes may also require the benchmarks in
[benchmarks](./benchmarks.md), with comparable environments and recorded
results. Review documentation using [Nice Code](./nice-code.md) alongside the
project's own checks.
