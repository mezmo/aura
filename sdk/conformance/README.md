# SDK conformance cases

Each case is one thing a program does with the SDK, what a test server answers, and what the SDK must send and hand back. A port of the SDK runs the same cases. The rules they check are in `crates/aura-sdk/BEHAVIOUR.md`, where each claim a rule makes has an id. Every claim has at least one case, or is in `uncovered.json` with the reason no case can check it. The Rust runner is `crates/aura-sdk/tests/conformance.rs`, and its test `every_claim_has_a_case` holds the cases to that.

Everything here is JSON. Messages of the contract (`crates/aura-runtime-proto/proto/aura/runtime/v1/runtime.proto`) are in proto3 JSON, as the generated code writes it: camelCase names, 64-bit integers as strings, enum values by name, a field left out when it holds its default.

## Files

- `frames/`: what AURA sent in the S77 baseline recording, turned into the contract's messages. Each file is a list of the messages one call answered with, a `FollowRunResponse` for each event of a run's stream, for example. They were made from the recorded transcripts by a script kept with that recording, and every message reads and writes back unchanged through the generated types.
- `cases/`: one case per file, named for the rule it mainly checks.
- `uncovered.json`: each claim no case can check, by its id, with the reason in one sentence. A claim goes there only when a case against a test server cannot check it.

## Claim ids

A claim's id is its rule and its number in the rule, such as `B13.2`. A claim that holds on more than one stream lists them after its id in `BEHAVIOUR.md`, such as `B10.1 [follow, session-watch, run-watch]`. A case names such a claim once for each stream it checks, with `@` and the stream after the id: `B10.1@follow` for a run's events, `B10.1@session-follow` for a session's events, `B10.1@session-watch` for the session watch, `B10.1@run-watch` for the run watch. The bare id `B10.1` is then not a claim a case can name.

## A case

| Field | What it holds |
|---|---|
| `rules` | The `BEHAVIOUR.md` claims the case checks, by id, such as `["B13.2", "B10.1@follow"]`. A case names only claims its expected values check. |
| `calls` | The S78 consumer program and the call it makes, such as `"webhook: Run::reply"`. `all` is the three programs. |
| `source` | `{"recorded": [<transcript>, ...]}` when the server's messages come from the S77 recording, or `"contract"` when they are written from the contract because AURA does not send them yet. |
| `clock` | `"real"` (the default) or `"paused"`: time stands still and moves on only when every task waits, so waits of seconds take none. The runner moves a paused clock on in steps of at most 100ms and, at each step, gives what is in flight on the loopback connection a moment of real time to land, since a socket still being written to looks like a task waiting. |
| `client` | How the program makes its client: `{"builder": {...}}` (the default, an empty builder) or `{"env": {...}}`. Below. |
| `do` | The call, one of the operations below, or a list of them made in order on one client. With a list, `expect.result` is a list too, one result per operation. |
| `server` | What the test server answers, by call name: `StartRun`, `FollowRun`, `FollowSession`, `CancelRun`, `AnswerApproval`, `WatchSessions`, `WatchRuns`, `WatchRuntime`, `ListRuns`. Each is a list, one answer per time the call is made, in order. A call made more often than it has answers is answered with `INTERNAL`, which no case expects. |
| `unanswered_connections` | How many connections the test server closes as it takes them, before reading anything on them, so a call made on one never reaches it. 0 if not given. |
| `tls` | The test server serves `https`, with a certificate signed by a CA the runner makes when the case runs. `root_store` is what the client's root store holds: `"trusted"`, that CA; `"untrusted"`, another CA only; `"empty"`, nothing. The store stands in for the platform's, set the way the platform's TLS library allows (the Rust runner names a PEM file in `SSL_CERT_FILE`). `certificate_name` is the name the certificate is issued for, `127.0.0.1` if not given. `alpn` lists the protocols the server offers by ALPN, `["h2", "http/1.1"]` if not given. Without `tls` the server serves `http`. |
| `expect` | `result`: what the operation hands back, in the forms below. `calls`: every call the SDK made, in order, below. Without `calls` the calls are not checked. |

