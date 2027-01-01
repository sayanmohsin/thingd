# CLI Reference

The `thingd` command-line tool for inspecting and operating thingd stores.

## Installation

```bash
npm install -g @thingd/cli
```

Or run with `npx`:

```bash
npx thingd <command>
```

## Commands

### General

```txt
thingd status              show runtime status (local or remote)
thingd tools                list MCP tools when connected remotely
thingd install [--raw] [--claude] [--cursor] [--antigravity]    zero-config local setup for Cursor / Claude Desktop / Antigravity IDE
thingd doctor               diagnose installation and connectivity
thingd search <query>       full-text search across collections
thingd collections list     list collections
thingd streams list          list event streams
thingd completions [shell]   print bash, zsh, or fish completions
```

### Objects

```txt
thingd objects get <collection> <id>
thingd objects put <collection> <id> --text <text>
thingd objects put <collection> <id> --data '{"field":"value"}'
thingd objects put-batch <collection> --file <path>
thingd atomic-write --file <path>
thingd objects delete <collection> <id>
thingd objects delete-batch <collection> <id1> [id2] ...
thingd objects list <collection> [--limit <n>] [--offset <n>] [--sort-by <field>] [--sort-dir <asc|desc>] [--filter <json>]
```

The atomic-write file contains a JSON request with `writes`, `deletes` and/or
`events`. Each object operation requires `expectedVersion`. See the
[atomic write guide](./guides/atomic-writes.md) for a complete example and
retry guidance.

### Events

```txt
thingd events append <stream> <type> [--text <text>] [--data '{"field":"value"}']
thingd events list [stream]
thingd events streams
```

### Queues

```txt
thingd queues push <queue> --payload '{"key":"value"}'
thingd queues claim <queue>
thingd queues ack <queue> <jobId>
thingd queues nack <queue> <jobId>
thingd queues list <queue>
thingd queues dead <queue>
thingd queues stats <queue>
thingd queues list-all
```

The CLI's ID-only `ack` and `nack` do not fence stale claims. Use the
[SDK, REST or MCP lease ID](./guides/queues.md) for lease-safe workers.

### Links

```txt
thingd links create <fromRef> <linkType> <toRef> [--weight <n>] [--metadata <json>]
thingd links get <id>
thingd links delete <id>
thingd links neighbors <reference> [--direction Outgoing|Incoming|Both] [--type <linkType>] [--limit <n>]
thingd links count
```

### Schema files

```txt
thingd schema [--collection <name>]       inspect inferred runtime schema
thingd schema check [file]                parse and validate schema.thingd
```

`schema check` uses the Rust parser and returns the canonical schema plus a
stable SHA-256 hash. The file defaults to `schema.thingd` in the current
directory. Schema files are optional; this command does not change runtime
object validation or apply migrations.

### Migrations

```txt
thingd migrate create <name> [--schema <file>]
thingd migrate plan [file]
thingd migrate apply [file]
thingd migrate status
```

`migrate create` copies a validated schema into
`thingd/migrations/NNNN_<name>.thingd`. `migrate plan` compares the explicit
schema with inferred runtime collections and fields, marks destructive changes,
and performs no writes. `migrate apply` persists the canonical schema hash and
migration record in the database and creates indexes for `@index` and `@unique`
fields. It does not delete or rewrite existing objects. Rollback and destructive
schema changes remain disabled.

### Export / Import

```txt
thingd export --collection <name> --out objects.jsonl [--redact [keys]]
thingd export --events [--stream <name>] --out events.jsonl [--redact [keys]]
thingd import --collection <name> --in objects.jsonl
thingd import <connection-string> --collection <name> [--tables <names>|--query <sql>] [--sidecar <url>] [--dry-run] [--list-tables] [--batch-size <n>]
```

### Snapshots

