# What the SDK does that the contract does not say

The contract (`crates/aura-runtime-proto/proto/aura/runtime/v1/runtime.proto`) generates each language's types and calls. This page is the rest: what an SDK does around those calls. A port of the SDK to another language follows these rules and uses the Rust code only as an example.

Each rule names the functions that carry it, as `module::function`. Each of those functions names its rule in its doc comment. Until a fill card writes a function's body, it is a `todo!()`.

Each check that refuses a value has an error type of its own, which lists only what that check refuses. A program matches only on what a call can return.

Each claim a rule makes has an id, such as `B12.3`, and the conformance cases in `sdk/conformance/` name the claims they check. A claim that holds on more than one stream names those streams after its id, such as `B10.1 [follow, session-watch, run-watch]`: `follow` is a run's events (`RunEvents`), `session-follow` is a session's events (`SessionEvents`), `session-watch` is the session watch and `run-watch` is the run watch. Each stream is then a claim of its own, `B10.1@follow` and so on.

## B1. Settings from the environment

- B1.1. `AURA_URL` is where AURA serves the contract. Without it, the client is not built (`ConfigError::MissingUrl`).
- B1.2. `AURA_TOKEN`, if set, is a bearer token sent on every call. Set and blank, it is refused as B4.10 says.
- B1.3. Each value is checked as rules B2 and B4 say, and a refusal names which setting it was: `ConfigError::Url` or `ConfigError::Token`.
- B1.4. A client that cannot be built from them is `ConfigError::Build`, with the `ClientBuildError` of B2.

Carried by: `client::Aura::from_env`.

## B2. Building a client

- B2.1. The URL is an absolute `http` or `https` URL. Anything else is refused (`UrlError`).
- B2.2. The wire protocol is Connect unless the program picks gRPC or gRPC-Web, each with the binary proto codec. A Connect library whose default is JSON is set to binary.
- B2.3. `http` talks HTTP/1.1, or HTTP/2 by prior knowledge for gRPC, which needs it. `https` talks TLS, as B25 says.
- B2.4. Building takes values already checked, so it can fail only in the transport: TLS that cannot be set up (B25.3) is `ClientBuildError::Tls`, and an HTTP client that cannot be built is `ClientBuildError::ClientBuild`. Both carry text for a log only.

Carried by: `client::BaseUrl::from_str`, `client::AuraBuilder::build`, `url::parse_http_url`.

## B3. Headers on every call

- B3.1. `x-aura-contract-version` with the contract version the client was generated from (`aura_runtime_proto::CONTRACT_VERSION`). AURA sends any event kind newer than that version as `unknown`, with the event's JSON, and a run status newer than it as the nearest status that version has.
- B3.2. `Authorization: Bearer <token>` when the program gave a token.
- B3.3. Every extra header the program gave. The values given for one name go in the order given. HTTP keeps no order across names.
- B3.4. A program cannot add a header the SDK or its transport sets: `authorization`, `content-type`, `x-aura-contract-version`, `x-aura-metadata`, `x-aura-webhook`, `x-aura-claim-token`, `idempotency-key`, `host`, `content-length` and `te`. Those names are one set, `client::RESERVED_HEADERS`, and an extra header that names one is `ExtraHeaderError::Reserved`.

Carried by: `client::AuraBuilder::build`, `client::ExtraHeader::new`.

## B4. Values refused before sending

- B4.1. The SDK checks a value once, when the program makes it, and refuses one AURA would refuse rather than send it.
- B4.2. Ids and names (run, event, agent, tool call, tool, MCP tool, checkpoint, session name, agent name) are not blank: not empty, and not only whitespace (`IdError`, with the kind of id).
- B4.3. A session id has the form AURA gives one: `cs_` for a session started fresh or by name, or `cl_` for a chat lane's session, then 32 lowercase hex digits (`SessionIdError`). AURA lowercases a name before it reads it, and mints ids in lower case, so it never sends upper case. AURA makes no other form, so one it sends is an unexpected response (B17).
- B4.4. A session id becomes a session name to start on only when it is a `cs_` id, which AURA keeps as it is. A lane's `cl_` id is refused (`LaneSessionError`): AURA would hash it into another session, and the SDK never starts on a chat's lane.
- B4.5. A prompt and a cancel reason are not blank (`TextError`, with the kind of text). These are what a program sends. A cancel reason read back from AURA is plain text (B12). Instructions are refused as B29.2 says.
- B4.6. An MCP server's name is ASCII letters, digits, `_` and `-`, and not empty (`McpServerNameError`). It goes before a tool's name on the run, so it holds nothing a provider refuses in a tool name.
- B4.7. Two MCP servers on one start never share a name (`McpServersError::DuplicateName`).
- B4.8. A run timeout is 1 to 86400 seconds (`TimeoutError`).
- B4.9. An event type name is lower snake case ASCII, such as `tool_start` (`EventTypeNameError`). This is for names a program sends, in a filter or a webhook. Names AURA sends are read as rule B12 says.
- B4.10. A bearer token, an extra header's value and an MCP server's header value are visible ASCII, spaces and tabs allowed (`HeaderValueError`): text that gRPC metadata and every HTTP version carry as it is. A bearer token is not blank either: HTTP drops the space after `Bearer`, so `Bearer ` with nothing after it reaches a server as `Bearer`, which no server reads as a token. An extra header's name is a valid header name (`HeaderNameError`).
- B4.11. URLs are absolute `http` or `https` URLs (`UrlError`).
- B4.12. No text value is cut to a length. Where AURA states a limit, the SDK refuses a value past it when the program makes it: a run's instructions (B29.2), a message's author (B30.2), and an MCP server's name and how many servers one start names (B31.3, B31.4). AURA's refusal of a value too long for a limit it does not state arrives as `StartError::InvalidRequest`.

Carried by: `ids::RunId::try_from`, `ids::SessionId::try_from`, `ids::EventId::try_from`, `ids::AgentId::try_from`, `ids::AgentName::try_from`, `ids::SessionName::try_from` (from text and from a `SessionId`), `ids::ToolCallId::try_from`, `ids::ToolName::try_from`, `ids::CheckpointRef::try_from`, `mcp::McpToolName::try_from`, `mcp::McpServerName::try_from`, `mcp::McpServerUrl::from_str`, `mcp::McpServers::insert`, `mcp::SecretHeaders::insert`, `start::Prompt::try_from`, `start::RunTimeout::from_secs`, `run::CancelReason::try_from`, `events::EventType::try_from`, `client::BearerToken::try_from`, `client::ExtraHeader::new`, `url::parse_http_url`.

## B5. Labels are refused, never cut

- B5.1. Labels travel in the `x-aura-metadata` header as `key:value` pairs joined by commas. AURA answers a start with labels it cannot read with a 400, so the SDK refuses the same labels when the program adds them. It never drops or shortens a pair: a cut pair could be the one a program filters runs by.
- B5.2. At most 16 pairs on one run. The 17th is refused (`LabelsError::TooMany`).
- B5.3. No key twice (`LabelsError::DuplicateKey`).
- B5.4. A key is not empty and holds no `:` or `,` (`LabelKeyError`).
- B5.5. A value holds no `,`. It may be empty, and it may hold `:` (`LabelValueError`).
- B5.6. Keys and values are visible ASCII, spaces inside allowed, and have no space at either end (`LabelKeyError::SpaceAtEnd`, `LabelValueError::SpaceAtEnd`).
- B5.7. The SDK takes none of the 16 pairs for itself.
- B5.8. No labels means no header.
- B5.9. A run's summary gives back the labels its start carried, read as B17.2 says.
- B5.10. AURA lists only the runs whose labels hold every pair a listing gives, each with the same key and the same value. A listing's `metadata` holds lists of pairs, each read as the header is (B5.1), so pairs may come in one list or in several. The SDK lists runs by label only to find a program's runs again (B24).

Carried by: `labels::LabelKey::try_from`, `labels::LabelValue::try_from`, `labels::Labels::insert`, `labels::Labels::header_value`, `run::labels_from_metadata`.

## B6. Webhooks

- B6.1. A start names each URL AURA posts the run's events to in its own `x-aura-webhook` header: the URL, `; events=`, then the event type names joined by commas, for example `https://example.com/hook; events=finished,failed,cancelled`.
- B6.2. The URL cannot hold `;`, `,` or a space, so the header reads back as written (`WebhookUrlError::NotHeaderSafe`). A query string that needs those characters percent-encodes them.
- B6.3. A start may name several webhooks, one header each.
- B6.4. AURA posts each event of the types a webhook names, and the run's ending whatever it names, as `application/json` whose body is the event as the runtime API's `GET /aura/runs/{id}/events` sends it, with its `id` and `seq`. That is not the contract's `SessionEvent` in proto3 JSON. Posts are not signed. A webhook's events come in order, and AURA tries an event again until it gets a 2xx or gives the event up, so a receiver may get an event more than once. The SDK reads a posted body into a `Delivery`: the run's id, the event's position, and the event read as rule B12 says, as the service would send it to this client, so a delivery and a follow read an event alike. An event the SDK cannot read whole, a kind newer than the client or a kind holding a value newer than it such as a cancel cause, is `RunEvent::Unknown`, with the type name the body gives and the body as its JSON. A receiver drops a repeat by its position and reads what it missed with `Aura::resume`.
- B6.5. A body that is not one event of a run is `DeliveryError`: not JSON, JSON that is not an event as that route writes it, such as one with no `seq` or with no `type` in its payload, and an event of no run. Its text is for a log and never repeats the body.