### The client

The runner starts the test server on a local port and gives the case its URL.

- `{"builder": {"token": "t", "headers": [["x-team", "sre"]], "protocol": "connect", "url": "http://127.0.0.1:1", "unreachable_limit_ms": 20000}}`: `Aura::builder` with the server's URL, or `url` when given (for a server that is not there), with `{server}` in it replaced by the server's host and port (for the server's URL with userinfo or a query added, such as `http://user:pw@{server}/?key=k`), the bearer token if given, each extra header in order, the protocol (`connect`, `grpc` or `grpc_web`; `connect` if not given), and the unreachable limit in milliseconds (`AuraBuilder::unreachable_limit`; the SDK's own if not given). Each field is optional.
- `{"env": {"AURA_TOKEN": "t"}}`: `Aura::from_env` with these variables set, `AURA_URL` set to the server's URL unless the case sets it (`null` leaves it unset), and `AURA_TOKEN` unset unless named. A refusal here is the case's `result`.

### The server's answers

A call with one answer (`StartRun`, `CancelRun`, `AnswerApproval`, `ListRuns`):

- `{"response": <message>}`, or `{"response_from": "<frames file>"}` for the file's first message.
- `{"error": {"code": "failed_precondition", "type": "session_busy"}}`: a refusal with that Connect code and one `aura.runtime.v1.ErrorDetail` whose `type` is the given word. Without `type` the refusal carries no detail. With `message`, the refusal's words are that text.
- `{"drop_connection": true}`: the call is recorded, then the connection it came on is closed with no answer, as when a connection fails after the request was sent.
- `{"hold": true}`: the call is recorded and never answered, as a server that took the call and went quiet.

A streaming call (`FollowRun`, `FollowSession`, `WatchSessions`, `WatchRuns`, `WatchRuntime`): `{"frames": [...], "end": ..., "headers": {...}}`, `{"refuse": {"code": ..., "type": ...}}`, or `{"open": "hold"}`.

- Each item of `frames` is a message to send, `{"from": "<frames file>", "first": i, "last": j}` for the file's messages `i` to `j` counted from 0 (both optional: from the first, to the last), or `{"wait_ms": n}` to send nothing for that long.
- `headers` are the response headers the stream answers with, `{"<name>": "<value>"}`, such as `{"x-aura-claim-token": "<token>"}`. None if not given.
- `end` is `"ok"` (the stream ends cleanly), `"hold"` (it stays open and sends nothing more), or `{"error": {...}}` as above. `"ok"` if not given.
- `{"refuse": {...}}`, with the fields of `error` above, refuses the call before the stream sends anything. Over gRPC the client gets this as the call's own error, a trailers-only answer. Over Connect and gRPC-Web it reaches the client as the stream's first item, the same as `{"frames": [], "end": {"error": {...}}}`, so a case that means to check a refusal at open uses gRPC.
- `{"open": "hold"}`, alone, never answers the call: no response headers, no message and no end, as a server that took the call and went quiet before answering it.

### The calls the SDK made

Each item: `{"call": "FollowRun", "request": <message>}`, with these optional fields:

- `headers`: `{"<name>": <value>}` that the call must carry. A text value means the header comes once with that value, a list means it comes once per item in that order, and `null` means the call must not carry it. A port whose HTTP client merges repeated fields into one comma-joined line, as `fetch` does, compares the lines joined with `, `, since RFC 9110 5.3 makes the two the same field. `{"bind": "<binding>"}` means the header comes once, holding an idempotency key (1 to 255 visible ASCII characters), with the same value as every header bound to that binding in the case and a value no header bound to another binding has, and with `"not": [<text>, ...]`, a value that is none of those texts.
- `http_version`: the HTTP version the call came over, `"HTTP/1.1"` or `"HTTP/2.0"`.
- `at_ms`: on the paused clock, when the call reached the server, counted from the case's start. A call may reach it up to 250ms later, since a busy machine can keep a call in flight over a step or two of the clock, but never earlier.