```txt
thingd snapshot create --out snapshot.thingd.jsonl
thingd snapshot restore --in snapshot.thingd.jsonl
thingd snapshot create --url http://localhost:8757 --out snapshot.thingd.jsonl
thingd snapshot restore --url http://localhost:8757 --in snapshot.thingd.jsonl
```

### Thingd-to-Thingd synchronization

Configure one source/replica relationship between any two Thingd HTTP endpoints.
The configured source pushes changes; the configured replica pulls and applies them.

```txt
thingd sync configure --local-url <url> --remote-url <url> --role source|replica [--provider self-hosted|thingd.cloud] [--project-id <id>] [--instance-slug <slug>] [--source-id <id>] [--allow-cloud-target --confirm-target] [--local-token <token>] [--remote-token <token>]
thingd sync status
thingd sync push
thingd sync pull
thingd sync bootstrap [--replace]
thingd sync pause
thingd sync resume
thingd sync reset
```

The sync protocol is provider-neutral. `thingd.cloud` is the protected/default
provider preset, not an engine dependency. A sync role is mandatory: Thingd never
guesses whether the local or remote endpoint is authoritative. Cloud targets also
require an explicit allow flag and confirmation, plus an instance slug so the
control plane cannot fall back to another accessible instance.
Status output omits stored tokens. Remote endpoints carrying credentials require
HTTPS, with HTTP allowed for loopback development.

Natural-language queries are exposed as `thingd nlq`. There is no separate TLQ
implementation in the current release.

### Backup

```txt
thingd db backup --out backup.tar
thingd db restore --in backup.tar --destination /path/to/thingd.db
```

`thingd backup --out <directory>` creates a live, point-in-time RocksDB
checkpoint through the SDK. `thingd db backup --out <archive>` is a separate
offline archive command and requires exclusive source access. Encrypted
backups remain opaque and require the same key to restore. JSON snapshots and
logical exports are decrypted data.

### Database Maintenance

```txt
thingd db checkpoint
thingd db compact [--path /path/to/thingd.db]
thingd db repack --path /path/to/source --destination /path/to/destination
thingd db integrity
thingd db backup --out /path/to/backup.tar [--path /path/to/thingd.db]
thingd db restore --in /path/to/backup.tar --destination /path/to/thingd.db [--replace]
thingd db restore-shadow --instance <effective-instanceId> --destination /path/to/recovered.db [--provider postgres] [--backend rocksdb|thingdb]
thingd db reencrypt --source <path> --destination <path> [--allow-plaintext-output]
```

- `checkpoint` — Flushes pending native persistent writes; it does not make an external copy of an open database safe
- `compact` — Flushes and compacts the primary native keyspaces; stop application writers first
- `repack` — Exports a bounded logical snapshot into a new validated native store; the source is retained and the destination must not exist
- `integrity` — Checks database accessibility and reports status
- `backup` — Creates an offline tar archive after opening the local database; requires exclusive access to the source.
- `restore` — Validates a Thingd tar archive and atomically restores it into a new destination. Existing destinations require `--replace`.
- `restore-shadow` — Restores the active shadow generation into a new local path. PostgreSQL is the only implemented provider and is the default for `--provider`. Set `THINGD_SHADOW_POSTGRES_URL`; pass the exact instance ID reported by `GET /v1/diagnostics` for sidecar databases. Set `THINGD_ENCRYPTION_KEY` for encrypted databases. See the [Shadow Mode guide](./shadow-mode.md) and [Shadow Provider Guide](./shadow-provider-guide.md).
- `reencrypt` — Copies logical records into a new destination for migration or
  key rotation without modifying the source

`thingd backup --out <directory>` and the SDK's `backupTo(path)` are the
live-checkpoint interfaces. The standalone server exposes offline operations as
`thingd-server --compact <path>` and
`thingd-server --repack <source> --destination <path>`. Both forms require
exclusive access. Compaction reduces physical journal pressure; repacking is a
separate logical migration for stores whose journal is already too large for a
safe in-place recovery.

