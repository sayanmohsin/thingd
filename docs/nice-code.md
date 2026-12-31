# Nice Code review

Thingd uses [Nice Code](https://sayanmohsin.github.io/nice-code/) as an
advisory engineering-review layer. It reviews source patterns that ordinary
formatters, compilers, and linters cannot fully judge, including persistence,
concurrency, errors, logging, security, testing, and performance measurement.

Nice Code does not replace Thingd's authoritative checks. Cargo, Clippy,
Biome, CodeQL, cargo-deny, Rust and Node tests, documentation checks, and
storage benchmarks continue to determine whether a change is ready to merge.

## Run it locally

Install the published Nice Code package at the version declared by Thingd's
root `package.json`:

```bash
pnpm install --frozen-lockfile
```

From the Thingd repository, run the configured checker:

```bash
pnpm check:nice-code
```

For machine-readable output:

```bash
NICE_CODE_FORMAT=json pnpm check:nice-code
NICE_CODE_FORMAT=sarif pnpm check:nice-code
NICE_CODE_FORMAT=agent pnpm check:nice-code
```

The runner uses the exact Nice Code npm version in the workspace lockfile and
scans the full source tree. Nice Code is a development-only dependency; it is
not part of the Thingd runtime or published packages and does not modify
Thingd source files.

Thingd configures Nice Code's documentation guidance in
[`guidance.json`](../.nice-code/guidance.json) and provides review context in
[`NICE-CODE.md`](https://github.com/sayanmohsin/thingd/blob/main/NICE-CODE.md). Run `pnpm check:nice-code:guidance` directly,
or run `pnpm check:docs` to include it with the project documentation checks.
Missing required documents and the documentation check script fail the guidance
check. Nice Code's Markdown link findings are advisory. Neither check proves a
document accurately describes the implementation.

The [capability catalog](./capabilities.md)
links public contracts and guides. Run `pnpm test:docs-governance` to test the
catalog checker. For a pull request, CI also runs
`node scripts/check-capability-docs.mjs --base <full-commit-sha>` to report
potential documentation gaps, including an architecture review when runtime or
deployment sources change without an architecture update. Source-change and duplicate suggestions require
review and do not block a merge. Missing catalog entries and broken references
or a missing architecture guide fail the documentation check. The comparison
includes tracked changes only. An updated guide does not prove its content is
accurate; reviewers must assess whether the change affects the architecture.

## CI behavior

The Nice Code workflow runs on pull requests and pushes to `main` and
`development`, and on manual dispatches. It uploads SARIF findings to GitHub
Code Scanning and preserves a JSON report as a workflow artifact.

The source review policy is advisory: findings are visible but do not block a pull
request. A missing checker or malformed report does fail the review job so
that the signal cannot silently disappear. CI runs a full scan and surfaces
failed native checks as warnings. The repository's regular checks remain
responsible for enforcing those checks. Findings are classified as
`FAIL`, `WARN`, `REVIEW`, or `PASS`; `REVIEW` means human context is required,
not that the code is incorrect. Review each finding in context: fixture
credentials and static log messages can trigger security patterns without
containing real secrets.

The separate CI lint job runs `pnpm check:docs`, including the configured
guidance checks. Error-level guidance findings fail that command; review-level
findings are reported for inspection.

The repository-specific [`.nice-code.json`](../.nice-code.json) excludes
generated, vendored, build-output, and database paths. Its explicit profiles include
Rust, Go, TypeScript, React, Svelte, NestJS, and web; this list replaces automatic profile
selection. It contains no broad category disables or unexplained exceptions.

## Thingd review focus

When reviewing storage or runtime changes, use Nice Code findings to prompt
checks for WAL and recovery integrity, queue concurrency, error propagation,
sensitive logging, benchmark methodology, test strength, and public API
boundaries. Treat those findings as review prompts; correctness still comes
from the Thingd contract, fault-injection, differential, and benchmark suites.