Carried by: `webhook::WebhookUrl::from_str`, `webhook::Webhook::header_value`, `webhook::parse`.

## B7. Starting a run

- B7.1. The request's messages are the conversation's earlier messages in order, then the prompt as the last user message, then the results of any client tool calls made answering it (B32.7).
- B7.2. Labels and webhooks go in headers (B5, B6), everything else in the request body.
- B7.3. The session is the start's `SessionTarget`: none for `Fresh`, the name for `Named`, and the name with `fail_on_agent_mismatch` set for `NamedForAgent`.
- B7.4. An MCP server's headers go in the body, never in a log or an error.
- B7.5. The call answers once AURA has accepted the run, with the run's summary, as `StartOutcome::Started` unless B28.4 says the run was found by its key.
- B7.6. AURA's refusals become `StartError` by the `ErrorDetail.type` word the table below lists, then by the code when the word is missing or unknown: `session_busy` is `SessionBusy`, `session_claimed` is `SessionClaimed`, `agent_mismatch` is `AgentMismatch`, `agent_not_found` is `UnknownAgent`, `client_tools_not_taken` is `ClientToolsNotTaken`, any other `INVALID_ARGUMENT` is `InvalidRequest`, `UNAVAILABLE` is `Unavailable` (shutdown or the store), and `INTERNAL` or any other code is `Internal`. A call that never reached AURA is `Transport`.

Carried by: `client::Aura::start_run`, `start::StartRun::into_request`.

### The refusals AURA sends

- B7.7. Every refusal carries one `ErrorDetail` as its error detail. Its `type` is the word the HTTP routes put in the OpenAI error envelope, or a finer word where the HTTP routes tell two refusals apart only by their message. The table goes by the envelope's word, whatever HTTP status carries it.
- B7.8. AURA's words in a refusal never repeat a value that may hold a secret: a header's value, an MCP server's headers, a webhook's URL, or a URL's userinfo or query. The SDK keeps none of those words either (B19.4).

| Envelope type word (HTTP status) | Refusal | Code | `ErrorDetail.type` |
|---|---|---|---|
| `session_busy` (409) | the session has a live run | `FAILED_PRECONDITION` | `session_busy` |
| `session_claimed` (409) | the session has a claimant | `FAILED_PRECONDITION` | `session_claimed` |
| `invalid_request_error` (400) | the session's newest run is another agent's, on a start that asked for the same agent | `FAILED_PRECONDITION` | `agent_mismatch` |
| `invalid_request_error` (400) | no loaded agent has the given name | `INVALID_ARGUMENT` | `agent_not_found` |
| `client_tools_not_taken` (400) | a start offers client tools to an agent that takes none | `INVALID_ARGUMENT` | `client_tools_not_taken` |
| `invalid_request_error` (any other 4xx) | the route's own checks, and body rejections such as 413 and 415 | `INVALID_ARGUMENT` | `invalid_request_error` |
| `not_found` (404) | no such run or session | `NOT_FOUND` | `not_found` |
| `service_unavailable` (503) | shutting down, or the store refuses for now | `UNAVAILABLE` | `service_unavailable` |
| `internal_error` (500) | anything else AURA failed at | `INTERNAL` | `internal_error` |

## B8. Resume positions come in pairs

- B8.1. A position is a place on a session's stream: an event's id and its sequence number. They travel together, and a position is never half sent.
- B8.2. A position is good for any read of that session's stream. A run's read may open after an event of an earlier run of the same session.
- B8.3. A pair AURA's journal does not hold, the id not being the event at that number, reads as a gap and then everything AURA holds, as B11 says.
- B8.4. A reader keeps the last event it has read. Its position is where it opened until it reads one.
- B8.5. A program saves its place as a `ResumePoint`, the run and the position together. `Aura::resume` opens a later read after it.

Carried by: `events::RunEvents::poll_next`, `client::FollowRun::after`, `client::Aura::resume`, `events::RunEvents::resume_point`.

## B9. Reopening a dropped stream

- B9.1 [follow, session-follow, session-watch, run-watch]. When a stream drops, the SDK opens it again after the last event it read.
- B9.2 [follow, session-follow, session-watch, run-watch]. It waits 1s before the first try and doubles the wait after each failed try, up to 30s.
- B9.3 [follow, session-watch, run-watch]. A refusal no try can change ends the stream with that error: `RunStreamError` for a run's events, which includes no such run, `SessionWatchError` for the session watch, and `RunWatchError` for the run watch. Neither watch follows one run, so neither can be refused for no such run. The session watch sends no query, so AURA has nothing in it to refuse, and only the run watch has `Refused`. A refusal is read by its code alone, since over gRPC one sent before the stream's first message carries no `ErrorDetail`. On a run's events, `NOT_FOUND` is `RunStreamError::RunNotFound`, `INVALID_ARGUMENT` is `Refused`, `UNAVAILABLE` and a call that never reached AURA are tried again, and any other code is `Internal`. On the session watch, `UNAVAILABLE` and a call that never reached AURA are tried again, and any other code is `SessionWatchError::Internal`. On the run watch, `INVALID_ARGUMENT` is `RunWatchError::Refused`, `UNAVAILABLE` and a call that never reached AURA are tried again, and any other code is `Internal`. On both watches `NOT_FOUND` is `Internal` too, as AURA may send it when it does not serve the watch at all.
- B9.4 [session-watch, run-watch]. The watches have no position to reopen after. A reopened session watch starts again from the `sessions` snapshot AURA sends first (B14). A reopened run watch yields `RunActivity::Missed { missed_events: None }` first, since nobody counted what it missed while it was closed.
- B9.5 [session-watch, run-watch]. A watch whose first open fails is tried again as a dropped stream is, with the same waits, and yields nothing for the failed tries: the session watch's first item is still the first snapshot, and the run watch yields no `Missed`, since its events start when AURA first sends on it. A refusal no try can change ends it at once, as B9.3 says.
- B9.6. Once AURA has sent anything on the run watch, a heartbeat included, events may go unseen while its stream is stopped. The watch yields one `Missed { missed_events: None }` before the first item a reopened stream gives. Stops with no item between them give one `Missed`, however many there are and however many tries the reopens take. A stop before AURA has sent anything gives none.
- B9.7 [session-watch, run-watch]. A watch has no last event, so a watch's stream that AURA ends without `stream_closing` has dropped, and is reopened as B9.1 says.

Carried by: `events::RunEvents::poll_next`, `session::SessionEvents::poll_next`, `watch::SessionWatch::poll_next`, `watch::RunWatch::poll_next`.

## B10. A silent stream is dropped

- B10.1 [follow, session-follow, session-watch, run-watch]. AURA sends a `heartbeat` on every stream every 15s, the first one at once. A stream that sends nothing for 45s, three heartbeats missed, is treated as dropped and reopened as B9 says.
- B10.2 [follow, session-follow, session-watch, run-watch]. A heartbeat is never passed on to the program.
- B10.3 [follow, session-follow, session-watch, run-watch]. A message of a kind newer than the client reads as one with no item, since the client drops a field it does not know. It is skipped as a heartbeat is, so an older client keeps reading a newer AURA, and like a heartbeat it keeps the stream from going silent.

Carried by: `events::RunEvents::poll_next`, `session::SessionEvents::poll_next`, `watch::SessionWatch::poll_next`, `watch::RunWatch::poll_next`.

## B11. Closing, gaps, and falling behind