The `request` is compared whole.

## Operations

| `op` | Fields | What the program does |
|---|---|---|
| `parse` | `type`, `text`, `repeat` | Makes the value from text, or from `text` written `repeat` times when `repeat` is given, and then a value made renders as `"made"`. `type` is one of `RunId`, `SessionId`, `EventId`, `AgentId`, `AgentName`, `SessionName`, `ToolCallId`, `ToolName`, `CheckpointRef`, `McpToolName`, `McpServerName`, `McpServerUrl`, `Prompt`, `Instructions`, `MessageAuthor`, `CancelReason`, `DecisionId`, `DenialReason`, `EventType`, `BearerToken`, `BaseUrl`, `WebhookUrl`, `LabelKey`, `LabelValue`, `ClaimToken`, `IdempotencyKey`; `SessionNameFromSessionId`, which makes a `SessionId` from `text` and then a `SessionName` from it; `SessionIdFromName`, which makes a `SessionName` from `text` and then the `SessionId` AURA makes from it; or `RunTimeout`, with `seconds` in place of `text`. |
| `extra_header` | `name`, `value` | Makes an extra header. |
| `labels` | `pairs`: `[[key, value], ...]` | Makes each key and value, then adds the pairs to one set in order. |
| `mcp_servers` | `servers`: `[{"name", "url", "headers": [[n, v]], "tools": [...]}]` | Makes each server and adds them to one start in order. |
| `client_tools` | `tools`: `[{"name", "description", "parameters"}]` | Makes each client tool and adds them to one set in order, stopping at the first the set refuses. Without `parameters` a tool's schema is `{}`. |
| `start_run` | `start`, below, `hosted` | Starts a run. With `hosted`, `{"toolbox", "url", "token", "server_name", "only"}`, the program first serves `toolbox` (as for `answer_in_rounds`) on a host (`ToolHost::serve`, on a local port no case calls) with that URL and bearer token, and offers the start the host's tools under `server_name` (`ToolsVia::HostedServer`, with no run values): every tool, or only the tools `only` names when given (`ToolHost::every_tool`, `ToolHost::only_tools`). A refusal of the names or of the offer is the result, and nothing is sent. A case with `hosted` runs with the Rust SDK's `hosted-tools` feature. |
| `start_run_with_retries` | `start`, below, `key`, `policy` | Starts a run with that idempotency key, trying it again as the policy says (`Aura::start_run_with_retries`). `policy` is `{"deadline_per_try_ms", "first_wait_ms", "longest_wait_ms", "window_ms"}`, each a number, and the SDK's default policy without it. A policy the SDK refuses is the result, and nothing is sent. |
| `start_and_reply` | `start`, below | Starts a run and waits for its reply in one call. |
| `answer_in_rounds` | `start`, below, `toolbox`, `most_runs`, `policy`, `first_round`, `program_fails_in_round` | Answers the start's conversation in rounds (`Aura::answer_in_rounds`), offering the toolbox as client tools with no run values, up to round `most_runs`, each round sent with the program's key tried as `policy` says when given, as for `start_run_with_retries`, starting at round `first_round` when given (`AnswerInRounds::first_round`). Each tool of `toolbox` is `{"name", "description", "parameters"}`, as for `client_tools`, with `output`, any JSON, that it answers every call with, or `failure`, the words it fails every call with. The program's function keeps each round's run it is handed, and fails in the round `program_fails_in_round` names, when given. With `hosted`, `{"url", "token", "server_name", "only"}`, the toolbox is served on a host and offered on it, as for `start_run`, in place of as client tools. |
| `follow` | `run`, `after` (`{"id", "seq"}`), `include` (type names), `skip` (type names), `filters`, `take` | Reads the run's events, with `.include` and then `.skip` when given, so with both the filter is `skip`'s. `filters`, in place of `include` and `skip`, is a list of filter calls made in its order, each `{"include": [...]}` or `{"skip": [...]}`. Without `take` it reads until the stream ends. |
| `follow_session` | `session`, `after`, `claim` (`true`, or a claim token to claim with), `presence` (`true` or `false`), `include`, `skip`, `filters`, `take` | `follow_session(session)`, with `.after`, `.claim()` or `.claim_with_token`, `.presence()`, and its filter calls as `follow` makes them, then reads its events as `follow` does. |
| `resume` | `run`, `after`, `take` | `Aura::resume` with that point, then reads as `follow` does. |
| `reply` | `run`, `after`, `include` | `follow_run(run)`, with `.after` and `.include` if given, then `.reply()`. |
| `cancel` | `run`, `reason` | Cancels the run. |
| `answer_approval` | `run` or `start`, `decision`, and `allow` (`true`) or `deny` (`{"reason"}`, the reason optional) | Answers the approval with that decision id on the run: allows the call, or denies it with the reason when given. With `run`, `Aura::answer_approval` on that run id. With `start`, below, starts a run and answers on the `Run` the start gave (`Run::answer_approval`); a refused start is the result. Its `ok` value is `"answered"`. |
| `watch_sessions` | `take` | Reads that many items of the session watch. |
| `watch_runs` | `include`, `skip`, `filters`, `take` | `watch_runs()`, with its filter calls as `follow` makes them, then reads that many items of the run watch. |
| `watch_runtime` | `include` or `skip` (runtime event types), `take` | `watch_runtime` with a filter of only those types, all but those, or every type when neither is given, then reads that many items of the runtime watch. |
| `history` | `session` | Rebuilds the session's conversation. |
| `runs_with_labels` | `labels` (`[[k, v]]`) | Lists the runs with those labels. |
| `runs` | `agent` (optional) | Lists the runs, of that agent when given. |
| `newest_run_of_each_group` | `labels` (`[[k, v]]`), `group_keys` (keys), `started_since_unix_ms`, `policy` | Makes `RunGroups` of those labels and group keys, a refusal there being the result with nothing sent, with `RunGroups::started_since` at that time in milliseconds from the Unix epoch when given, and the listing's retry policy when given (`ListingRetryPolicy`, its fields as for `start_run_with_retries`, a policy the SDK refuses being the result), then finds the newest run of each group (`Aura::newest_run_of_each_group`). |
| `record` | `earlier` (messages), `prompt`, `prompt_author`, `client_tool_results`, `reply` | Records a reply on a conversation, its prompt by `prompt_author` when given, with each list of `client_tool_results` after it, as in `start`. Every usage is zero. |
| `build_history` | `messages`, `newest_turns` | Builds a history from the list of messages in one call (`collect` in Rust), then, with `newest_turns`, caps it at that many of its newest turns. |
| `webhook_parse` | `body` | Reads a POST body, given as text: an event as the runtime API's `GET /aura/runs/{id}/events` sends it, not a contract message. |
| `print` | `value` | Prints a value. A value that holds a secret is printed every way it prints (`Display` and `Debug` in Rust): `{"bearer_token": t}`, `{"claim_token": t}`, `{"extra_header": [n, v]}`, `{"base_url": u}`, `{"mcp_server": {"name", "url", "headers"}}`, `{"mcp_server_url": u}`, `{"webhook_url": u}`. An ending, `{"ending": <ending>}` with every usage zero, is printed the way it prints for people (`Display`). |

