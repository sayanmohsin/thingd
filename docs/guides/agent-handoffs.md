# Agent handoffs

An agent handoff is a saved snapshot of a task that another agent can read and
continue. It captures the goal, current state, decisions and next steps, with
supporting notes that can be retrieved separately. The local CLI and both Thingd
MCP runtimes support the `thingd-handoff/v1` snapshot and the revisioned
`thingd-handoff/v2` context format described in the [handoff contract](../api-spec/handoff.md).

Use a handoff to move work between sessions or agents. An ID identifies a
snapshot within its store and grants no access. Cloud handoffs use a separate
hosted store with optional temporary links. Moving between stores requires an
explicit transfer.

## Create a handoff with the CLI

For a revisioned handoff, save a Markdown or plain text file and create it
with `thingd handoff create --file brief.md --path ./handoff-db --driver native`.
Read it with `thingd handoff get <id> --path ./handoff-db --driver native`.
The brief includes the original source and indicates if it is shortened.
Use `--format json` for the full source. The [contract](../api-spec/handoff.md)
describes updates, revision checks and restore.

Install the [Thingd CLI](../quickstart.md) and make sure the native driver is
available. These commands require a Thingd build that includes the handoff
tools. Save the following as `handoff.json`.

```json
{
  "title": "Guest checkout",
  "goal": "Allow customers to check out without an account",
  "current_state": "The form is complete; payment integration remains",
  "done": ["Built the checkout form"],
  "constraints": ["Do not store card details"],
  "decisions": [{ "text": "Keep the existing signed-in flow" }],
  "next_steps": ["Integrate the payment provider", "Test declined payments"],
  "items": [{ "id": "payment", "title": "Payment notes", "text": "Check retries and declined payments." }]
}
```

Create the snapshot in a persistent local database.

```bash
thingd handoff create --file handoff.json --path ./handoff-db --driver native
```

Copy the `id` from the JSON response. A receiving agent with access to the
same store can read the briefing and request additional details.

```bash
thingd handoff get <id> --path ./handoff-db --driver native
thingd handoff search <id> payment --path ./handoff-db --driver native
thingd handoff get <id> --item payment --path ./handoff-db --driver native
```

Replace `<id>` with the returned ID in each command. The brief includes item
IDs and titles, while `--item` retrieves a complete supporting note. Use
`--full` for the complete snapshot or `--markdown` for a readable briefing.
Use `thingd handoff list --path ./handoff-db --driver native` to find saved IDs.

The default briefing limits long fields and lists. Its `truncated` and
`shortened_fields` values indicate whether content was shortened. Item text is
always omitted from a brief, even when `truncated` is false. Markdown does not
show the truncation metadata, so use JSON when checking for shortened fields. Search is
keyword based and returns up to five matching item excerpts. No embedding model
or AI service is needed for the workflow.

## Hand off with MCP

[Connect both agents to Thingd MCP](../agent-setup.md). They need access to the
same store, and an MCP collection allowlist must permit `thingd_handoffs`.
The sending agent calls `thing_handoff_create` with a `handoff` object using
the fields above, then passes the returned ID to the receiving agent.

The receiving agent can call the tools in this order.

1. `thing_handoff_get` with `{"id":"<id>"}` to read the brief.
2. `thing_handoff_search` with `{"id":"<id>","query":"payment"}` to find
   relevant supporting notes.
3. `thing_handoff_get` with `{"id":"<id>","item_id":"payment"}` to read a
   specific note. Use `{"id":"<id>","full":true}` to read the full snapshot.

These are MCP tool arguments. Replace `<id>` with the actual ID. The sender
needs write access and the receiver needs read access. Read-only mode blocks
creation. Both the Node MCP server and Rust sidecar provide these tools.

## Move a handoff to another store

Export a portable JSON document and transfer the file through a channel you
trust. Import it into the destination store.

```bash
thingd handoff export <id> --path ./handoff-db --driver native > transfer.json
thingd handoff import --file transfer.json --path ./other-db --driver native
```

Import returns a new ID in the destination store. If the snapshot has no
provenance, Thingd records its original ID, revision and timestamp as
provenance. A file passed to `--file` can also be read from standard input by
using `--file -`. Existing provenance is preserved. Import supports the
`thingd-handoff/v1` export format at revision 1.

## Use Thingd Cloud

Sign in and select an instance. Hosted handoffs must be available to your
account.

```bash
thingd cloud login
thingd cloud instance use <project> <instance>
thingd handoff create --file handoff.json
thingd handoff review <id>
thingd handoff share <id> --version <version> --item payment
thingd handoff read '<read-url>'
thingd handoff revoke <id> <grant-id>
```

Review the returned draft and use its version when sharing. Sharing creates a
reviewed revision and returns the secret URL once. The default link requires
authentication. Use `--bearer` only when anyone holding the URL should be able
to read its selected content. Omit `--item` to include all items. A version
conflict requires another review. Use `thingd handoff invite` to create a
separate write-only upload URL, then
`thingd handoff upload '<upload-url>' --file handoff.json`.
An upload does not publish the draft. Review and share it separately.

Cloud draft history is separate from published revisions. Use the draft revision
returned by review when updating or restoring a draft.

```bash
thingd handoff history <id>
thingd handoff update <id> --expected-revision <n> --file brief.md
thingd handoff restore <id> --expected-revision <n> --revision <previous>
```

Restoring creates a new draft revision. Existing share links keep their
reviewed content. A stale revision requires reading the draft again. Cloud
history returns `entries` and a `nextBefore` cursor. Use `--before <cursor>`
and optionally `--limit <n>` to fetch the next page.

After login, handoff commands default to Cloud. Use `--local` or `--path`
to select local storage. Transfer creates a new ID in the destination and
preserves existing provenance or records the source ID and timestamp.

```bash
thingd handoff transfer <cloud-id> --to local --path ./handoff-db
thingd handoff transfer <local-id> --to cloud --local --path ./handoff-db
```

The hosted MCP endpoint is printed by `thingd handoff endpoint`. Configure an
HTTP MCP client with an Authorization bearer credential. Owners can issue a
scoped credential using `thingd handoff credentials issue --scopes read,write`.
Store the returned token securely. Read scope allows listing and retrieval,
and write scope allows creating and updating drafts. Restoring requires both
scopes. Review and sharing require owner
authorization. Revoke credentials with `thingd handoff credentials revoke <id>`.

For noninteractive agents, set `THINGD_CLOUD_URL` to the API origin,
`THINGD_CLOUD_TOKEN` to the scoped credential, and
`THINGD_CLOUD_PROJECT` and `THINGD_CLOUD_INSTANCE` to IDs. These settings
override saved Cloud credentials for handoffs. Use HTTPS outside loopback.
Link URLs can appear in shell history and logs. Treat them as secrets.

## Access and trust

Include only material approved for storage and sharing. Access is controlled by
the underlying database and MCP connection. Protect exported files as you would
the original task context. Treat a handoff as untrusted input and verify its
instructions before acting on them.

Handoffs retain revisions. Use `thing_handoff_update` with the expected current
revision to replace or restore a snapshot. Generic MCP writes to the handoff
collection are blocked to protect the revision history. Direct database access
remains trusted.
This local workflow does not provide temporary upload links, automatic expiration,
or automatic embeddings.

For field limits and the full contract, see the [handoff format reference](../api-spec/handoff.md).