- B11.1 [follow, session-follow, session-watch, run-watch]. `stream_closing` means AURA is closing the stream on purpose (shutting down, or its store is unavailable). The SDK reopens it after `resume_after`, as B9 says.
- B11.2. `gap` means AURA no longer holds some events. The SDK passes it on as `RunEvent::Gap` and goes on reading.
- B11.3 [follow, session-follow, run-watch]. On a stream with an event type filter, sequence numbers skip the events left out. That is not a gap. Only `gap` means missed events: the SDK never reads one from a jump in an event's number, and the reader's position moves to each event it reads.
- B11.4. On the run watch, `resync` means the reader fell behind and events of any run were skipped. The SDK passes it on as `RunActivity::Missed` with AURA's count.
- B11.5 [follow, session-follow, run-watch]. A follow or the run watch reads every event, only the events of some types (`include`), or every event but those of some types (`skip`). It sends them as `include_types` or `skip_types`. The last of `include` and `skip` called is the stream's filter, so it never sends both, which AURA refuses. Every open of the stream sends the same filter, a reopen included. The types are `EventType`s, checked as B4.9 says. Whether AURA knows a type is AURA's to say (B11.7).
- B11.6 [follow, session-follow]. The SDK leaves nothing out itself: it passes on every event AURA sends. AURA sends a run's ending, `gap`, `stream_closing` and heartbeats whatever the filter, so a filtered follow still reads the run's ending, learns that it missed events, and reopens where AURA says.
- B11.7 [follow, session-follow]. AURA refuses a filter that names a type it does not know with `INVALID_ARGUMENT`. That ends the stream as `RunStreamError::Refused` or `SessionStreamError::Refused`, as B9.3 and B20.8 say, since a reopen would send the same filter.

Carried by: `events::RunEvents::poll_next`, `session::SessionEvents::poll_next`, `watch::SessionWatch::poll_next`, `watch::RunWatch::poll_next`, `client::FollowRun::include`, `client::FollowRun::skip`, `session::FollowSession::include`, `session::FollowSession::skip`, `watch::WatchRuns::include`, `watch::WatchRuns::skip`, `events::EventTypeFilter::include_types`, `events::EventTypeFilter::skip_types`.

## B12. Reading an event

- B12.1 [follow, run-watch]. `text_delta` is a piece of the answer, and `reasoning` a piece of an agent's reasoning, each with the agent that sent it. Under orchestration the coordinator and each worker send their own, interleaved: keep them apart by agent.
- B12.2 [follow, run-watch]. `tool_start` and `tool_complete` are a tool call starting and finishing.
- B12.3 [follow, run-watch]. `finished`, `cancelled`, `failed` and `parked` are the run's ending, each read as `RunEvent::Ended`. A `parked` ending carries the run's checkpoint.
- B12.4 [follow, run-watch]. Another kind this contract knows stays whole as `RunEvent::Other`, with its type name and the contract's message.
- B12.5 [follow, run-watch]. A kind newer than the client arrives in the `unknown` arm, with its type name and JSON. It is kept as `RunEvent::Unknown`, whatever text its type name is, even empty, and is never an error.
- B12.6 [follow, run-watch]. An event with no kind set at all, in the envelope or inside an agent or lifecycle event, is an unexpected response: an error, not `Unknown`.
- B12.7 [follow, run-watch]. A cancel cause or a tool outcome word newer than the client is kept as its `Unknown` case with AURA's word, for a log.
- B12.8 [follow, run-watch]. What AURA sends is read loosely, apart from what a program sends. A cancel reason on `Ending::Cancelled` is `Option<String>`, for a log: any client may have written it, blank included. A failure's message is for a log too.
- B12.9 [follow, run-watch]. An `Other` event's type name is an `EventType`, since every kind this contract knows has a valid name.
- B12.10 [follow, run-watch]. A tool call past the agent's tool limit for one run is a `tool_complete` whose outcome is `failure`, with an error that names the limit. The run goes on to its ending.

Carried by: `events::RunEvent::from_session_event`, `events::RunEvents::poll_next`, `watch::RunWatch::poll_next`, `webhook::parse`.

## B13. `completed` is not success

- B13.1. A run's whole answer is the `content` of its `completed` event, but a cancelled run sends an empty `completed` before `cancelled`. So a reply reads on past `completed` to the ending, and the ending says which `Reply` it is.
- B13.2. `finished` is `Reply::Answered`, with the `completed` content.
- B13.3. `cancelled` is `Reply::Cancelled`, with the cause, the reason, and as `partial` the text of every `text_delta` read before the ending, joined in order.
- B13.4. `failed` is `Reply::Failed`, with AURA's message.
- B13.5. `parked` is `Reply::Parked`, with as `partial` the text read before the ending, as for `cancelled`. The run has not answered yet, and can be resumed.
- B13.6. A reply reads the run from its start, whatever position or event types the read was given.
- B13.7. A gap that took the ending is `ReplyError::LostEvents`, and so is a gap that took `completed` from a finished or cancelled run, whose reply is its text. A failed or parked reply does not read `completed`.

Carried by: `client::FollowRun::reply`.

## B14. The session watch starts from the full set

- B14.1. AURA sends a `sessions` snapshot first: every session it holds, with each session's newest run. Then each change. A change before the snapshot of its stream, or between a `resync` and the snapshot after it, is an unexpected response.
- B14.2. Every item the watch yields is the whole set of sessions, never only the change. The first item is the snapshot.
- B14.3. After a `resync` AURA sends a new snapshot, and the watch starts over from it. After a reopen it does the same (B9).
- B14.4. A watch that stops for good gives `SessionWatchError`.
- B14.5. A change holds the session's row as AURA reads it after the event, and the run the event belongs to. A change with no run leaves the session's labels as they were. A change with no row is of a session with no run, which the set does not hold, so the session leaves the set. The run's labels become the session's only when it is the row's newest run (B17.3). A change for an older run of a session the set does not hold leaves the set as it is, since the newest run's change follows it.

Carried by: `watch::SessionWatch::poll_next`.

## B15. Cancelling a run

- B15.1. A cancel carries a reason in words for people.
- B15.2. AURA answers with the run's summary and what the cancel did: `CancelOutcome::Stopping` when the cancel stopped the run, `CancelOutcome::AlreadyEnded` when it had ended before. The SDK reads that from the response's `outcome`, never from the run's status.
- B15.3. AURA answers `STOPPING` only once the run's facts read stopping or an ending, so its summary is stopping or ended. An ended one is taken as it is, since a run can end between the cancel and the read. A summary that is preparing or running is an unexpected response.
- B15.4. `ALREADY_ENDED` with a summary that has not ended is an unexpected response, as is an `outcome` of zero.
- B15.5. No such run (`not_found`) is `CancelError::RunNotFound`. A stop AURA has not recorded yet (`service_unavailable`) is `CancelError::Unavailable`, and a later cancel may land. Anything else AURA failed at is `CancelError::Internal`.

Carried by: `client::Aura::cancel_run`, `run::CancelOutcome::from_proto`.

## B16. Rebuilding a conversation

A run's reply extends the conversation that asked it:

- B16.1. `Reply::Answered` adds the prompt as a user message and the answer as the assistant's.
- B16.2. `Reply::Cancelled` adds the prompt, and as the assistant's message the partial text marked as cancelled, the way the AURA CLI marks it (`cancelled_answer` in `crates/aura-cli/src/api/run_reply.rs`). The partial text is trimmed. When nothing is left, the message is `[Cancelled before any answer]`. Otherwise it is the text, a blank line, then `[Cancelled before the answer was finished]`.
- B16.3. `Reply::Failed` adds the prompt alone.
- B16.4. `Reply::Parked` adds the prompt alone, since the run has not answered yet.
- B16.5. Until AURA keeps a conversation itself, the SDK rebuilds one from the session's runs, oldest first. Each run's prompt is its `started` event's `prompt`, by the author B30.5 gives it, and its reply is read as B13 says, then recorded as above.
- B16.6. A session with no runs is `ReadError::SessionNotFound`.
- B16.7. A gap that took a run's prompt or reply is `ReadError::LostEvents`.
- B16.8. AURA's refusal of the listing of the session's runs is `ReadError::ListingRefused`, with the name of its code; a listing that never reached AURA, or that lists a run with no id, is `ReadError::Transport`.
- B16.9. A read of a run's events that fails is `ReadError::Stream`, with the stream's error.

Carried by: `start::Conversation::record`, `client::Aura::history`.

## B17. Reading summaries

- B17.1. A run summary or a session row that does not hold what the contract says it holds (an empty id, a status of zero) is an unexpected response, not a guess. A run in a session watch's snapshot or change is read the same way as a run summary.
- B17.2. A run's labels are its `metadata`, read by the same rules as B5.
- B17.3. A session's labels are its newest run's.
- B17.4. A session's state gives its `SessionActivity`:

| `SessionState` | `SessionActivity` |
|---|---|
| `preparing` | `Active(RunView::Preparing)` |
| `running` | `Active(RunView::Running)`, not waiting on approval |
| `blocked` | `Active(RunView::Running)`, waiting on approval |
| `stopping` | `Active(RunView::Stopping)` |
| `done` | `Ended` |
| `parked` | `Parked` |

- B17.5. AURA marks a run blocked only while it is running, so only `RunView::Running` carries the approval flag.
- B17.6. `idle` and a state of zero are unexpected responses: AURA never sends either.
- B17.7. A `session_id` AURA sends outside the form B4 gives (`cs_` or `cl_`, then 32 lowercase hex digits) is an unexpected response, since AURA makes no other form. A server change that adds a form changes the contract and the SDK together.