Messages, in `start`, `record` and `build_history`, are `[{"user": t} | {"user": t, "author": a} | {"assistant": t} | {"client_tool_results": [<result>, ...]}]`: a user's message, one by the given author (`Message::user_with_author`), an assistant's, or one run's client tool calls with their results (`Message::ClientToolResults`). A result is `{"call": {"id", "tool", "arguments"}, "result"}`, the arguments as JSON text.

`start` fields, each optional but `prompt`: `messages` (the earlier conversation), `prompt`, `prompt_author` (who wrote the prompt, `Conversation::with_prompt_author`), `session` (`{"named": n}` or `{"named_for_agent": n}`; a fresh session without it), `agent`, `liveness` (`cancel` or `continue`), `timeout_secs`, `labels` (`[[k, v]]`), `instructions`, `webhooks` (`[{"url", "events": [...]}]`), `mcp_servers` (as for `mcp_servers`), `claim_token` (a token the start sends), `when_busy` (`refuse` or `queue`), `idempotency_key` (a key the start sends), `client_tools` (as for `client_tools`), `client_tool_results` (a list of lists of results, each given to `Conversation::with_client_tool_results` in order), `history_from_session` (`true`: `StartRun::history_from_session`, called once the conversation is made). A start the SDK refuses there sends nothing, and the refusal is the operation's `result`, for `start_and_reply` and `answer_approval` too.

