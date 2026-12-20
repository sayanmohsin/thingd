# Build performance

Thingd's persistent and native packages may embed RocksDB. The first build
after a Rust, Cargo lockfile, RocksDB, or compiler change can therefore compile
a large C++ dependency graph. Subsequent builds reuse Cargo's target directory
and the CI cache. ThingDB RAM does not require RocksDB or perform filesystem I/O.

## Scoped local commands

Use the narrowest command that matches the change:

```bash
# Core engine only
pnpm rust:check:core

# HTTP/MCP server only
pnpm rust:check:server
pnpm rust:build:server

# Native addon only
pnpm rust:build:native

# Inspect compiler timing for a server build
pnpm rust:build:timings
```

Use `pnpm verify:pr` or the full workspace commands before merging. Scoped
commands are for iteration; they do not replace the required CI suites.

## Optional compiler cache

Developers who rebuild frequently may install `sccache` and point Cargo at it:

```bash
export RUSTC_WRAPPER="$(command -v sccache)"
export SCCACHE_DIR="$HOME/.cache/sccache"
```

This is optional. Thingd does not require a cache service at runtime, and no
cache credentials or machine-specific compiler paths belong in the repository.

On macOS, a source build using the RocksDB backend also needs LLVM's `libclang`.
Inspect the local toolchain first:

```bash
pnpm check:native-toolchain
```

If a source build is required, set paths for one matching LLVM installation:

```bash
export LLVM_CONFIG_PATH="$(brew --prefix llvm)/bin/llvm-config"
export LIBCLANG_PATH="$(brew --prefix llvm)/lib"
```

Do not set `DYLD_LIBRARY_PATH` globally while invoking `rustc`; it can make
`rustc` load a different `libLLVM` from the one it was built with. The
diagnostic command reports this condition and mismatched LLVM prefixes.

To exercise the Node SDK against a real Rust sidecar, build `thingd-server` and run:

```bash
THINGD_TEST_SIDECAR="$PWD/target/debug/thingd-server" node --test packages/thingd/test/sidecar-contract.test.mjs
```

The test starts a temporary server on loopback and removes its data afterward.
Without the environment variable, the integration test is skipped.

Linux CI installs `clang` and `libclang-dev`; release builds additionally use
Zig and `cargo-zigbuild` for the static musl targets. Node.js users normally
receive a prebuilt `@thingd/native` artifact and do not need these tools.

## CI and release builds

Pull requests keep the Rust runtime and Node/native checks as separate
correctness gates. Their caches are keyed independently by job, platform,
architecture, and lockfile so concurrent jobs do not overwrite one another's
target cache. Stable job prefixes allow dependency cache fallback when a lockfile
changes. Rust Clippy, workspace tests, doctests, feature boundaries, and Node
package checks run on pull requests and pushes to both `main` and `development`,
including release branches and release commits.

CI also checks workflow syntax, expressions, and shell commands with actionlint,
scans both root and documentation dependencies, and exercises the portable
SDK, browser client, and CLI on macOS ARM64, macOS Intel, and Windows. Native
addon builds run separately on Linux and in the release platform matrix. Jobs
have explicit time limits, including up to 90 minutes for cold native builds.

The dashboard smoke test runs in Chromium against temporary local servers. It
covers dashboard login, an authenticated remote database with a different token,
reading remote collections, switching back to RAM, and keeping access after page
reloads. It fails on uncaught browser errors. Run it locally with:

```bash
pnpm exec playwright install chromium
pnpm test:browser
```

On Linux, use `pnpm exec playwright install --with-deps chromium` to install
browser system dependencies too. `pnpm verify:pr` includes this smoke test after
building the packages. CI uploads screenshots, traces, and an HTML report when
the browser job fails, retaining them for seven days.

Run `pnpm check:workflows` with Go and ShellCheck installed to reproduce workflow
validation locally. CI runs this validation on every change, including updates
to composite actions and root configuration.

The release workflow builds the static Docker server for `linux/amd64` and
`linux/arm64` in parallel, uploads the two binaries, and then assembles the
small scratch image. The Docker image contains no RocksDB service or shared
runtime library. A cache miss for a source build still requires a complete
native RocksDB build. ThingDB-only Rust builds can use the additive
`thingdb-backend` feature and do not compile `librocksdb-sys`; the compatibility
`persistent` feature continues to enable both durable backends.

The standalone [`thingdb`](https://crates.io/crates/thingdb) crate has no
RocksDB, libclang, or C/C++ build requirement. Its low-level API is documented
in the [ThingDB API contract](./api-spec/thingdb.md).

The `thingd-native` Cargo package also exposes backend feature selection. Its
default remains equivalent to the existing build (RocksDB, ThingDB, search,
and vectors). To build the native binding without RocksDB, use
`--no-default-features --features thingdb-backend,search,vectors`; durable
filesystem paths must then opt into `THINGD_STORAGE_BACKEND=thingdb`. This
avoids compiling `librocksdb-sys`, while leaving runtime defaults unchanged.
Enabling only `rocksdb-backend` also keeps ThingDB enabled because the shared
engine uses it for RAM mode.

Docker binary compilation starts after the release tag is available and does
not wait for npm publication. Publication jobs remain independently gated by
their own credentials and verification steps.

## Troubleshooting slow builds

1. Run `pnpm rust:build:timings` and inspect the generated Cargo timing report.
2. Confirm `LLVM_CONFIG_PATH` and `LIBCLANG_PATH` point to the same LLVM
   installation.
3. Check whether the lockfile or Rust toolchain changed, which invalidates
   shared CI caches.
4. Use scoped commands while iterating, then run the full validation command
   before opening a pull request.