Carried by: `run::RunSummary::from_proto`, `run::CancelOutcome::from_proto`, `watch::SessionWatch::poll_next`.

## B18. How an ending reads

- B18.1. An ending prints in a few words: `finished`, `cancelled` with its cause and reason, `failed` with AURA's message, or `parked`. The reason and the message are text for a log, so the printed ending is too.

Carried by: `events::Ending::fmt`.

## B19. Secrets never print

- B19.1. A bearer token prints as `<redacted>`.
- B19.2. An extra header prints its name only, and an MCP server's headers their names only.
- B19.3. A URL prints its scheme, host, port and path, never its userinfo or its query, either of which may hold a key. The SDK still sends the whole URL.
- B19.4. An error keeps none of the words of whatever answered the call, since an echo of a secret the call sent can take any form. A refusal is told by its kind and, for `Internal` and `ListingRefused`, the name of its code.
- B19.5. The words of an unexpected response never repeat text AURA sent.
- B19.6. A claim token prints as `<redacted>`: it has no `Display`, and its `Debug` prints none of it.

Carried by: `claim::ClaimToken::fmt`, `client::BearerToken::fmt`, `client::ExtraHeader::fmt`, `mcp::SecretHeaders::fmt`, `url::RedactedUrl::fmt`, `client::BaseUrl::fmt`, `mcp::McpServerUrl::fmt`, `webhook::WebhookUrl::fmt`, `client::start_refusal`, `error::TransportError::unexpected_response`, `watch::session_id`, `events::kept_type`, `run::labels_from_metadata`.

## B20. Claiming a session

A session's claim is held with a token, and every client that presents one token is one claimant: the claim lasts while any of them follows the session claiming it, and any of them can start runs on it. What the SDK does with a token:

- B20.1. A claim token is a UUID in its hyphenated form, 8-4-4-4-12 hex digits in either case, of any version, as AURA reads one. Anything else is refused (`ClaimTokenError`).
- B20.2. A session follow reads a session's events, across its runs, from its start or after a position (B8). Each item is an event read as rule B12 says, with the run it belongs to, or with none for an event of the session alone, such as an observer attaching. A gap is passed on as `RunEvent::Gap` with no run, and the follow goes on reading.
- B20.3. A follow that claims sends `claim` and a token in `x-aura-claim-token`: the one the program gave, else the one the client keeps for the session, else none, and AURA makes one. A follow that does not claim sends no token, since AURA refuses a token without `claim`. `presence` is sent as the program asked.
- B20.4. AURA answers a granted claim with its token in the `x-aura-claim-token` response header. The follow reads it when the stream's first message arrives, since over Connect a refusal also comes after the response headers. The follow gives the token to the program (`SessionEvents::claim_token`), and the client keeps it for the session, in every clone of the client. A claiming follow whose first message comes without a token there is an unexpected response.
- B20.5. A claiming follow that reopens (B9) sends the token its claim was granted with, so it rejoins its own claim instead of being refused as another claimant.
- B20.6. A start sends a token in `x-aura-claim-token`, so it can run on a session whose claim the token holds: the one the program gave the start, else the one the client keeps for the session the start names. The client finds a start's session only when the start names it by its id (`cs_`), since AURA hashes any other name.
- B20.7. A session's stream has no ending, so one AURA ends without `stream_closing` has dropped, and is reopened as B9.1 says.
- B20.8. A refusal is read by its code alone, as B9.3 says: `NOT_FOUND` is `SessionStreamError::SessionNotFound`, `FAILED_PRECONDITION` is `SessionClaimed` (another token holds the claim), `INVALID_ARGUMENT` is `Refused`, `UNAVAILABLE` and a call that never reached AURA are tried again, and any other code is `Internal`.

Carried by: `claim::ClaimToken::from_str`, `claim::token_from_answer`, `client::Aura::start_run`, `start::StartRun::into_request`, `session::SessionEvents::poll_next`.

## B21. Starting a run and reading its reply in one call

- B21.1. `Aura::start_and_reply` starts the run as B7 says, then reads its reply from the run's start as B13 says. Every way that can end is one `ReplyOutcome`, never an error beside it.
- B21.2. A run that ends is `ReplyOutcome::Replied`, with the run AURA accepted or found by its key and its `Reply`: answered, cancelled, failed or parked.
- B21.3. A start AURA refuses is `ReplyOutcome::Refused`, with the `StartRefusal` of the same case as the `StartError` B7.6 gives. No run is read.
- B21.4. A start whose answer from AURA never came back after the tries B28.3 gives, or could not be read, is `ReplyOutcome::StartUnanswered`, with the error for a log. The run may have started, and no run is read.
- B21.5. A run that started but whose reply cannot be read is `ReplyOutcome::ReplyUnread`, with the run and the `ReplyError`, so a program can read the run again or cancel it.

Carried by: `client::Aura::start_and_reply`, `error::StartError::into_refusal`.

## B22. A long run or AURA unreachable

- B22.1. While a program waits on a run's reply, AURA counts as reached each time the run's stream sends a message: a heartbeat, an event, a gap, or a message of a kind newer than the client. AURA sends a heartbeat every 15s (B10.1), so a run that takes long, sending nothing else, keeps the wait going.
- B22.2. Once AURA has not been reached for the client's unreachable limit, the wait ends with `ReplyError::Unreachable`. The time counts from when the read began or AURA was last reached, through silence, a dropped stream, and every reopen that fails or never answers.
- B22.3. The limit is 60s unless the program sets another. A silent stream is dropped at 45s (B10.1), so 60s leaves time for its reopens.
- B22.4. A reopened stream counts as reached once it sends a message, which AURA does at once (B10.1), so the time starts again.
- B22.5. A stream AURA closes (B11.1) less than 45s after it opened was not served: what it sent does not count as reached. So AURA that answers every reopen with a closing, as it does while its store is unavailable, is unreachable once the limit passes.
- B22.6. `Aura::start_and_reply` gives the error as `ReplyOutcome::ReplyUnread`, with the run. `Aura::history` waits on each run's reply the same way, and gives `ReadError::Unreachable`.
- B22.7. Only a reply's wait has the limit. A run's events read with `FollowRun::events` reopen until a refusal ends them, as B9 says.

Carried by: `client::AuraBuilder::unreachable_limit`, `client::read_whole_run`, `events::RunEvents::poll_next`.

## B23. Capping a history

- B23.1. A history built from a list of messages holds them in the list's order.
- B23.2. A turn is a user message and the assistant messages after it, up to the next user message. Assistant messages before a history's first user message are a turn of their own.
- B23.3. A history capped at N turns keeps its newest N turns, each whole, and drops the older ones. A history with that many turns or fewer is kept as it is, and a cap of 0 keeps no message.
- B23.4. The messages kept stay in their order. So a capped history starts with a user message unless it is kept whole.

Carried by: `start::History::from_iter`, `start::History::newest_turns`.

## B24. Finding a program's runs again after it restarts

- B24.1. `SessionId::from_name` gives the id AURA makes from a session name, so a program that names its sessions finds them again without keeping their ids. ASCII letters are lower-cased first, and every other character is kept as it is. Then `cs_` and 32 hex digits is the id as it is, 32 hex digits alone get `cs_`, and a hyphenated UUID gives `cs_` and its 32 hex digits.
- B24.2. Any other name is hashed: the id is `cs_` and the 32 hex digits of a version 5 UUID of the lower-cased name's UTF-8 bytes, under the namespace `8832e28e-2d5c-4439-928d-43075c0a00b2`. A braced or `urn:uuid:` UUID is hashed too, and nothing is trimmed.
- B24.3. No name gives a lane's id: a name that is `cl_` and 32 hex digits is hashed like any other text.
- B24.4. `Aura::runs_with_labels` lists every run whose labels hold every pair the program gives, as AURA lists them (B5.10): one `ListRuns` with the pairs in `metadata` as the header carries them (B5.1), then one more for each `next_cursor`.
- B24.5. A listing with no labels is `ListRunsError::NoLabels`, and nothing is sent, since it would list every program's runs.
- B24.6. AURA keeps no record of a reply: a run's labels are fixed at its start, and nothing a program writes later lands on the run. So every listed run is handed back, those the program has already answered included, and the program leaves those out by its own record. The check is the program's own, so it can fail, and the program decides what a failure means.
- B24.7. Runs still going are listed too, since a program restarted mid-run owes their replies once they end. `FollowRun::reply` waits for the ending.
- B24.8. Runs come oldest first, by when they started, then by id.
- B24.9. AURA's refusal of the listing is `ListRunsError::Refused`, with the name of its code. A listing that never reached AURA, or that lists a run that does not read as a run summary (B17), is `ListRunsError::Transport`.

Carried by: `ids::SessionId::from_name`, `recovery::Aura::runs_with_labels`.

## B26. Listing runs by agent

