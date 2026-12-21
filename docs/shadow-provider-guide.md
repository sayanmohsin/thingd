# Shadow Provider Guide

Shadow providers store a protected off-host copy of a Thingd database so an
operator can restore it after local storage is lost or damaged. The first
provider is PostgreSQL. Adding another provider must preserve the same cursor,
checkpoint, integrity, and restore guarantees.

## Current support

PostgreSQL is the only implemented shadow provider. The Rust worker uses a
provider contract for status, checkpoint staging, ordered journal replay,
generation promotion, and restore. The SDK selects providers through a
provider-keyed configuration type. These abstractions make the extension
surface explicit; they do not mean other database providers are available yet.

## Provider contract

An adapter must:

- Store each Thingd instance and generation under an isolated identity.
- Stage a checkpoint without replacing the active generation.
- Store checkpoint files in bounded chunks and verify file size and SHA-256
  checksums during restore.
- Apply journal batches in sequence and commit the batch and cursor atomically.
- Treat an identical duplicate sequence as a no-op and reject a conflicting
  duplicate or a sequence gap.
- Promote a generation only after it is complete and caught up through its
  advertised cursor.
- Restore to a new local directory and report the last durable cursor. Never
  imply that local writes after that cursor are present.
- Bound connections, retries, request sizes, and in-memory buffering. Keep
  credentials and stored payloads out of logs and diagnostics.
- Version its remote schema and fail clearly on an unsupported version.

Adapters must declare support for staged generations, ordered journal replay,
and checksum-verified restore. Thingd must reject an adapter that does not meet
all three requirements for whole-application recovery.

## Adding a provider

1. Add a provider key and provider-specific connection configuration to the SDK
   provider map. Keep common options such as instance identity, polling,
   backlog limits, status, and restore results provider-neutral.
2. Add the provider kind to Rust configuration and register an adapter factory.
   Keep provider-specific SQL, schema migrations, pooling, and connection
   details inside the adapter.
3. Implement the provider contract and report the adapter's actual durability,
   ordering, size, and restore limits.
4. Add the adapter to the conformance suite. Run the same cursor, duplicate,
   gap, interrupted-transfer, corrupted-chunk, generation-promotion, and
   restore tests used for PostgreSQL.
5. Test full recovery for RocksDB and ThingDB, with plaintext and encrypted
   local stores. Verify that the SDK, native binding, sidecar, CLI, API specs,
   and restore guide select the same provider and expose the same cursor
   semantics.
6. Document setup, least-privilege credentials, schema upgrades, tested
   guarantees, resource limits, outage behavior, and restore steps before
   describing the provider as supported.

## Guarantees and limits

Background shadowing does not make remote writes part of the local write
transaction. If local storage fails while the provider is behind, recovery may
lose the unsynced tail. Report the provider's committed cursor and that risk.
Keep the last verified generation available until a replacement is promoted.
Do not claim automatic failover or zero data loss. Thingd deletions are copied
to the shadow like other committed changes, so this is not protection against
an accidental application-level delete; use a separate retained backup for
that recovery case.

The provider-neutral interface does not make all databases equivalent. Each
provider must pass the conformance tests and publish its limits before users
can select it.
