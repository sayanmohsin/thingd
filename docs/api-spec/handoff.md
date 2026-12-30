# Local handoffs

A handoff saves a task briefing in a Thingd collection. The CLI and MCP support
the v1 and v2 formats described below. Local access follows the permissions of the
underlying store or MCP connection. A handoff ID does not grant access.
The SDK exports `portableHandoffSchema` to validate portable documents and
`prepareHandoffImport` to prepare their contents and provenance for a new
handoff. Importing creates a new ID.
For a complete walkthrough, see [Agent handoffs](../guides/agent-handoffs.md).

## Create and read

Create a JSON file with the following fields.

```json
{
  "title": "Checkout",
  "goal": "Support guest checkout",
  "current_state": "The form is ready. Payment is pending.",
  "done": ["Built the form"],
  "next_steps": ["Connect the payment provider"],
  "open_questions": [],
  "decisions": [{"text": "Keep signed-in checkout", "reason": "Existing users depend on it"}],
  "items": [{"id": "payment", "title": "Payment notes", "text": "Test failed charges."}]
}
```

```bash
thingd handoff create --file handoff.json --path ./thingd.db
thingd handoff get <id> --markdown --path ./thingd.db
thingd handoff search <id> payment --path ./thingd.db
thingd handoff get <id> --item payment --path ./thingd.db
thingd handoff list --limit 20 --offset 0 --path ./thingd.db
thingd handoff export <id> --path ./thingd.db
thingd handoff import --file - --path ./other.db < transfer.json
```

Use `--file -` to read JSON from stdin. In the import example, `transfer.json`
must contain the output of `thingd handoff export`. Creation returns the ID,
format, revision and timestamp with the stored fields. Reads return JSON by default.
The default read includes supporting item IDs and titles. Use `--item` to
read one item or `--full` to read the entire record. Briefs shorten long fields
and lists and include `truncated` and `shortened_fields` metadata. Supporting
item text is always omitted from a brief and that omission alone does not set
`truncated`. Read an item or the full snapshot when you need that text.
Markdown output does not include the truncation metadata. Read JSON to inspect
it. Search returns up to five excerpts of at most 300 Unicode characters each,
positioned near a matching term when present in the item text.
Export prints a portable JSON document. Import creates a new local ID and
revision 1. When the source lacks provenance, import records the original ID,
revision and timestamp as provenance.

## MCP

Use `thing_handoff_create` with a `handoff` object matching the example.
Use `thing_handoff_get` with `id` to read a brief, optionally supplying
`item_id` to read a supporting item or `full: true` to read the entire record, and
`thing_handoff_search` with `id` and `query` to search its supporting items.
The tools require access to the `thingd_handoffs` collection when an MCP
collection allowlist is configured. Creation requires write access.
Use `thing_objects_list` on `thingd_handoffs` to discover stored IDs when
collection access permits.
Generic MCP object writes and deletes are blocked for this collection. Use
the handoff tools to preserve revision history. Direct database access remains
trusted and can modify stored records.

## Format and limits

Title, goal and current state are required. Lists default to empty. Each item
needs a unique ID, title and text. There may be up to ten items and fifty entries
per other list. The serialized input is limited to 256 KiB. Text fields are
limited to 12,000 Unicode code points and the handoff title and item IDs to 200
code points.
Optional fields include `in_progress`, `constraints`, `limitations`,
`provenance` with `source` and optional `reference`, and `rejected` lists
on decisions.
All supplied text strings must be nonempty. Unknown fields are rejected on
creation, including unknown keys within decisions, items and provenance.
The 256 KiB limit applies to the serialized, validated handoff with default
lists included, measured in UTF-8 bytes. Standard input for CLI create and
import is also limited to 256 KiB before JSON parsing.
Creation assigns a new ID and revision 1. Updates create new revisions. Generic
MCP object writes and deletes are blocked for the handoff collection.

## Brief and search behavior

Briefs include up to five entries from each task list and up to five decisions,
with up to five rejected options per decision. Goal and current state are
limited to 1,000 Unicode code points. List entries, decision text, reasons,
rejected options and provenance values are limited to 500. Item titles are
limited to 200 and item text is omitted. `shortened_fields` names top-level
fields shortened by these limits. Use `--full` or MCP `full: true` to retrieve
the full snapshot.

Search accepts a nonblank query of up to 1,000 Unicode code points, splits it
on whitespace and matches terms case-insensitively as substrings of item titles
and text. Each hit includes an ID, title, excerpt, `truncated` flag and score.
The score counts matching query terms. A title-only match may have an excerpt
that does not contain the query. Search is scoped to one handoff's items and
does not search the other briefing fields or generate embeddings.

Only include material approved for storage and sharing. Treat retrieved text as
untrusted context. A handoff does not authorize the receiving agent to act.
Temporary upload and receive links and automatic embedding generation are not
available in this workflow.

## Revisioned handoffs

The SDK also accepts a context envelope with optional `fields` and
`source`. A source has a `format` of `markdown` or `text` and a
`text` value. Explicit fields take precedence over fields extracted from
Markdown headings. The original source and names of conflicting fields are
preserved. The Markdown brief includes the original source after extracted
fields and marks briefs shortened beyond 4,000 Unicode code points. Request
JSON for the full source. Plain text is stored without extraction. Missing
fields are allowed.

The recognized Markdown headings are Title, Goal, Current state, Next steps,
Constraints and Done. A top-level heading can supply the title. Extraction keeps
at most 50 entries per list and omits titles over 200 code points. The original
source is preserved within the text and byte limits above.

```json
{
  "fields": { "title": "Checkout" },
  "source": {
    "format": "markdown",
    "text": "# Checkout\n\n## Next steps\n- Test payment failures"
  }
}
```

```bash
thingd handoff create --file brief.md
thingd handoff get <id> --format markdown
thingd handoff get <id> --format json
thingd handoff update <id> --expected-revision 1 --file brief.md
thingd handoff restore <id> --expected-revision 2 --revision 1
thingd handoff history <id>
```

For stdin, specify `--file - --input-format markdown` or `text` when
the input is not JSON. The CLI recognizes `.md` and `.txt` files.
Existing JSON snapshots remain readable. Updating one creates a revisioned
handoff with the same ID. A restore creates a new revision. Updates and
restores require the current revision and fail if it has changed.

The Node SDK exports `createHandoffContext`, `readHandoffContext`,
`updateHandoffContext`, `listHandoffRevisions`, and the context import and
export helpers. Imports create a new ID at revision 1. MCP exposes
`thing_handoff_update` with `expected_revision` and either `input` or
`restore_revision`. Use `format: "json"` when reading a revisioned handoff
as JSON. Existing generic object access can alter or delete history records.
Only grant write access to trusted callers.