- B26.1. `Aura::runs` lists the runs a `RunListing` selects: one `ListRuns`, then one more for each `next_cursor`, and it hands back the runs of every page. A listing that names no agent selects every run AURA holds.
- B26.2. A listing that names an agent sends the agent's name in `agent`: its alias, or its name when it has none, as a run summary's `agent` gives it (B17). AURA lists only that agent's runs.
- B26.3. A name no loaded agent has is refused with `agent_not_found` (B7.7), which is `RunListingError::UnknownAgent`, read by the word whatever the code.
- B26.4. Runs come oldest first, by when they started, then by id.
- B26.5. Any other refusal is `RunListingError::Refused`, with the name of its code and none of AURA's words (B19.4). A listing that never reached AURA, or that lists a run that does not read as a run summary (B17), is `RunListingError::Transport`.

Carried by: `listing::RunListing::agent`, `listing::Aura::runs`.

## B25. Reaching AURA over TLS

- B25.1. An `https` URL is reached over TLS on every protocol. The client offers HTTP/2 and HTTP/1.1 by ALPN and talks the one the server picks. gRPC needs HTTP/2. Over a server that picks HTTP/1.1 a gRPC call loses the status AURA ends it with, so a start fails as `StartError::Internal`, though a run's events still arrive.
- B25.2. AURA's certificate is checked against the platform's root store: the certificates the operating system trusts, or only the ones the environment names in their place, as the platform's TLS library allows (in Rust, the PEM file `SSL_CERT_FILE` names and the directories `SSL_CERT_DIR` names). A certificate the store does not trust fails the call as one that never reached AURA.
- B25.3. The store is read when a client of an `https` URL is built. A store that holds no certificate the client can use is `ClientBuildError::Tls`, so the client is not built rather than failing on every call.
- B25.4. A call that fails TLS keeps only the name of the failure's kind, such as `invalid certificate: not valid for name`, and nothing from AURA's certificate, whose names AURA chose (B19.4).

Carried by: `client::AuraBuilder::build`, `tls::client_config_with_platform_roots`, `error::TransportError::from`, `tls::tls_failure_kind`.

## B27. Queueing a start on a busy session

- B27.1. A start sends `when_busy` as the program set it with `StartRun::when_busy`: `START_WHEN_BUSY_QUEUE` for `WhenBusy::Queue` and `START_WHEN_BUSY_REFUSE` for `WhenBusy::Refuse`. A start that sets neither sends no `when_busy`, which AURA reads as refuse, and a refused start is `StartError::SessionBusy` (B7.6).
- B27.2. A run AURA queued reads `queued` (`RunStatus::Queued`), which is not an ending, until the runs ahead of it have ended, oldest first. It then starts as any run does.
- B27.3. A queued run's events hold `queued` after `accepted`, read as `RunEvent::Queued`, then its own events from `started` on once its turn comes. A run cancelled while it waits ends `cancelled` with no `started`.
- B27.4. AURA refuses a queue it cannot take, such as one on a chat's lane, as `invalid_request_error`, which is `StartError::InvalidRequest`. The SDK never starts on a lane (B4.4).
- B27.5. A queued run's reply reads the run from its start to its ending as any reply does (B13), so it waits through the queue. `queued` adds nothing to the reply.

Carried by: `start::StartRun::when_busy`, `start::StartRun::into_request`, `run::RunSummary::from_proto`, `events::RunEvent::from_session_event`.

## B28. A start safe to send again

A start whose answer was lost can be sent again without starting its run twice:

- B28.1. Every start carries an `idempotency-key` header: the key the program gave the start (`StartRun::idempotency_key`), else one the SDK makes for that start alone, a random version 4 UUID in its hyphenated form.
- B28.2. A key is 1 to 255 visible ASCII characters, with no spaces, as AURA reads one. Anything else is refused (`IdempotencyKeyError`). A program cannot add `idempotency-key` as an extra header (B3.4).
- B28.3. A start AURA did not answer, because the call never reached AURA or its connection failed before the answer came, is sent again with the same request and the same key: three tries in all, the second 500ms after the first fails and the third 1s after the second. When the third fails too, the start is `StartError::Transport` with its error. A refusal, and an answer that cannot be read, are never sent again.
- B28.4. AURA answers a start whose key it holds a run for with that run's summary as it reads now, and `found_by_key`. With a key the program gave, the SDK hands that back as `StartOutcome::FoundByKey`. With a key the SDK made, only this start's own tries carried it, so the run is the one an earlier try started, and the SDK hands it back as `StartOutcome::Started`.
- B28.5. AURA finds a run by its key for as long as it keeps the run's summary, which a restart of AURA ends. A start sent with the key after that starts a new run.

Carried by: `idempotency::IdempotencyKey::from_str`, `start::StartRun::idempotency_key`, `start::StartRun::into_request`, `client::Aura::start_run`.

## B29. Instructions for one run

- B29.1. A start may give its run instructions of its own (`StartRun::instructions`). They go in the request's `instructions`, as the program wrote them. AURA adds them after the agent's own system prompt for that run, and to every worker's preamble under orchestration.
- B29.2. Instructions are not blank, and are at most 32 KiB (32768 bytes) of UTF-8, as AURA reads them. Anything else is refused (`InstructionsError`): `Blank`, or `TooLong` with the length in bytes.
- B29.3. A run's `accepted` event holds the instructions its start gave, in `instructions`. The SDK keeps an `accepted` whole, as `RunEvent::Other` (B12.4), so a program reads them there.

Carried by: `start::Instructions::try_from`, `start::StartRun::instructions`, `start::StartRun::into_request`.

## B30. Who wrote a message

A program that relays a conversation of several people names who wrote each user message, as OpenAI's `name` does, and picks the name itself. AURA puts the name before the message's text, as `<name>: <text>`, where it builds the model's messages. What the SDK does with it:

- B30.1. A user's message may name its author (`Message::user_with_author`), and so may the prompt (`Conversation::with_prompt_author`). An assistant's message has no author: AURA refuses a name on any message but a user's, so the SDK gives no way to send one.
- B30.2. An author is 1 to 64 characters, not all white space, with no control character and no line break, U+2028 and U+2029 included, as AURA reads one. Anything else is refused (`MessageAuthorError`), in this order: `Blank`, `TooLong` with the length in characters, or `ControlCharacter`.
- B30.3. Each message's author goes in its `ChatMessage.name`, the prompt's on the last message. A message with no author sends no `name`.
- B30.4. A recorded reply keeps the prompt's author on the prompt's message (B16.1 to B16.4). A capped history counts a user's message as the start of a turn whoever wrote it (B23.2).
- B30.5. A rebuilt conversation gives each run's prompt the author its `accepted` event names in `prompt_author`, and none when it names none. An author there that B30.2 refuses is an unexpected response.
- B30.6. A run's `accepted` event holds the prompt's author in `prompt_author`, and each history message that names its author as `{"author": <name>, "message": <the message>}`, from contract version 3. The SDK keeps an `accepted` whole (B12.4).

Carried by: `start::MessageAuthor::try_from`, `start::Message::user_with_author`, `start::Conversation::with_prompt_author`, `start::Conversation::record`, `start::StartRun::into_request`, `client::Aura::history`.

## B31. MCP servers for one run

- B31.1. A start may name MCP servers for its run alone (`StartRun::mcp_server`), each with a name, a URL, secret headers, and the tools the run may call, every tool the server lists when it names none. AURA connects them for that run and closes them when it ends. It dials one only when its URL matches the agent's `mcp_server_allowlist`, and refuses any other, or a server named like one of the agent's own, as `invalid_request_error`, which is `StartError::InvalidRequest`, starting and dialling nothing.
- B31.2. Each server goes in the request's `mcp_servers`, its headers' values whole (B7.4), and nowhere else: never in a log, an error or a print (B19.2).
- B31.3. A start names at most 8 servers, as AURA reads it. A ninth is refused (`McpServersError::TooMany`).
- B31.4. A server's name is at most 64 characters, beside B4.6 (`McpServerNameError::TooLong`, with the length).
- B31.5. A server's URL holds no user or password, as AURA reads it: credentials go in its headers. One that does is refused (`McpServerUrlError::Credentials`).
- B31.6. A run's `accepted` event holds each of its start's servers, in `mcp_servers`: the name, the URL and the tools, never the headers. The SDK keeps an `accepted` whole (B12.4).

Carried by: `mcp::McpServerName::try_from`, `mcp::McpServerUrl::from_str`, `mcp::McpServers::insert`, `start::StartRun::mcp_server`, `start::StartRun::into_request`.

## B32. Client tools

A program may offer a run tools it runs itself, as OpenAI's function tools are offered. AURA hands the model their names and schemas, and a run whose model calls one ends with the call, for the program to run and hand back to a next run, which asks the same prompt. AURA takes a start whose messages end with tool results only when it offers client tools, and refuses one that offers none as `invalid_request_error`. What the SDK does with them:

