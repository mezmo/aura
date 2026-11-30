# Design record: the SQLite journal adapter

The A1 experiment's SQLite journal persistence. The type surface and
seams below are real, and all fourteen behavior bodies named in the
inventory below are filled — the adapter bodies committed as
`6102809b`, the server/config wiring on top of them as `ee445112`.
The specification this surface implements is
`.review/aura-a1-replay/inputs/approved-spec-v2.md` (revision 2).

## Type-to-rule map

| Type | One business rule | Invalid state it forbids |
| --- | --- | --- |
| `EpochSqliteJournalStore` | A session's journal is one stream under one Epoch category in one SQLite file, appended under optimistic concurrency. | Two writers interleaving on one session: a stale `expected` is refused as `Conflict`, fencing the second writer. |
| `JournalRecord` | A permissive JSON transport with unit Epoch identity, not a statically validated `SessionEvent`: any valid JSON decodes as a record (the permissiveness C3's stored row relies on), and encoding a valid event is the append body's obligation under the F1 fill contract. | A stored row whose meaning depends on a second identity field, an extracted discriminator or an out-of-band tag. |
| `SqliteSessionStore` | On this backend the journal is the only durable capability; approvals, tasks, skills, runs and the bus stay in memory. | The other capabilities silently becoming durable (or the journal silently staying volatile). |
| `SessionStoreConfig::Sqlite` / `SessionStoreBackend::Sqlite` | The backend is chosen by deployment environment (`AURA_SESSION_STORE=sqlite`), never by agent TOML. | A per-agent configuration selecting a server-wide store. |
| `SqliteSessionStoreConfig` | Carries the SQLite database file path. | — (see the required-path note below) |

Required-path note, stated so the type is not oversold: the public
`path: String` field does not itself enforce presence. The required-path
error is the environment parser's rule (the F4 hole
`SqliteSessionStoreConfig::from_env`), matching how
`FileSessionStoreConfig` works today.

`JournalRecord` implements Epoch's `Event` contract with unit identity:
`get_id()` returns unit, `event_type()` the fixed `aura.session_event`
string. The stream key travels separately, as an argument to
`EventStreams::append`, so nothing in the record names a stream and the
Epoch envelope stays empty. The payload's transparent serde
representation is a `serde_json::Value`, and any valid JSON row decodes
as a record — leaving `Value → SessionEvent` as this adapter's second
decode stage.

## Seam and visibility table

| Item | Visibility | Reached by | Notes |
| --- | --- | --- | --- |
| `mod epoch_journal` | private to `session_store`, gated on `session-store-sqlite` | `session_store.rs` | Not re-exported, unlike `redis::RedisSessionStore`: the runtime replay oracle goes through `build_session_store`, so nothing outside this module needs the type. |
| `EpochSqliteJournalStore` | `pub` in that private module | `SqliteSessionStore` (field, `open`, `ping`) | Constructed only by `connect`. |
| `JournalRecord` (+ `new`/`payload`) | `pub` in that private module | the store's stream type; the private tests | Trivial accessors are real. |
| `JOURNAL_CATEGORY`, `JOURNAL_EVENT_TYPE` | private consts | `connect` (F1), the `Event` impl | `aura-journal` and `aura.session_event`, both under the storage's 255-character bound. |
| `map_append_error`, `map_load_error`, `decode_entry` | private fns | `append`/`read`; the private test module | Pure seams so the error-mapping and decode oracles need no database. |
| `EpochSqliteJournalStore::ping` | `pub` in that private module | `SqliteSessionStore::ping` (real delegation) | The probe body is filled; it ran with the F2 dispatch, not F3 (see the inventory note). |
| `SqliteSessionStore` | `pub` in `pub mod session_store` | `build_session_store`'s sqlite arm | Mirrors `RedisSessionStore`'s placement. |
| `epoch_journal::tests` | `#[cfg(test)]` child module | P72's private test suite | A child module reaches the parent's private items; production bodies need no edit for the private oracles. |
| dependency `epoch-journal` | optional, `=0.2.0-beta.1`, `default-features = false`, `features = ["sqlite"]`, behind `session-store-sqlite` | `aura-web-server` | Epoch's defaults pull esdb and redis backends this server never uses. `aura-cli` forwards the feature for `aura webserver`; standalone CLI storage is untouched. |
| dev-dependency `rusqlite` | `0.37`, `bundled`, test targets only | the P72 boundary/lock fixtures | The same rusqlite the `epoch-journal` sqlite feature builds on; writes rows the public append path cannot produce. |