The default native format is embedded RocksDB. The experimental Rust-native
ThingDB backend can be selected with `THINGD_STORAGE_BACKEND=thingdb`; it uses
a separate format and is not opened by changing the variable on an existing
RocksDB directory. Current releases do not open or automatically convert
legacy native directories. See [Storage backends](./storage-backends.md).

`THINGD_ENCRYPTION_KEY` supplies the normal native database key.
`THINGD_ENCRYPTION_SOURCE_KEY` and `THINGD_ENCRYPTION_DESTINATION_KEY` supply
the two keys for `db reencrypt`. Source and destination must differ, existing
destinations are not overwritten, and encrypted-to-plaintext output requires
`--allow-plaintext-output`.

### MCP Server

```txt
thingd mcp [--path <path>] [--driver <driver>]
thingd mcp connect
thingd mcp-http [--path <path>] [--driver <driver>] [--host <host>] [--port <port>] [--auth-token <token>] [--allow-unauthenticated]
```

See [MCP Server](./mcp-server.md) for details.
The interactive connect command requires an explicitly supplied runtime token
for the selected MCP endpoint. Configuration previews redact the token.
Explicit raw JSON output contains the credential and should be kept private.

### Benchmark

```txt
thingd bench rust --smoke
thingd bench rust --count <n>
```

### Dashboard

```txt
thingd dashboard
```

Opens a live browser dashboard at `http://localhost:8758`.

The dashboard runs on your computer and listens only on loopback. Use
`--port <number>` to choose a different local port. It can inspect a remote
Thingd database through the same connection options as other CLI commands:

```bash
export THINGD_AUTH_TOKEN="<database-token>"
thingd dashboard --url https://db.example.com
```

