# Contributing to Thingd

Thingd welcomes changes to its public engine, SDK, sidecar, clients, CLI,
self-hosting examples, and documentation. Read [architecture](./docs/architecture.md)
and the relevant [API contract](./docs/api-spec/index.md) before changing public
behavior. Hosted product implementation and private operations belong in the
separate Thingd Cloud repository.

## Setup

Install the Node.js and pnpm versions used by the repository and a Rust
toolchain compatible with the workspace. Then run `pnpm install --frozen-lockfile`.
For native build prerequisites and optional browser dependencies, see
[build performance](./docs/build-performance.md) and [testing](./docs/testing.md).

## Changes and review

1. Trace the owning layer and preserve compatibility or document the change.
2. Update affected contracts, adapters, tests, and public guides together.
3. Run the focused checks in [testing](./docs/testing.md), followed by the
   checks appropriate to the change.
4. Review the diff for generated files, secrets, and private project details.

See [agent instructions](./AGENTS.md) for repository conventions and
[Nice Code review](./docs/nice-code.md) for advisory review and guidance checks.
The [release process](./docs/release.md) describes the published branch and
release workflow. A merged change does not establish that an artifact has been
published or deployed.

For security issues, follow the [security policy](./SECURITY.md) rather than
posting vulnerability details publicly.