The server selection path is unchanged: `SessionStoreConfig::from_env`
(aura-config) → `build_session_store` → `ping()` at startup →
`build_runtime` takes `session_store.journals()`. `server.rs` needs no
edit. The adapter implements the `EventStreams` surface, not the older
`VersionedEventRepositoryWithStreams`, whose `append` takes `&mut self`
and cannot live behind `Arc<dyn JournalStore>`.

`SqliteSessionStoreConfig` is imported through its module path
(`aura_config::session_store::SqliteSessionStoreConfig`); no crate-root
facade re-export in `aura-config/src/lib.rs` is added, so the module
path is the contract.

## Hole inventory: 14 named bodies, all filled

The numbering, ownership and marker columns below are the historical
fill contract, kept unchanged as `MANIFEST.md`'s reference; the marker
column records the skeleton-era marker each body carried, and every
one of them is swept now. Fill units are P73's; F1
construction/append/error mapping, F2 read/latest/decode, F3 server
store/ping/factory, F4 environment config.

| # | Hole | File | Owner | Marker |
| --- | --- | --- | --- | --- |
| 1 | `EpochSqliteJournalStore::connect` | epoch_journal.rs | F1 | `#[expect(unused_variables)]` |
| 2 | `JournalStore::append` | epoch_journal.rs | F1 | `#[expect(unused_variables)]` |
| 3 | `map_append_error` | epoch_journal.rs | F1 | `#[expect(unused_variables)]` |
| 4 | `JournalStore::read` | epoch_journal.rs | F2 | `#[expect(unused_variables)]` |
| 5 | `JournalStore::latest` | epoch_journal.rs | F2 | `#[expect(unused_variables)]` |
| 6 | `map_load_error` | epoch_journal.rs | F2 | `#[expect(unused_variables)]` |
| 7 | `decode_entry` | epoch_journal.rs | F2 | `#[expect(unused_variables)]` |
| 8 | `EpochSqliteJournalStore::ping` | epoch_journal.rs | F3 | none (no parameters) |
| 9 | `SqliteSessionStore::open` | session_store.rs | F3 | `#[expect(unused_variables)]` |
| 10 | `build_session_store` sqlite arm (feature on) | session_store.rs | F3 | none (arm binds and prints `config.path`) |
| 11 | `build_session_store` sqlite arm (feature off) | session_store.rs | F3 | none (arm binds `_`) |
| 12 | `FromStr` `"sqlite"` arm | aura-config session_store.rs | F4 | none (arm has no binding) |
| 13 | `SessionStoreConfig::from_env` sqlite dispatch arm | aura-config session_store.rs | F4 | none |
| 14 | `SqliteSessionStoreConfig::from_env` | aura-config session_store.rs | F4 | `#[expect(dead_code)]` (nothing calls it until 13 fills) |

F2 filled the probe (hole 8) alongside the module's remaining bodies.
F3 filled the server store and both factory arms. The table preserves
the original assignment rather than this execution grouping.