- B32.1. A start offers client tools with `StartRun::client_tools`, each a name, a description and the JSON Schema object of its arguments (`ClientTool`), in the order they were added. They go in the request's `client_tools`, an empty schema as `{}`.
- B32.2. A start offers no name twice, as AURA reads it. A tool whose name was already added is refused (`ClientToolsError::DuplicateName`, with the name), and the tools stay as they were.
- B32.3. AURA refuses client tools offered to an agent whose config does not set `[agent].enable_client_tools`, or to an orchestrated agent, as `client_tools_not_taken`, which is `StartError::ClientToolsNotTaken`, and `StartRefusal::ClientToolsNotTaken` for a start that waits for its reply (B21.3). Nothing is started.
- B32.4. A run's `accepted` event holds each tool its start offered, in `client_tools`: the name, the description and the schema. The SDK keeps an `accepted` whole (B12.4).
- B32.5. A run that calls client tools ends `finished` with no `completed`. Its reply is `Reply::ClientToolCalls`, whatever text the run wrote, with each call its `tool_requested` events make of a tool its `accepted` offered, in order: the call's id, the tool's name, and its arguments as JSON text, which is the `unparsed_arguments` when AURA gives them, else the `arguments` object written as JSON, else `{}`. A `tool_requested` of any other tool is the agent's own. A call with a blank id or tool name is an unexpected response.
- B32.6. A gap read in a finished run that called client tools is `ReplyError::LostEvents`, since it may have taken some of the calls.
- B32.7. A call is given its result with `ClientToolCall::with_result`, and the results go back with `Conversation::with_client_tool_results`, one list for each run that made calls, after the prompt. A list with no results adds nothing. The start sends, after the prompt, for each list in order, an assistant message whose `tool_calls` hold each call's id, tool name and arguments, then one `tool` message for each result, the call's id in `tool_call_id` and the result as its content, sent even when the result is empty, since AURA refuses a `tool` message with no content.
- B32.8. A recorded reply keeps each list of results between the prompt and the answer, as `Message::ClientToolResults`, and a history sent again sends them as B32.7 says. `Reply::ClientToolCalls` adds the prompt and the results so far, and none of its calls, which have no result yet.
- B32.9. A rebuilt conversation (B16.5) leaves out a run whose reply is `Reply::ClientToolCalls`, since the run given their results asks the same prompt and gives the answer. The calls and their results are not rebuilt.

Carried by: `client_tools::ClientTools::insert`, `client_tools::ClientTool::to_message`, `client_tools::ClientToolCall::with_result`, `client_tools::chat_messages`, `start::StartRun::client_tools`, `start::StartRun::into_request`, `start::Conversation::with_client_tool_results`, `start::Conversation::record`, `reply::RunTranscript::into_reply`, `client::Aura::history`.

## B33. Answering an approval

A run of an agent with a `[hitl]` gate may stop before a tool call and wait for a person to allow or deny it. The run's `approval_pending` event names the approval by its decision id, and a program answers it by that id. AURA takes an answer with no claim token. What the SDK does:

- B33.1 [follow, run-watch]. `approval_pending` is read as `RunEvent::ApprovalPending`, with the agent that sent it, the decision id, the tool, the MCP server the tool came from when AURA names one, the call's arguments as a JSON object (`{}` when AURA gives none), and when the approval expires, as AURA wrote it. A blank decision id or tool name is an unexpected response. `approval_requested` and `approval_completed` stay whole, as B12.4 says.
- B33.2. `Aura::answer_approval`, or `Run::answer_approval` on a run the program holds, sends the run's id, the decision id and the answer: `ApprovalAnswer::Allow` as `allow`, and `ApprovalAnswer::Deny` as `deny`, with its reason when it has one.
- B33.3. A decision id and a denial reason are not blank (`IdError` with the kind `DecisionId`, `TextError` with the kind `DenialReason`).
- B33.4. No such run, or no approval with that decision id that the run waits on (`not_found`), is `ApprovalAnswerError::NotFound`. An approval already answered, timed out or another run's is not found too. AURA tells these apart only in words, which the SDK does not keep (B19.4). A request AURA refuses (`invalid_request_error`) is `ApprovalAnswerError::InvalidRequest`, and `service_unavailable` is `ApprovalAnswerError::Unavailable`, after which a later answer may land. Anything else AURA failed at is `ApprovalAnswerError::Internal`, and a call that never reached AURA is `ApprovalAnswerError::Transport`.

Carried by: `events::RunEvent::from_session_event`, `events::approval_arguments`, `ids::DecisionId::try_from`, `run::DenialReason::try_from`, `run::ApprovalAnswer::into_request`, `run::Run::answer_approval`, `client::Aura::answer_approval`, `client::approval_answer_refusal`.

## B34. AURA keeps the conversation

A start may send its prompt alone and have AURA read the run's history from the session's journal, so a program that runs every turn of a conversation on one session keeps no history of its own. A program that sends its own history keeps `Conversation` and its cap (B16, B23). What the SDK does:

- B34.1. `StartRun::history_from_session` sends the conversation's prompt as the request's one message, its author in `name` as B30.3 says, and `history` as `HISTORY_SOURCE_SESSION`. A start that does not call it sends no `history`, which AURA reads as `HISTORY_SOURCE_SUPPLIED`: the messages are the whole conversation (B7.1).
- B34.2. AURA takes one user message and nothing else from a start whose history comes from the session, and refuses anything else as `invalid_request_error`. So the SDK refuses, and sends nothing for, a conversation with messages before its prompt (`HistoryFromSessionError::EarlierMessages`), then one with client tool results (`HistoryFromSessionError::ClientToolResults`).
- B34.3. When the run starts, AURA builds its history from the session's runs that have ended, oldest first: a run whose start supplied its history replaces the conversation with that history, and each run adds its prompt, by its author, and its answer. A session with no ended runs gives an empty history, so a program may start every turn this way, the first one included.
- B34.4. A run's `accepted` event names where its history comes from in `history_source`: `HISTORY_SOURCE_SESSION`, with an empty `history`, for a start from the session, and nothing for one that supplied its history. The SDK keeps an `accepted` whole (B12.4).

Carried by: `start::StartRun::history_from_session`, `start::StartRun::into_request`.

## B35. A session's observers start over

A process that stops without warning journals no `observer_detached` for the observers it held, so after a restart a session's journal still shows them attached. The process that opens the session next journals `observers_reset` first. What it means for a reader of a session's events:

- B35.1. AURA writes `observers_reset` the first time a process opens a session whose journal already holds events, as the first event it writes there, before the attach or the run that opened it. It belongs to no run, so a run's follow and the run watch never carry it, and the session watch applies it as any change with no run (B14.5). It is new in contract version 4: AURA sends it to an older client as `unknown` (B3.1).
- B35.2. A session follow passes it on in its place among the session's events, with no run, kept whole as `RunEvent::Other` (B12.4, B20.2).
- B35.3. No observer attached before a reset is attached after it, and none of them gets an `observer_detached`. A program that counts a session's observers or names its claimant from the session's events starts over at the last reset. The SDK keeps no such count.
- B35.4. A reset changes nothing the client keeps: a claiming follow that reads one keeps the token its claim was granted with, and a reopen sends it (B20.5).

Carried by: `events::RunEvent::from_session_event`, `session::SessionEvents::poll_next`.

## B36. One tool definition, offered either way

A program defines a tool once and offers it to a run either way AURA takes tools: as a client tool, whose calls the program answers itself (B32), or on an MCP server the program hosts, which AURA connects for the run (B31). The tool needs values of the run that calls it, such as whom the run acts for, and reads them the same way either way. What the SDK does:

