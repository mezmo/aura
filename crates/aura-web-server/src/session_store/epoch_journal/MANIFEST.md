# Test coverage manifest: A1 SQLite journal persistence (P72 candidate)

<!-- vale ai-tells.VerbTricolon = NO -->
<!-- vale-reason: This paragraph defines the map and identifies its fixed specification; it contains no parallel verb list. -->
The integrated map from the approved specification to the named tests
and the bodies each requires. The map was written against the
accepted skeleton, all 14 behavior bodies holes, and its red-set
sections below record that first-red stage as history; the completed
candidate is source revision `ee445112`, where all 14 bodies are
filled and every new test name is green in its proper feature build.
Expected behavior comes from approved specification revision 2,
referenced below as the spec by section name; SHA256
56a0bb59dfa9a543428fe15076e372a835e4a1d3d1562bb121cf01d99a2d188a,
staged with the P72 inputs.
<!-- vale ai-tells.VerbTricolon = YES -->

Fixture access: the loose undecodable writer and the ordinary heads
use Epoch's public stream APIs; the dev-only rusqlite 0.37 (bundled)
writes only the three sparse boundary rows. No external SQLite tool is
invoked. The sparse boundary rows are storage-representation fixtures;
they carry no production-ingress or crash-certification claim.

## Scope of the claim

A green candidate is evidence for the tested surfaces only: the three
`JournalStore` methods; error and decode mapping; the storage ceiling;
the read-only probe; factory selection; runtime replay after reopen.
The exclusions table names every claim this suite does not make.
Fixture rows inserted directly by the tests are representation
fixtures, not production-ingress evidence.

## Suites and commands