Implemented for real, not holes: `JournalRecord` and its accessors and
`Event` impl, the `SessionStore` impl over `SqliteSessionStore`
(`backend`, the six capability handles, and `ping` delegating to the
journal store's probe), the `Sqlite` variant arms of
`Display`/`SessionStoreConfig::backend`, the module declarations and
feature wiring.

### Fill contracts (settled from the staged Epoch 0.2.0-beta.1 source)

F1 `connect` opens
`SqliteEventStreams::<String, JournalRecord>::open(path, JOURNAL_CATEGORY)`
and then runs `migrate()`. In `append`, the OCC vocabulary maps
`None → ExpectedVersion::NoStream` and `Some(n) → Exact(n)`; the body
stamps the next sequence into the full `SessionEvent` before encoding,
and the returned position must equal that seq.

Ceiling rule: expected positions at or above `i64::MAX` get a head read
first, before any append is attempted.

| Head vs expected at the ceiling | Outcome |
| --- | --- |
| disagrees | `Conflict` |
| matches | `Request`: the storage is exhausted, and no append is attempted |

`SequenceNumber::next` stays checked, as does every narrowing cast.

`map_append_error` maps `AppendError::LockTimeout` to `Request` —
never `Conflict`, which would permanently fence a healthy journal —
`Conflict` to `Conflict { expected, actual }` over the
`NoStream↔None, Exact↔Some` round trip, and `Backend` to `Request`.

F2 `read` pages `load_stream_page(id, from..=to, limit)`: inclusive,
oldest-first, the limit counting returned rows, rows selected before
decode, and a zero limit, reversed range, range past the head or missing
stream all reading empty while still observing the head.
`map_load_error` sends backend faults to `Request` and a payload that
fails to parse as JSON to `Decode`. `decode_entry` turns a
`Value → SessionEvent` failure into `JournalEntry::Undecodable` at the
positionally derived `from + index`, carrying the re-serialized stored
JSON as `raw` (byte-identity is not claimed; the public Epoch API never
hands back stored bytes). `latest` is the head-only probe
`load_stream_page(id, 1..=1, 0) → at()`, `NoStream` reading as `None`.

F3 `ping` is the same public page call held to a zero-limit head-only
read over a probe key, never `migrate()`, whose `BEGIN IMMEDIATE` takes
the database's write lock even with nothing pending. `open` connects the
journal store and keeps every other capability in memory. The feature-on
factory arm opens the store; the feature-off arm answers
`BackendUnavailable { backend: "sqlite", feature: "session-store-sqlite" }`,
mirroring the redis arms.

F4 parses `"sqlite"` in `FromStr` and reads the required
`AURA_SESSION_STORE_SQLITE_PATH` in `from_env`, and updates the
`FromStr` error's accepted-values message to name `sqlite`.

### Marker maintenance (historical: owned by the type owner, swept by the fills)

The sweep plan each fill inherited, now complete. Each
`#[expect(unused_variables)]` marker was swept by its owning fill when
the body started using its parameters. The `#[expect(dead_code)]` on
`SqliteSessionStoreConfig::from_env` was swept by F4 together with the
`FromStr` message update. The module-level `#![allow(dead_code)]` at
`epoch_journal.rs`'s entry covered the constructor, private helpers and
category constant that no live code reached while the fills ran; it
was removed by the type owner's final reconciliation once every item
in the module was alive, not by a fill unit. Per-item `dead_code`
expectations were deliberately not used: P72's private tests reference
the module's items, which would have unfulfilled them in the
`cfg(test)` build before any fill landed.

## Test mapping

Required bodies, per scenario: C1's oracle needs only F1's
`map_append_error`. C2–C4 and the append/read/latest/reopen
invariants need F1+F2 at store level. The ping discriminator needs
F1 construction plus the probe. The replay oracle needs F1+F2+F3,
adding F4 only where a test exercises environment selection rather
than constructing its config directly; the feature-off factory
rejection is its F3 arm, plus F4 under that same condition.
Environment parsing is F4. [MANIFEST.md](MANIFEST.md) owns the named tests
and their body dependencies, including the recorded first-red set and
the planned intermediate-red sets.

- C1 (LockTimeout→Conflict mis-mapping) — a pure unit oracle over
  `map_append_error`: LockTimeout→Request, Conflict→Conflict with both
  numbers, Backend→Request.
- C2 (key truncation/aliasing) — `append` to a >255-character session id
  fails as `Request` and the same-prefix sibling session reads empty.
- C3 (silent hole or dropped suffix) — a loose-record fixture over the
  same database writes a row this binary cannot decode as
  `SessionEvent` (a top-level `kind` this binary does not know); the
  entry returns as `Undecodable` in position order and the read
  continues past it, with `raw` the re-serialized stored JSON.
- C4 (unchecked next/casts at the ceiling) — the boundary fixtures go
  through the dev-only rusqlite. One fixture stores the maximum row and
  probes the first value beyond the representable ceiling; another
  keeps a missing stream beside a distinct colliding lower head.
- Invariants 1–5 of the spec — append/read/latest oracles, including
  dense per-session numbering, a failed append minting nothing, and
  close/reopen continuing the sequence.
- Ping discriminator — the probe runs while a competing write
  transaction is held; a migrate-on-ping wrong body contends, the page
  probe does not. Schema equality alone cannot distinguish them.
- Replay oracle — the production factory over the approved config:
  seed, reopen, `build_runtime`, `attach`, exact ordered replay and
  dense continuation. Lives in the P72-owned integration target
  `tests/epoch_journal.rs`.
- Feature-off factory rejection — the feature-off arm answers
  `BackendUnavailable`; asserted in the integration target's feature-off
  build, separately from its feature-on replay test.
- F4 — through the public `SessionStoreConfig::from_env()` with the
  env vars set, matching the existing suite's pattern; the private
  `SqliteSessionStoreConfig::from_env` is not called directly by tests.

## Residual risks

- The fills carry the coordinator's supplied verification evidence (see
  "Verified against"), not an independent rerun recorded here; no claim
  above is stronger than that evidence.