## What the SDK hands back

`result` is `{"ok": <value>}` or `{"error": <error>}`, a `start_run`'s value being its start outcome, except for `follow`, `resume`, `follow_session`, `watch_sessions`, `watch_runs` and `watch_runtime`, whose `result` is `{"items": [<item or {"error": <error>}>, ...], "end": "ended" | "taken"}`: `ended` when the stream ran out, `taken` when `take` items were read. A `follow` or `resume` result also has `resume_point`, the reader's `ResumePoint` after the last item. A `follow_session` result also has `position`, the reader's position after the last item (`null` for none), and `claim_token`, the token its claim was granted with in its hyphenated form (`null` for none). A `start_and_reply` result is its outcome, in the form below, since the call has no error beside it. A refused `client_tools` result also has `tools`, the set's tools as the refusal left them, in the form below. An `answer_in_rounds` result also has `runs`, each round's run as the program's function was handed it, in order.

An error is `{"error": "<type>", "case": "<case>"}`, such as `{"error": "StartError", "case": "SessionBusy"}`. An error type with one case only, such as `SessionIdError`, has its own name as its case. `IdError` and `TextError` add the kind (`"kind": "RunId"`), a refused character adds it (`"char": ","`), a length refused adds it (`"bytes": 32769` or `"chars": 65`), `TimeoutError` adds the seconds, `StartError` `Unanswered` adds how many tries were made (`"tries": 7`), and `RoundsError` adds its round (`"round": 2`), for `Reply` and `Program` the run (`"run"`), and for `FirstRoundPastMostRuns` the most runs (`"most_runs": 2`), and `NewestRunsError` `Unanswered` adds how many tries were made. An error renders everything it carries but text for a log:

- An error that wraps another has it under `cause`, in this same form: `{"error": "ReadError", "case": "Stream", "cause": {"error": "RunStreamError", "case": "Internal"}}`.
- An error that reports a name or key has it as text: `"name"` for `ExtraHeaderError` `Reserved` (the header name in lower case), `McpServersError` `DuplicateName`, `ClientToolsError` `DuplicateName` and `HostedToolsError` `NotServed`, `"key"` for `LabelsError` `DuplicateKey` and `RunGroupsError` `DuplicateGroupKey`.
- Text an error carries for a log, such as `StartError` `Internal`'s, is never rendered or compared.