Each launch opens the browser with a separate dashboard access credential.
Keep the launch URL private. The connection dialog's database token applies
only to the destination database. See
[Dashboard access](./security.md#dashboard-access) for the access boundary.

### Metrics

```txt
thingd metrics
```

Shows Prometheus-format metrics (objects_total, events_total, etc.).

## Common Options

```txt
--url <url>          remote thingd URL. Defaults to THINGD_URL
--auth-token <tok>   remote bearer token. Defaults to THINGD_AUTH_TOKEN
--path <path>        local database path. Defaults to THINGD_PATH or ~/.thingd/data.db
--driver <driver>    memory, native, or cloud
--pretty             pretty-print JSON output
--limit <n>          result limit for search and list commands
```

## Connection Rules

```txt
THINGD_URL set:
  use remote SDK driver over HTTP REST

--url set:
  use remote SDK driver over HTTP REST

--driver native --path ./thingd.db:
  use local native Rust persistent driver

no URL and no native driver:
  use in-memory store
```
## Cloud

`thingd cloud login [--project <id-or-slug>] [--no-browser]`
  Open the browser for device authorization, enter the displayed user code,
  and select an authorized project. The CLI creates a project-scoped token.
  If the project has no running instance, login still succeeds.

`thingd cloud login --project <id> [--instance <id-or-slug>]`
  For noninteractive setup, set `THINGD_CLOUD_TOKEN` to an existing
  project-scoped user token. The CLI validates project access before saving
  it. The `--token` flag is also accepted, but command-line arguments may be
  visible to other processes. If several instances exist and none is
  specified, no instance is selected.

`thingd cloud logout [--revoke | --local]`
  Interactive logout offers a fresh device sign-in to revoke the saved token.
  `--revoke` requests revocation and `--local` clears local credentials only.
  If revocation is skipped or fails, the CLI warns that the remote token may
  remain active. Tokens without a saved record ID must be revoked in the
  dashboard, or matched by prefix and project with interactive confirmation.

`thingd cloud status`
  Show the active project and instance.

`thingd cloud token list`
  Sign in again to list active CLI tokens.

`thingd cloud token create <name> [--project <id-or-slug>]`
  Sign in again and create a project-scoped token. The full token is shown once.

`thingd cloud token revoke <id>`
  Sign in again to revoke a token by its record ID.

`thingd cloud token restrict <id> <project>`
  Sign in again to select an authorized project for the token.

`thingd cloud token cleanup`
  Sign in again to remove expired login sessions.

Unrestricted tokens and the previous code-based manual login are unsupported.
Project listing with a saved token is limited to its active project. To
select a different project, run login again.
Organization commands, project creation, and API key creation request a
fresh sign-in for account-level access.

`thingd cloud api-key create <project> <name>`
  [DEPRECATED] Use `thingd cloud token create` for CLI tokens.
  Project API keys are managed in the web dashboard.

`thingd cloud project list`
  List the active project available to the saved scoped token.

`thingd cloud instance list <project>`
  List instances and their MCP URLs for a project.

### Cloud app setup

The Cloud app commands manage the declarative mobile/web app contract. They
use an operator CLI token for Cloud administration; they do not put that token
into the application bundle.

```txt
thingd cloud app init --file <path> [--name <name>] [--slug <slug>]
thingd cloud app check --file <path>
thingd cloud app diff --file <path> --project <project> --instance <instance> --app <app> --version <n>
thingd cloud app bootstrap --project <project> --instance <instance> --file <path> [--schema <path>] [--dry-run] [--publish]
thingd cloud app config --project <project> --instance <instance>
thingd cloud app list --project <project>
thingd cloud app create --project <project> --instance <instance> --file <path>
thingd cloud app update --project <project> --instance <instance> --app <id-or-slug> --file <path>
thingd cloud app validate --project <project> --instance <instance> --app <id-or-slug>
thingd cloud app test --project <project> --instance <instance> --app <id-or-slug>
thingd cloud app publish --project <project> --instance <instance> --app <id-or-slug>
thingd cloud app disable --project <project> --instance <instance> --app <id-or-slug>
thingd cloud app rollback --project <project> --instance <instance> --app <id-or-slug> --version <n>
thingd cloud app smoke --project <project> --instance <instance> --file <path> --email <email> --password <password> --collection <name> --object-id <id> --action <name> [--input <json>] [--query <text>] [--signup]
```

`nice-rep.app.json` is a `thingd.app/v1` application definition. Run
`thingd cloud app check --file nice-rep.app.json` to validate its deterministic
contract rules locally without Cloud credentials. `diff` requires an explicit
project, instance, app, and published version; it is read-only and compares the
local definition to that selected snapshot. Cloud remains authoritative for
hosted policy validation. `schema.thingd` describes the runtime schema.
`bootstrap` is idempotent by project, instance, and app slug, supports
`--dry-run`, and when `--publish` is supplied it runs validation, test, and
publish in order. For an existing app it updates the sole draft version or
creates a new draft from the current published version (or the testing version
when no published version exists). It stops if multiple drafts exist or Cloud
validation does not explicitly report `valid: true`.

`cloud app config` returns the app endpoint and project publishable key for
`createThingdAppClient`. Publishable keys are safe for browser/mobile bundles;
Cloud CLI tokens, project API keys, and Thingd runtime tokens are not.

See the [Nice Rep CLI-first mobile setup](./nice-rep.md) for the complete
Expo workflow and the [app backend contract](./app-backend.md) for routes,
headers, sessions, and idempotent actions.

### Project app assets

Project app assets use Cloud's dedicated app-assets object bucket, separate
from Studio connector sources. Uploads are project-scoped, sent through an
authenticated Cloud endpoint, and capped at 2 MiB. Cloud decodes and normalizes
PNG/JPEG/WebP input to metadata-stripped static WebP before storage. The returned
immutable URL is public/cacheable; do not upload private content. Ready assets
cannot be deleted, so keep only approved artwork.

```txt
thingd cloud assets list --project <project>
thingd cloud assets upload --project <project> --file <path>
```

The commands require `thingd cloud login`; the operator token remains in the
local CLI config. Applications receive only the published asset URL, never
bucket credentials or object keys. Assets belong to the Cloud project, not an
individual Thingd instance, so development and production instances in that
project can reuse the same approved URL. Upload retries are idempotent for the
same file bytes. The CLI checks the file type signature before contacting Cloud.

## Environment

```txt
THINGD_URL=http://127.0.0.1:8757
THINGD_AUTH_TOKEN=<strong-random-token>
THINGD_PATH=/data/thingd.db
THINGD_DRIVER=native|memory|cloud
```

Full env var reference: [runtime-env.md](./runtime-env.md)

Full API reference: [api-spec/](./api-spec/)

# Agent handoffs

See the [handoff format](api-spec/handoff.md) and [agent handoff guide](guides/agent-handoffs.md)
for local and Cloud workflows.

| Command | Purpose |
| --- | --- |
| `thingd handoff create --file <path\|->` | Save a JSON snapshot. |
| `thingd handoff get <id> [--full\|--item <item-id>] [--markdown]` | Read a brief, the full snapshot, or one item. |
| `thingd handoff search <id> <query>` | Search supporting items by keyword. |
| `thingd handoff list [--limit <n>] [--offset <n>]` | List saved snapshots. |
| `thingd handoff export <id>` | Print a portable JSON document. |
| `thingd handoff import --file <path\|->` | Create a snapshot from an exported document. |

Use `--path <database>` and `--driver native` for a persistent local store.
`--full` and `--item` cannot be combined. Single-item reads use JSON, so
`--item` cannot be combined with `--markdown`. The list limit defaults to 20
and accepts 1–100. The offset defaults to 0.

After Cloud login, handoff commands use the selected Cloud instance. Select an
instance with `thingd cloud instance use <project> <instance>`. Use `--local`
or `--path <database>` for a local store. Cloud errors are reported without
falling back to local storage.
An explicit `--url` targets a Thingd store. Combining it with `--driver cloud`
for a handoff is rejected. Select the hosted instance through Cloud login
instead.

Cloud handoff commands require access to the hosted handoff service.

| Command | Purpose |
| --- | --- |
| `thingd handoff review <id>` | Inspect the draft, version and grants. |
| `thingd handoff edit <id> --version <n> --file <path\|->` | Update a draft with its current version. |
| `thingd handoff share <id> --version <n> [--item <id>] [--bearer]` | Publish a reviewed revision and create a read link. Repeat `--item` to select multiple items. |
| `thingd handoff invite` | Create a temporary upload link. |
| `thingd handoff revoke <id> <grant-id>` | Disable a link. |
| `thingd handoff upload <url> --file <path\|->` | Submit a draft to an upload link. |
| `thingd handoff read <url> [--markdown]` | Read a shared brief. |
| `thingd handoff read-item <url> <item-id> [--offset <n>] [--maxBytes <n>]` | Read a page of an item. |
| `thingd handoff read-search <url> <query>` | Search shared items. |
| `thingd handoff item <id> <item-id> [--revision <n>] [--offset <n>] [--maxBytes <n>]` | Read a page of a hosted item. |
| `thingd handoff transfer <id> --to local` | Copy a Cloud handoff to the local store. |
| `thingd handoff transfer <id> --to cloud --local` | Copy a local handoff to Cloud. |
| `thingd handoff endpoint` | Print the Cloud handoff MCP endpoint. |
| `thingd handoff credentials issue --scopes read,write` | Issue a scoped agent credential. |
| `thingd handoff credentials list` / `revoke <id>` | List or revoke agent credentials. |

Read links require authentication by default. `--bearer` explicitly allows
anyone holding the link to read its selected content. Links expire and can be
revoked. Keep URLs and credentials private. Cloud credentials are sent to read
links only when their origin matches the configured Cloud API origin.