- A conflict fences the journal for good (journal.rs stops appending
  after one), so the C1 LockTimeout mis-mapping is the most damaging
  wrong body available; the oracle is pure and cheap, and must not be
  dropped.
- Cross-process fencing holds for writers sharing one database file
  (SQLite's database-wide write lock); that is not a multi-file HA
  claim, and Epoch carries no power-loss certification for this
  adapter to inherit.
- The in-memory store may take a forgotten session's `expected` as
  where it stands; SQLite never forgets, so that difference is
  documented here rather than implemented.
- The `aura-config` facade re-export of `SqliteSessionStoreConfig`
  (`aura-config/src/lib.rs`) is not added; the module path above is
  the contract.

## Verified against

- Filled source revision `ee445112` (tree
  `503bc152dd18c842c848c01035c3d677409744ba`): all fourteen bodies
  named above are filled, and this record's current-state claims are
  stamped against it. The basis is the coordinator's supplied
  evidence, retained with the board's private continuation receipt,
  not an independent rerun by this record. Both strict no-todo Clippy
  states and nightly fmt pass on that tree, and the full workspace
  test matrix exits zero in both feature states with all 27 new test
  names green in their proper builds. Thirteen selected wrong-body
  controls — eight adapter, five wiring, on the trees later committed
  as `6102809b` and `ee445112` — compile and fail on their named
  discriminators; no exhaustive mutation or release/crash
  certification is claimed.
- Independent implementation review status, from the coordinator's
  follow-up: the coherent adapter at `6102809b` and the coherent
  wiring at `ee445112` each carry an independent Sol implementation
  review PASS with zero findings, the owner having verified the
  reviewers' native metadata. Neither PASS closes this card's final
  Gate D or user acceptance; both remain open.
- P72 test source: `49844fd4eee86e1d9459153f2a929751068359fd`. At that
  revision the tests and their coverage map were present and the
  production source was still the unfilled skeleton; the first-red
  results established reachability, not implemented persistence or
  executed wrong-body controls.
- Source commit `bcdebf974e0b9f2e239415fc0e323b0bfd165d0a`, over input
  `f76caf1f193189b98a33058d2cb5585405ce93f4`: the compiled skeleton.
  Both fresh panel seats reviewed that commit with zero blocking
  findings, each seat independently passing the checks below. A
  documentation-only commit on top of it (this record's own repair
  included) changes this record, not the verified source.
- Approved specification: `.review/aura-a1-replay/inputs/approved-spec-v2.md`,
  SHA256 `56a0bb59dfa9a543428fe15076e372a835e4a1d3d1562bb121cf01d99a2d188a`
  as named by the assignment. This executor's independent checksum
  re-verification was permission-denied and was not retried through
  another tool.
- Checks verified against the skeleton commit, in both feature states:
  `cargo +nightly fmt --check`,
  `cargo check --workspace --all-targets --locked --offline`,
  `cargo check --workspace --all-targets --locked --offline --features aura-cli/session-store-sqlite`,
  and the same two states of
  `cargo clippy --workspace --all-targets --locked --offline -- -D warnings -A clippy::todo`.
  All passed; the resolved `epoch-journal 0.2.0-beta.1` lock checksum
  matches the coordinator-verified crates.io checksum recorded in the
  specification.