- B36.1. A tool (`Tool`) is a name, a description, the JSON Schema object of its arguments, and a call that takes the run's values and the call's arguments as JSON and gives JSON, or the plain words of a failure (`ToolFailure`) for the model to read.
- B36.2. A toolbox (`Toolbox`) holds tools in the order they were added, and no name twice. A tool whose name it holds already is refused (`ToolboxError::DuplicateName`, with the name), and the toolbox stays as it was.
- B36.3. Offered as client tools, a start offers each of the toolbox's tools as B32.1 says (`Toolbox::client_tools`), in place of any client tools it offered. The program answers a run's calls with `Toolbox::answer`, in the order the run made them: each call's output is its result, written as JSON text.
- B36.4. A call that gives no output is answered with words that name the tool and never repeat the call's arguments or a header's value. A tool the toolbox does not hold is ``no tool named `<tool>` ``. Arguments that are not JSON are ``the arguments of `<tool>` are wrong: <the JSON reader's error> ``, which only a client tool's call can have, since MCP carries arguments as a JSON object. A hosted call whose headers do not carry the run's values is `` `<tool>` was not called: <which header is missing or unreadable> ``, and the tool is not called. A tool that fails is `` `<tool>` failed: <the failure's words> ``.
- B36.5. On a hosted server the words of B36.4 are the call's MCP tool error, never a protocol error, and AURA puts `Tool returned an error: ` before them where the model reads them. As client tools, the SDK puts the same words before them in the result, so the model reads a failed call alike whichever way the tool was offered.
- B36.6. The run's values are the program's own type, which writes them as headers and reads them back from a call's headers (`ToolContext`). Reading them back names the header that is missing or unreadable (`ToolContextError`), never its value. A tool that needs no values takes `()`, which writes no headers and reads from any.
- B36.7. Behind the `hosted-tools` feature, a host (`ToolHost`) serves a toolbox as an MCP server over streamable HTTP at `/mcp`, on a listener the program gives, with the URL AURA reaches that path at, which the program gives too. It lists the toolbox's tools with their names, descriptions and schemas, and calls one with the run's values read from the call's headers (B36.6).
- B36.8. A host serves with the bearer token the program gives it (`HostToken`): a secret the program keeps, which is visible ASCII with no space and not empty, else refused (`HostTokenError::Empty`, `HostTokenError::NotVisibleAscii`), or a random one, the 32 hex digits of a version 4 UUID (`HostToken::random`). A request without `Authorization: Bearer <token>`, or with another token, is answered 401 before its body is read. The token is compared in time that does not depend on where the two first differ.
- B36.9. A run's entry for the hosted server (`ToolHost::mcp_server`) is an MCP server for that run alone (B31), under a name the program gives: the host's URL, the bearer token in `Authorization`, the run's values as headers, and the toolbox's tool names as the tools the run may call. A value header named `authorization` gives way to the bearer. AURA keeps the entry's headers in memory for the run and never journals them (B31.6), so a run still going when the program restarts keeps sending its values and the token of the host that went. It keeps calling its tools when the program serves its host again with the token it kept, and its calls are refused with 401 when the host serves with another (B36.8).
- B36.10. `ToolsVia` names how a start offers a toolbox: as client tools, or on a host under a server name. Offering it gives the start the client tools (B36.3) or the run's entry (B36.9), which a start may refuse as B4.7 and B31.3 say (`ToolOfferError`).
- B36.11. A host stops when the program drops it. An idle connection to it closes at once, and a request that reaches it after the drop gets 503 and is not run. A tool call still running ends at once with a tool error, `` `<tool>` was stopped: the tools' host stopped before the call finished ``, and its work is dropped. The host then waits at most 5s for the answers to the requests it took, the stopped calls' errors among them, so their callers read them, and ends its open MCP sessions. A request still open then gets 503, and an answer still being sent ends with an error, which closes its connection.
- B36.12. Neither the host's token nor the run's values print: a host prints its URL as B19.3 says, a host token prints as `<redacted>`, and a run's entry prints its headers' names only (B19.2). The SDK logs neither.
- B36.13. On a host, a start offers every tool the host serves (`ToolHost::every_tool`) or only some of them by name (`ToolHost::only_tools`), either way as `ToolsVia::HostedServer`. An offer of every tool gives the run the entry of B36.9, whose tools are each tool of the host's toolbox.
- B36.14. An offer of some of the host's tools gives the run the entry of B36.9 with exactly the named tools as the tools the run may call. The names are a `ToolNames`, which holds at least one, so no offer names no tool. The host still lists and calls every tool it serves, and AURA lets the run call only the named ones (B31.1).
- B36.15. A name the host does not serve refuses the offer when the program makes it (`HostedToolsError::NotServed`), naming the first such name as the names sort by their text, so nothing is offered and nothing is sent.
- B36.16. The rounds of B38 take an offer of some of a host's tools as they take any `ToolsVia`, and the first round's start names those tools alone. A run on the hosted server ends its rounds in one (B38.7). Any later round's start makes the same offer, as B38.2 says.

Carried by: `tools::Tool::new`, `tools::Toolbox::insert`, `tools::Toolbox::client_tools`, `tools::Toolbox::answer`, `tools::FailedCall::words`, `tools::ToolContext::to_headers`, `tools::ToolContext::from_headers`, `tools::ToolsVia::offer_to`, `tools::host::ToolHost::every_tool`, `tools::host::ToolHost::only_tools`, `tools::host::HostedTools::mcp_server`, `tools::host::HostedTools::fmt`, `tools::host::HostToken::random`, `tools::host::HostToken::try_from`, `tools::host::ToolHost::serve`, `tools::host::ToolHost::mcp_server`, `tools::host::refuse_without_token`, `tools::host::answer_while_host_serves`, `tools::host::BodyOfAnswerBeingSent::poll_frame`, `tools::host::ToolboxServer::list_tools`, `tools::host::ToolboxServer::call_tool`, `tools::host::ToolHost::fmt`, `tools::host::HostToken::fmt`.

## B37. Retrying a keyed start

A start whose answer does not come may still have started its run. Sent again with the same key, it gets that run back (B28.4), so a start with a key can be tried until AURA answers it. What the SDK does:

- B37.1. `Aura::start_run_with_retries` takes the start, an idempotency key and a policy (`StartRetryPolicy`). Every try sends the start with that key in `idempotency-key`, in place of any key the start was given. A start with no key has no call that retries it.
- B37.2. Each try is one call, without the tries of B28.3. A try that fails before AURA answers, as B28.3 says, or that AURA has not answered by the policy's deadline per try, is tried again.
- B37.3. AURA's answer ends the tries. A run AURA found by the key is `StartOutcome::FoundByKey`, as B28.4 says, so a try sent after one that started the run gets that run back. AURA's refusal is the `StartError` B7.6 gives, after that one try, and an answer that cannot be read is `StartError::Transport`, as B28.3 says.
- B37.4. Between tries the call waits: the policy's first wait after the first try, then twice the wait before, up to its longest wait. No try begins once the wait before it would end at or past the policy's window, counted from when the first try began. The call then ends with `StartError::Unanswered` and how many tries it made, since AURA may or may not hold a run for the key.
- B37.5. The default policy gives each try 30s, waits 2s, 4s, 8s and then 15s between tries, and begins no try once the wait before it would end 60s or more after the first try began.
- B37.6. A policy with a deadline per try of zero is refused (`StartRetryPolicyError::ZeroDeadline`), and so is one whose first wait is zero (`StartRetryPolicyError::ZeroFirstWait`), since every wait would then double to zero and the tries would go on with no pause for the whole window, and one whose longest wait is shorter than its first (`StartRetryPolicyError::LongestWaitShorterThanFirst`). A window of zero makes one try.

Carried by: `idempotency::StartRetryPolicy::new`, `idempotency::StartRetryPolicy::default`, `client::Aura::start_run_with_retries`, `tries::Tries::new`, `tries::Tries::DEFAULT`, `tries::Tries::until_answered`.

## B38. Answering in rounds

A run that calls the program's own tools ends with the calls (B32.5), and the next run, given their results, asks the same prompt. The SDK runs those rounds for the program, offering a toolbox (B36) on every round's start. What the SDK does:

- B38.1. `Aura::answer_in_rounds` takes the first round's start, a toolbox offered as `ToolsVia` says with the run's values, and the most runs, at least 1. `AnswerInRounds::retry_policy` gives it a `StartRetryPolicy` (B37). `AnswerInRounds::reply` takes a function the SDK hands each round's run to before it reads the run's reply (`RunOfRound`): the run, the round's number counted from the first round's (B38.13), and whether the round's start started the run (`StartOutcome::Started`) or AURA found it by the round's key (`StartOutcome::FoundByKey`, B28.4).
- B38.2. Each round's start is the first round's, with every setting it was given, its toolbox offered as B36.10 says, and after the prompt the results of each earlier round's calls, one list for each round, oldest first, sent as B32.7 says.
- B38.3. Round 1 sends the key the first start was given (B28.1), and each round n after it sends `<key>:<n>`, so a start sent again for a round finds that round's run. A round whose key would be longer than 255 characters (B28.2) is sent without the program's key, and so is every round of a first start given none: the SDK makes each such start a key of its own (B28.1).
- B38.4. A round sent with the program's key goes through `Aura::start_run_with_retries` when a policy is given (B37), and through `Aura::start_run` with its key when none is. A round sent without the program's key goes through `Aura::start_run`, once, whatever the policy: its tries are those of B28.3.
- B38.5. A reply that calls client tools (`Reply::ClientToolCalls`) while runs are left is answered with `Toolbox::answer` (B36.3), and the next round's start carries the results.
- B38.6. Any other reply ends the rounds. A calling reply ends them too in the round that spends the most runs, and in a round whose start's history comes from the session (B34), since such a start sends no results.
- B38.7. On the hosted server a run calls the toolbox's tools over MCP and goes on, so it does not end with the calls, and its rounds end in one.
- B38.8. Once a reply ends the rounds, the SDK gives back the last round's run id, its reply and the last round's number (`LastReply`), with the results the program gave each earlier round's calls, one list for each round, oldest first, so the program can record the conversation (B32.8).
- B38.9. A start AURA refuses, or never answers, ends the rounds with `RoundsError::Start`, the round's number and the `StartError` (B7.6, B28.3, B37.4). Later rounds are not started.
- B38.10. A start that refuses the toolbox's offer (B36.10) ends the rounds with `RoundsError::Offer`, the round's number and the `ToolOfferError`, before anything is sent for that round.
- B38.11. A reply that cannot be read ends the rounds with `RoundsError::Reply`, the round's number, the run's id and the `ReplyError` (B13, B32.6).
- B38.12. An error from the program's function ends the rounds with `RoundsError::Program`, the round's number, the run's id and the program's error, before the run's reply is read. The run goes on.
- B38.13. `AnswerInRounds::first_round` starts the rounds at the given round, at least 1, for a conversation whose earlier rounds ran before, as in a program that restarted between two of them. The first start is that round's: a round past 1 sends `<key>:<round>`, as B38.3 says, and the rounds are numbered from it, in `RunOfRound` and in `LastReply`. Without it the rounds start at round 1. The results of the rounds before it are the program's to put in the first start's conversation.
- B38.14. The most runs are the highest round's number, wherever the rounds start, so rounds started at round n make at most the most runs less n plus 1 runs, and a calling reply ends them in the round whose number is the most runs.
- B38.15. A first round past the most runs ends the rounds with `RoundsError::FirstRoundPastMostRuns`, the first round and the most runs, before anything is offered or sent.