| Suite | Filter command |
| --- | --- |
| aura-config session store env | `cargo test -p aura-config --locked --offline session_store::tests::` |
| private journal oracles (feature on) | `cargo test -p aura-web-server --locked --offline --features session-store-sqlite --lib epoch_journal::tests::` |
| public-path integration (feature on) | `cargo test -p aura-web-server --locked --offline --features session-store-sqlite --test epoch_journal` |
| public-path integration (feature off) | the same target in a feature-off build (P74's matrix) |

## Spec to test map

Each named test appears once. Hole numbers are `DESIGN.md`'s 14-hole
inventory; F1 = holes 1-3 (connect, append, `map_append_error`), F2 =
4-7 (read, latest, `map_load_error`, `decode_entry`), F3 = 8-11 (ping,
`SqliteSessionStore::open`, both factory arms), F4 = 12-14 (backend
parse, env dispatch, sqlite config env read).

### aura-config: backend selection (`AURA_SESSION_STORE=sqlite`, required path)

| Test | Spec anchor | Bodies | First red | Rejects |
| --- | --- | --- | --- | --- |
| `sqlite_backend_parses` | the new backend value parses | F4 #12 | todo panic #12 | rejecting `sqlite` as unknown |
| `sqlite_backend_displays` | the backend's wire vocabulary | none: Display's `Sqlite` arm is real | passes | display drift of the backend tag |
| `sqlite_backend_reads_path_from_env` | backend selection carries the required path | F4 #12, then #13, then #14 | todo panic #12 | mis-dispatch; a dropped or defaulted path |
| `sqlite_requires_path` | required `AURA_SESSION_STORE_SQLITE_PATH` | F4 #12, then #13, then #14; the error is #14's | todo panic #12 | silently defaulting the missing path |
| `sqlite_empty_path_is_treated_as_missing` | blank counts as absent | F4 #12, then #13, then #14; the rule is #14's | todo panic #12 | accepting a blank string as a real path |

### private: pure error mapping (no database)

| Test | Spec anchor | Bodies | First red | Rejects |
| --- | --- | --- | --- | --- |
| `lock_timeout_maps_to_request_not_conflict` | C1: lock waits are never conflicts | F1 #3 | todo panic #3 | `LockTimeout` mapped to `Conflict`, permanently fencing a healthy journal |
| `backend_append_error_maps_to_request` | backend append faults are requests | F1 #3 | todo panic #3 | a backend fault as `Decode` or `Conflict` |
| `conflict_keeps_expected_and_actual_numbers` | OCC conflict keeps both numbers (`Exact`↔`Some`) | F1 #3 | todo panic #3 | swapped, dropped or renumbered sides |
| `no_stream_expectation_conflicts_as_expected_none` | OCC: `NoStream`↔`None`, writer's side | F1 #3 | todo panic #3 | a fabricated expected number, a dropped observed head |
| `missing_stream_conflict_keeps_both_sides` | OCC: missing-stream vocabulary | F1 #3 | todo panic #3 | a fabricated actual, a collapse into `Request` |
| `load_backend_fault_maps_to_request` | read faults: backend→`Request` | F2 #6 | todo panic #6 | a backend fault misreported as a record defect |
| `load_payload_fault_maps_to_decode` | read faults: a payload that is not JSON maps to `Decode` | F2 #6 | todo panic #6 | malformed stored JSON surfacing as `Request`, misreporting a record defect as retryable |

### private: ordinary journal contracts (fresh database per test)

| Test | Spec anchor | Bodies | First red | Rejects |
| --- | --- | --- | --- | --- |
| `append_read_and_latest_preserve_the_whole_envelope` | the exact mapping table; invariant 4's round trip | F1 #1,#2 + F2 #4,#5,#7 | todo panic #1 | non-dense numbering; dropped or fabricated `run_id`; altered stamps; a payload mangled in the JSON round trip |
| `read_pages_inclusively_oldest_first_with_limit_counting_entries` | `read` is inclusive, ordered, limit counts rows | F1 #1,#2 + F2 #4,#7 | todo panic #1 | half-open bounds; newest-first; a limit counting spanned positions or applied from the head |
| `missing_stream_zero_limit_reversed_range_and_past_tail_read_empty` | the empty-page arms | F1 #1,#2 + F2 #4,#5 | todo panic #1 | erroring on or reading rows for an unseen session; a zero limit as unlimited; swapped reversed bounds; a clamped past-tail range; a fabricated head |
| `a_failed_append_keeps_both_numbers_and_mints_nothing` | OCC parity; invariant 1 | F1 #1,#2,#3 + F2 #4,#5 | todo panic #1 | dropped or swapped conflict sides; `None` as append-anywhere; a refused append that mints |
| `sessions_number_and_read_independently` | per-session streams; invariant 2 | F1 #1,#2 + F2 #4,#5 | todo panic #1 | a global counter; cross-stream leakage; one session's append moving another's head |
| `a_reopen_retains_events_and_continues_the_dense_sequence` | invariant 5 | F1 #1,#2 + F2 #4,#5,#7 | todo panic #1 | event loss on reopen; head amnesia; renumbering from 1 |
| `an_overlong_session_id_fails_as_request_and_cannot_alias_its_prefix` | C2: the 255-character key bound | F1 #1,#2,#3 + F2 #4,#5 | todo panic #1 | key truncation aliasing the sibling (silent success, or `Conflict` against the sibling's head); key hashing; a CHECK failure misclassified as `Conflict` or `Decode` |

### private: representation and boundary fixtures

`an_overlong_session_id_with_nul_is_refused` covers C2 when SQLite's text
length differs from the full key's character count (F1 #2, F2 #4-#5).

| Test | Spec anchor | Bodies | First red | Rejects |
| --- | --- | --- | --- | --- |
| `a_journal_record_is_its_payload_with_a_fixed_type_and_no_identity` | the record's contract: transparent JSON with a fixed event type and unit identity | none: `JournalRecord` and its `Event` impl are real | passes | a wrapper around the payload; JSON the record refuses; an event type read out of the payload or over the length bound; the record naming its own stream |
| `an_undecodable_row_returns_in_place_with_its_json_and_the_read_continues` | C3; invariant 4 | F1 #1,#2 + F2 #4,#7 | todo panic #1 | skipping the undecodable row; failing the whole read (dropped suffix); `raw` that is not the re-serialized stored JSON; a limit that ignores the selected row; a wrong entry position |
| `the_last_representable_append_lands_and_exhaustion_refuses_without_a_change` | C4: the ceiling rule | F1 #1,#2,#3 + F2 #4,#5 | todo panic #1 | an unchecked append at the ceiling (a conflict or overflow where the exhausted `Request` belongs); a refusal that still mints |
| `a_stored_maximum_row_answers_reads_and_refuses_appends_beyond_the_ceiling` | C4: the ceiling and the u64 recheck | F1 #1,#2,#3 + F2 #4,#5 | todo panic #1 | above-ceiling read cursors aliasing the stored maximum; a narrowing upper bound dropping it; a renumbered expected side; a fabricated actual; refusals that move rows or head |
| `an_at_ceiling_expectation_conflicts_with_the_head_the_store_actually_read` | C4: the head read behind the ceiling rule | F1 #1,#2,#3 + F2 #4,#5 | todo panic #1 | a 32-bit ceiling guard mistaking the colliding lower head (`u32::MAX`) for exhaustion; unconditional exhaustion for at-ceiling expectations; a fabricated or renumbered head; a refusal that mints |
| `the_probe_answers_beside_a_held_write_transaction` | F3: the probe is a page read, never a migration | F1 #1 + F3 #8 | todo panic #1 | a probe taking the database's write lock (`migrate`-shaped), which the held transaction must fail |

### public-path integration target (`tests/epoch_journal.rs`)

`explicit_memory_database_is_volatile` covers explicit `:memory:` selection,
successful appends and an empty journal after reopening (F1-F3).

| Test | Spec anchor | Bodies | First red | Rejects |
| --- | --- | --- | --- | --- |
| `configured_factory_runtime_replays_after_reopen` | the replay acceptance oracle | F3 #9,#10 + F1 #1,#2,#3 + F2 #4-#7 | todo panic #10 (the feature-on factory arm) | a volatile factory or runtime handoff; head amnesia on reopen; a renumbering or skipping append |
| `feature_off_factory_refuses_the_sqlite_backend` | the feature-off factory arm | F3 #11 | todo panic #11 (feature-off build) | a filesystem attempt instead of the structural `BackendUnavailable` naming backend and feature |

## The 14 holes and the tests that require them

All 14 are filled at source revision `ee445112`; the numbering is
kept as the map's reference. Required by names the tests whose path
includes the hole once the earlier holes on that path have filled; a
first-red run reaches only the first hole on each path (hole 1 for
the database-backed tests; holes 3 and 6 for the pure mapper tests;
hole 12 for the config tests; holes 10 and 11 for the two integration
builds).

| # | Hole | Fill | Required by |
| --- | --- | --- | --- |
| 1 | `EpochSqliteJournalStore::connect` | F1 | every database-backed private test; the replay seed |
| 2 | `JournalStore::append` | F1 | the ordinary, boundary and replay suites |
| 3 | `map_append_error` | F1 | five mapper tests; the OCC, C2 and ceiling suites |
| 4 | `JournalStore::read` | F2 | the ordinary, C3 and ceiling suites; the replay read-back |
| 5 | `JournalStore::latest` | F2 | the ordinary and ceiling suites; the replay head capture |
| 6 | `map_load_error` | F2 | `load_backend_fault_maps_to_request`, `load_payload_fault_maps_to_decode` |
| 7 | `decode_entry` | F2 | every `read` (each row decodes); C3's undecodable entry |
| 8 | `EpochSqliteJournalStore::ping` | F3 | `the_probe_answers_beside_a_held_write_transaction` |
| 9 | `SqliteSessionStore::open` | F3 | the replay oracle (behind the factory) |
| 10 | factory arm, feature on | F3 | `configured_factory_runtime_replays_after_reopen` |
| 11 | factory arm, feature off | F3 | `feature_off_factory_refuses_the_sqlite_backend` |
| 12 | `FromStr` `"sqlite"` arm | F4 | the four env-red config tests |
| 13 | `SessionStoreConfig::from_env` sqlite dispatch | F4 | the three `from_env` tests: `sqlite_backend_reads_path_from_env`; `sqlite_requires_path`; `sqlite_empty_path_is_treated_as_missing` |
| 14 | `SqliteSessionStoreConfig::from_env` | F4 | those three tests; the required-path error and the blank-as-missing rule are #14's |

No test requires F4 through the integration target: both integration
tests construct their `SessionStoreConfig` directly, so environment
selection is owned by the config suite alone.

## The recorded first-red set

Todo panics proved reachability only; no compile error was intended.

- aura-config filter: 4 red, each first-panicking at hole 12 (the
  parse arm runs before the dispatch holes), plus 1 passing check
  (`sqlite_backend_displays`, already real).
<!-- vale ai-tells.VerbTricolon = NO -->
<!-- vale-reason: This is the finite numeric partition of the required private-test suite, not rhetorical parallel verbs. -->
- private filter, feature on: 19 red, 1 passing. The reds: 7 mapper
  reds (5 at hole 3, 2 at hole 6); 7 ordinary reds at hole 1; this
  unit's 5 database reds at hole 1. The passing one is the pure
  representation test
   (`a_journal_record_is_its_payload_with_a_fixed_type_and_no_identity`,
   over no hole).
<!-- vale ai-tells.VerbTricolon = YES -->
- integration target, feature on: 1 red
  (`configured_factory_runtime_replays_after_reopen`, hole 10's
  todo).
- integration target, feature off: 1 red
  (`feature_off_factory_refuses_the_sqlite_backend`, hole 11's
  todo).

The candidate held 27 distinct new test names. The feature-on run set
covered 26 of them: 24 expected reds and 2 already-real passes. The
feature-off build ran the remaining name separately as one
integration red. Across both builds: 25 expected reds and 2 passes.
All 27 names are green at source revision `ee445112` in their proper
feature builds: 26 in the feature-on workspace matrix, and the
remaining integration name in the feature-off matrix.

## Intermediate-red sets, fill by fill (planned grouping)

The sets below are the contract's planned grouping, retained as the
plan of record. The actual execution grouped the probe (hole 8) with
the F2 dispatch, so the recorded after-F2 state is the whole private
filter green, ping included, and F3's unit took the server store and
factory arms alone.

- After F1 (holes 1-3): the five `map_append_error` mappers pass; the
  two `map_load_error` mappers stay red (hole 6). Every ordinary test
  and this unit's C3 test proceed past seeding: the paging, empty-arms,
  C2 and C3 tests panic at hole 4 (their first `read`); the envelope, OCC,
  separation and reopen tests at hole 5 (their first `latest`); this
  unit's three ceiling tests at hole 5. The ping test panics at hole 8.
- After F2 (holes 4-7): the whole private filter is green except the
  ping test (hole 8). Config and both integration targets stay red.
- After F3 (holes 8-11): the ping test and the feature-on replay
  oracle go green (the replay needs F1 and F2, already landed); the
  feature-off test goes green in its own build once hole 11 fills.
- After F4 (holes 12-14): the config suite goes green. The complete
  candidate is green in both feature states.

## Critical controls: thirteen rejected, the rest unexecuted

Each row names a wrong body and the test meant to reject it. Thirteen
selected mutants were compiled in the coordinator's disposable control
worktrees and failed on their named discriminators — eight adapter
controls on the tree committed as `6102809b`, five wiring controls on
the tree committed as `ee445112` — per the control evidence retained
with the board's private continuation receipt. The rows marked not
executed remain pending, so these results cover only the selected controls.
The c4-unchecked failure occurred under the debug test profile;
it certifies neither release-mode behavior nor crash durability.
A hole panic is not a rejection; no control ran against holes.

| Wrong body | Rejected by | Control run |
| --- | --- | --- |
| C1: `LockTimeout` mapped to `Conflict` | `lock_timeout_maps_to_request_not_conflict` | rejected (adapter control c1) |
| OCC sides swapped, or `None` treated as append-anywhere | `a_failed_append_keeps_both_numbers_and_mints_nothing` | not executed |
| Envelope stamped from a wrong base, or the caller's `run_id` dropped | `append_read_and_latest_preserve_the_whole_envelope`, `a_reopen_retains_events_and_continues_the_dense_sequence` | not executed |
| Half-open read bounds | `read_pages_inclusively_oldest_first_with_limit_counting_entries` | not executed |
| Zero limit read as unlimited | `missing_stream_zero_limit_reversed_range_and_past_tail_read_empty` | not executed |
| C2: stream key truncated (or hashed) to fit the bound | `an_overlong_session_id_fails_as_request_and_cannot_alias_its_prefix` | rejected (adapter control c2) |
| C3: the undecodable row skipped, or the read stopped at it | `an_undecodable_row_returns_in_place_with_its_json_and_the_read_continues` | rejected (adapter control c3-skip) |
| C3: `raw` carried as something other than the re-serialized stored JSON | the same test's byte assertion | rejected (adapter control c3-raw) |
| C4: the ceiling head-read removed, so an at-ceiling append is attempted | the two exhaustion-`Request` assertions (`the_last_representable_append_lands_and_exhaustion_refuses_without_a_change`, `a_stored_maximum_row_answers_reads_and_refuses_appends_beyond_the_ceiling`) | rejected (adapter control c4-unchecked, against `the_last_representable_append_lands_and_exhaustion_refuses_without_a_change`; failed by debug-profile overflow, no release-mode claim) |
| C4: every at-ceiling expectation answered `Request` without reading the head, or the head fabricated | `an_at_ceiling_expectation_conflicts_with_the_head_the_store_actually_read` | not executed |
| C4: the ceiling guard comparing expected and actual at 32-bit width, misclassifying the colliding head as exhaustion | the same test's full-width `Conflict` equality | rejected (adapter control c4-collision) |
| C4: a truncating cast in the adapter's read bounds | the above-ceiling cursor reads in `a_stored_maximum_row_answers_reads_and_refuses_appends_beyond_the_ceiling` | rejected (adapter control c4-read) |
| F3: `ping` shaped as a migration, taking the write lock | `the_probe_answers_beside_a_held_write_transaction` | rejected (adapter control probe) |
| Factory or runtime handoff kept volatile | `configured_factory_runtime_replays_after_reopen` | rejected (wiring control volatile) |
| `latest` forgetting a reopened stream | the reopen tests and the replay oracle | not executed |
| Feature-off arm answering a filesystem error instead of naming the feature | `feature_off_factory_refuses_the_sqlite_backend` | rejected (wiring control feature-off) |
| Config: missing path silently defaulted; blank accepted as a path; sqlite mis-dispatched | `sqlite_requires_path`, `sqlite_empty_path_is_treated_as_missing`, `sqlite_backend_reads_path_from_env` | rejected (wiring controls default-path, blank-path, dispatch) |

## Exclusions

| Surface | Why it is not covered here, or who owns it |
| --- | --- |
| Crash and power-loss certification | excluded by the card; the spec records Epoch's own disclaimer and inherits nothing stronger |
| A runtime corruption validator for well-typed foreign rows | excluded by the spec's invariant list; the C3 fixture is a payload-kind unknown only |
| Writers on other database files, multi-file HA | out of scope; fencing is per-file by the storage's own lock |
| Standalone CLI store selection | excluded by the approved server-only scope; the CLI keeps its in-memory store |
| Durable approvals, tasks, skills, runs or bus on this backend | the backend keeps every capability but journals in memory by design; no test claims their durability |
| Epoch's `load_stream`, `load_stream_from`, `load_category`, feed, outbox, saga and batch surfaces | not called by the adapter's mapping; owned by Epoch's own conformance suites |
| The adapter-written `event_type` column's on-disk value | the fixed type is pinned at the `Event` impl (the representation test); the page read never consults the column, so no adapter-path assertion exists |
| Epoch's esdb, postgres and redis backends | not compiled in (`default-features = false`); nothing to test |
| The feature-off factory arm under the feature-on command | compiled out; owned by the feature-off build in the stage matrix |
| Marker and allowance maintenance (`#[expect]` sweeps, the module-level `dead_code` allowance) | owned by the P73 fill units and the type owner's final reconciliation per `DESIGN.md`, never by tests |
| Living-document updates (the InMemory-only sentence, storage design anchors, `DESIGN.md` stage notes) | owned by the fill and integration Gate D reconciliations, not by this map |