| Value | Form |
|---|---|
| A value made by `parse` | its text; for `RunTimeout` its seconds; for a URL, a bearer token or a claim token, `"made"`, since how they print is B19's |
| `labels` | the pairs in the set's order, `[[k, v]]` |
| `mcp_servers`, `extra_header` | `"made"` |
| `client_tools` | the set's tools in its order, `[{"name", "description", "parameters"}]` |
| A run summary | `{"id", "session", "agent", "status", "labels": {k: v}, "usage"}`, `status` being the status's wire name, such as `queued` or `preparing` |
| A start outcome | `{"started": <summary>}` or `{"found_by_key": <summary>}` |
| A round's run | `{"round", "outcome": <start outcome>}` |
| What answering in rounds gives back | `{"run", "reply": <reply>, "rounds", "client_tool_results": [[<result>, ...], ...]}`, one list of results for each earlier round, a result as in messages |
| Usage | `{"prompt", "completion", "total"}`, numbers |
| A position | `{"id", "seq"}` |
| A resume point | `{"run", "after": <position> or null}` |
| An ending | `{"finished": {"usage"}}`, `{"cancelled": {"cause", "reason", "usage"}}`, `{"failed": {"message", "usage"}}`, `{"parked": {"checkpoint", "usage"}}` |
| A cancel cause | `"deadline"`, `"external"`, `"unclaimed"`, `"shutdown"`, or `{"unknown": "<word>"}` |
| A run event | `{"text": {"agent", "text"}}`, `{"reasoning": {"agent", "text"}}`, `{"tool_started": {"agent", "call", "tool"}}`, `{"tool_finished": {"agent", "call", "tool", "outcome", "duration_ms"}}`, `{"approval_pending": {"agent", "decision", "tool", "mcp_server" (text or null), "arguments" (an object), "expires_at"}}`, `{"ended": <ending>}`, `"queued"`, `"gap"`, `{"other": {"type", "event": <the SessionEvent message>}}`, `{"unknown": {"type", "json"}}` |
| A tool outcome | `{"succeeded": {"result"}}`, `{"failed": {"error"}}`, `{"unknown": "<word>"}` |
| A reply | `{"answered": {"text", "usage"}}`, `{"cancelled": {"cause", "reason", "partial", "usage"}}`, `{"failed": {"message", "usage"}}`, `{"parked": {"partial", "usage"}}`, `{"client_tool_calls": {"calls": [{"id", "tool", "arguments"}], "usage"}}` |
| A cancel outcome | `{"stopping": <summary>}` or `{"already_ended": <summary>}` |
| A reply outcome | `{"replied": {"run": <summary>, "reply": <reply>}}`, `{"refused": <error>}`, `{"start_unanswered": {"printed": ...}}`, `{"reply_unread": {"run": <summary>, "error": <error>}}`. The summary is the one AURA sent when it accepted the run. `printed` is as for a refusal. |
| A sessions view | every session, by id: `[{"id", "agent", "activity", "labels"}]` |
| A session's activity | `"ended"`, `"parked"`, `{"preparing": {"run"}}`, `{"running": {"run", "waits_on_approval"}}`, `{"stopping": {"run"}}` |
| A session follow item | `{"run": <run id or null>, "event": <run event>}` |
| A run watch item | `{"event": {"run", "session", "event": <run event>}}` or `{"missed": <count or null>}` |
| A runtime watch item | `{"event": <runtime event>}` or `{"missed": <count or null>}` |
| A runtime event | `{"session_journal_stalled": {"session", "run", "event", "event_type", "attempt", "refusal_class"}}`, `{"start_refused": {"ingress", "session", "agent", "reason", "status"}}` or `{"unknown": {"type", "json"}}`. A word the SDK knows is its wire text, and one it does not is `{"unknown": "<word>"}`. `status` is a number, and a value the event does not have is `null`. |
| A history | `[{"user": t} | {"user": t, "author": a} | {"assistant": t} | {"client_tool_results": [<result>, ...]}]`, a result as in messages |
| The runs with the given labels | a list of run summaries, in the order the SDK gives them |
| A run listing | a list of run summaries, in the order the SDK gives them |
| The newest run of each group | `{"groups": [{"group": [[k, v]], "round", "run": <summary>}], "runs_without_group": [<summary>]}`, in the order the SDK gives them |
| A delivery | `{"run", "position", "event": <run event>}` |
| What `print` printed | `{"contains": [...], "lacks": [...]}`: at least one form is printed, and every form printed holds each `contains` text and no `lacks` text |
| How a refusal prints | `"printed"` beside the error's `case`, as for `print`: `{"contains": [...], "lacks": [...]}` over every way the error prints. A case that leaves `printed` out does not check them. |
| The words of a `Transport` error of a run's events, a session's events or a watch | `"printed"`, as for a refusal |
| The words of a start's `Transport` error | `"printed"`, as for a refusal, over every way the error and each error in its source chain print |