Carried by: `rounds::Aura::answer_in_rounds`, `rounds::AnswerInRounds::retry_policy`, `rounds::AnswerInRounds::first_round`, `rounds::AnswerInRounds::reply`, `rounds::key_of_round`.

## B39. The newest run of each group after a restart

A restarted program finds its runs by their labels (B24). Its runs often come in groups, such as the rounds that answer one message (B38), and what it owes is each group's newest run. What the SDK does:

- B39.1. `RunGroups::new` takes the labels every run of the program carries and the label keys that name a group, in order. No labels is `RunGroupsError::NoLabels`, no key is `RunGroupsError::NoGroupKeys`, and a key given twice is `RunGroupsError::DuplicateGroupKey`. Nothing is sent.
- B39.2. `Aura::newest_run_of_each_group` lists the runs with those labels as B24.4 says, oldest first as B24.8 says, and puts two runs in one group when they hold the same value for each group key.
- B39.3. A run that lacks a group key is in no group. It is handed back in `NewestRuns::runs_without_group`, oldest first, and never counted in a group, so the program decides what such a run means.
- B39.4. Each group gives its newest run, the last of its runs in the listing's order (`NewestRunOfGroup::run`), and the group keys with the group's value of each, in the order of the keys (`NewestRunOfGroup::group`).
- B39.5. A group's round is how many of its runs AURA listed, counted from 1 (`NewestRunOfGroup::round`). AURA sends no client a run's idempotency key, so the count is the only source of a round. A run AURA's run store no longer holds is not listed, so it is not counted, and a group whose older runs AURA dropped reads as an earlier round than it is.
- B39.6. Groups come in the order of their first runs in the listing.
- B39.7. `RunGroups::started_since` keeps only the groups whose first run started at or after the given time, read from that run's summary (`started_at_unix_ms`, `RunSummary::started_at`). A group whose first run started before it is left out whole, its later runs too, so a round is never counted from part of a group. A run in no group is kept when it started at or after the time. Without it, every group and every run in no group is kept.
- B39.8. A listing that never reaches AURA, or that AURA has not answered by the policy's deadline per try (`ListingRetryPolicy`), is tried again from its first page, with the waits and the window B37.4 gives a start. When no try is answered, the call ends with `NewestRunsError::Unanswered` and how many tries it made. `RunGroups::retry_policy` gives the policy.
- B39.9. The default policy is a start's (B37.5): 30s for each try, waits of 2s, 4s, 8s and then 15s, and no try begun once the wait before it would end 60s or more after the first try began. AURA restarted beside the program may take that long to answer.
- B39.10. A policy is refused as B37.6 says, with `ListingRetryPolicyError`.
- B39.11. AURA's refusal ends the call after that try: `NewestRunsError::Refused`, with the name of its code and none of AURA's words (B19.4). A listing that lists a run that does not read as a run summary (B17) is `NewestRunsError::Transport`, and is not tried again.

Carried by: `recovery::RunGroups::new`, `recovery::RunGroups::started_since`, `recovery::RunGroups::retry_policy`, `recovery::ListingRetryPolicy::new`, `recovery::ListingRetryPolicy::default`, `recovery::Aura::newest_run_of_each_group`, `recovery::newest_of_each_group`, `tries::Tries::until_answered`.

## B40. Watching the runtime

AURA tells an operator what no session's journal records: a journal store that keeps refusing an event a session owes its journal, and a start refused before its run was admitted. `GET /aura/runtime` streams them, and the contract's `WatchRuntime` serves the same. The watch replays nothing and reads no store, so it goes on while the store fails. What the SDK does:

- B40.1. `Aura::watch_runtime` takes a filter (`RuntimeEventFilter`): every type, only some types (`Only`), or every type but some (`AllBut`), each a set of at least one `RuntimeEventType` (`RuntimeEventTypes`). It sends the types as `include_types` or `skip_types`, never both, and every open of the watch sends the same filter, a reopen included.
- B40.2. `session_journal_stalled` reads as `RuntimeEvent::SessionJournalStalled`: the session, the run when AURA names one, the id and the type of the event the store refused, the try's number among that event's tries, and the class of the store's refusal (`StoreRefusalClass`). The event lands on the session's stream with that id once the store takes it. The SDK keeps no count of stalls.
- B40.3. `start_refused` reads as `RuntimeEvent::StartRefused` (`RefusedStart`): where the start came in (`StartIngress`), the session and the agent the start named when AURA names them, why AURA refused it (`RefusedStartReason`), and the HTTP status it was answered with, as an `http::StatusCode`. A start on the contract, as this SDK makes one, comes in as `StartIngress::RuntimeService`, with the status `POST /aura/runs` answers the same refusal with.
- B40.4. A refusal class, an ingress or a reason newer than the client is kept as its `Unknown` case with AURA's word, for a log. It is never an error.
- B40.5. A refused start's agent is the name the start gave, and on a chat completion the model it named, so any client may have written it. AURA sending it blank reads as no agent.
- B40.6. A session id not in the form AURA gives one (B4.3), a blank run id or event id (B4.2), an event type that is not an `EventType` (B4.9), and a status outside 100 to 999 are an unexpected response. It ends the watch with `RuntimeWatchError::Transport`.
- B40.7. A runtime event kind newer than the client arrives in the `unknown` arm, with its type name and its JSON as `GET /aura/runtime` sends it. It is kept as `RuntimeEvent::Unknown`, whatever text its type name is, and is never an error. A runtime event with no kind set is an unexpected response, as B40.6 says.
- B40.8. A heartbeat is never passed on to the program, and neither is a message of a kind newer than the client, which reads as one with no item (B10.3). Each keeps the stream from going silent.
- B40.9. A stream that sends nothing for 45s, three heartbeats missed, is treated as dropped and reopened as B40.11 says.
- B40.10. `resync` means the reader fell behind and runtime events were skipped. The SDK passes it on as `RuntimeActivity::Missed` with AURA's count.
- B40.11. A stream that drops, that AURA closes with `stream_closing`, or that AURA ends, is opened again after the waits of B9.2. The watch has no position to reopen after. Once AURA has sent anything on it, a heartbeat included, it yields one `Missed { missed_events: None }` before the first item a reopened stream gives, as the run watch does (B9.6). A first open that fails yields no `Missed`.
- B40.12. A refusal is read by its code alone. `INVALID_ARGUMENT` refuses the filter and ends the watch as `RuntimeWatchError::Refused`, since a reopen would send the same filter. `UNAVAILABLE` and a call that never reached AURA are tried again. Any other code ends it as `RuntimeWatchError::Internal`, and the refusal keeps none of AURA's words (B19.4).

Carried by: `client::Aura::watch_runtime`, `watch::runtime::RuntimeEventFilter::request`, `watch::runtime::RuntimeEvent::from_proto`, `watch::runtime::SessionJournalStalled::from_proto`, `watch::runtime::RefusedStart::from_proto`, `watch::runtime::StoreRefusalClass::from_word`, `watch::runtime::StartIngress::from_word`, `watch::runtime::RefusedStartReason::from_word`, `watch::runtime::RuntimeWatch::poll_next`, `watch::runtime::runtime_watch_refusal`, `watch::MissedStretches::give`, `watch::MissedStretches::stream_stopped`.
