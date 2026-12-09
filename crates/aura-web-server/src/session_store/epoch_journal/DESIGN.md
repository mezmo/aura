# Design: the SQLite journal adapter

`session_store::epoch_journal` persists session journals over one
SQLite database file through the `epoch-journal` crate. This note
records the storage rules and the scope the backend claims; the
module's code and tests own the detailed behavior, and the
server-wide storage design lives in `docs/design/session-storage.md`.

## Adoption status

SQLite is the first store to persist session journal events.
This adapter is WIP. The default session store remains in memory.
The `session-store-sqlite` Cargo feature makes the adapter available;
`AURA_SESSION_STORE=sqlite` selects it at runtime.

An all-features lint build checks SQLite code without selecting it at runtime,
so that build is not evidence of live adoption.

## Storage rules

| Type | Implementation rule |
| --- | --- |
| `EpochSqliteJournalStore` | A session's journal is one stream under the single `aura-journal` category in one SQLite file, appended under optimistic concurrency; a stale expected number is refused as `Conflict`, which fences the later writer instead of interleaving two writers on one session. `SessionId` enforces the 255-character key bound at construction, without truncating or hashing identities. |
| `JournalRecord` | A transparent JSON transport with unit Epoch identity. The event type is one fixed string; the stream key reaches the store as an append argument, never as a field of the record. The run id, sequence number and timestamp are ordinary payload fields, and any valid JSON row decodes as a record, so a row's meaning never depends on a second identity field or an out-of-band discriminator. |
| `SqliteSessionStore` | Journals over a database file; the explicit `:memory:` path selects a volatile database. Every other capability stays in memory. |
| `SessionStoreBackend::Sqlite` / `SessionStoreConfig::Sqlite` | Selected by deployment environment (`AURA_SESSION_STORE=sqlite`), never by agent TOML. |
| `SqliteSessionStoreConfig` | Carries the database file path; the required-path rule is the environment parser's, matching the file backend's config. |

## Why the Epoch streams surface

The adapter uses `EventStreams`, not the
`VersionedEventRepositoryWithStreams` repository. The repository's
`append` takes `&mut self`, so a store shared behind
`Arc<dyn JournalStore>` would require mutable access; the streams
API appends through `&self` under optimistic concurrency. The
`epoch-journal` dependency keeps `default-features = false` with
only the sqlite feature: Epoch's defaults compile backend families
this server never uses.

## Scope the backend does not claim

- Fencing is per database file, not high availability: processes
  sharing one file are fenced by SQLite's database-wide write lock,
  and Epoch carries no crash or power-loss certification for this
  adapter to inherit.
- Durable journal replay does not reconstruct conversation history
  or run records.
- A stored payload is read through the stored form that
  `aura::session_store` gives every durable journal store: an older
  version is upcast on each read and never rewritten. A payload of a
  newer version, or valid JSON that does not decode as a
  `SessionEvent`, returns in place as an undecodable entry carrying
  the stored JSON; a payload that is not valid JSON fails the read.
- The standalone CLI keeps its in-memory store; `aura-cli` forwards
  the feature to the web-server crate for `aura webserver` only.

## Where the rest is documented

Error mapping and health-probe rationale live at `map_append_error`
and `EpochSqliteJournalStore::ping`. The contracts are pinned by the
private oracles in `tests.rs` beside this note and the public path in
the crate's `tests/epoch_journal.rs`.
