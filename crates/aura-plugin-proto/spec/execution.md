# Setup, runs and exports

This file covers the setup calls, runs, the inbox and answerer, background
work, tools, routes and testing. Each RPC's section names who serves it,
whether it is required, when the host calls it, its deadline and retry rule,
and its outcomes. In each outcome table the caller is the party that makes
the call, which is the host for an export call and the plugin for a host
call.

## Setup calls

The host makes the setup calls one at a time as a process starts, in the
order [Setup order](process.md#setup-order) gives.

### PluginService.Name

- Served by: the plugin
- Required: yes, of every plugin
- Called: first, on every start of the process
- Deadline: 10 s ([Deadlines](protocol.md#deadlines))
- Retry: none within a start. The RPC is `NO_SIDE_EFFECTS`.

The host MUST call `Name` first, before any other export call, on every
start of the process. It fails the entry's start over an invalid name,
version, revision or `serves`. [plugin.proto](../proto/aura/plugin/v1/plugin.proto)
gives each field's form.

| Condition | Result | Caller action |
|---|---|---|
| Name, version, revision and `serves` are valid | The handshake proceeds | The host goes on as [Handshake](process.md#handshake) says |
| The name or version is invalid | The answer is refused | The host fails the entry's start |
| `revision` is 0, or above the host's | The answer is refused | The host fails the entry's start, naming both revisions ([Handshake](process.md#handshake)) |
| `serves` lists a service the host does not know | The answer is refused | The host fails the entry's start ([Serves](process.md#serves)) |
| A restarted process answers other than its first process did | A different build | The host stops the process before `Configure` ([Builds](compatibility.md#builds)) |
| `UNIMPLEMENTED`, or the call crashes, on the first process | No handshake | The host fails the entry's start |
| The call crashes on a restarted process | The restart fails | The host starts the process again after its backoff ([Exit and restart](process.md#exit-and-restart)) |

### PluginService.Configure

- Served by: the plugin
- Required: yes, of every plugin
- Called: once per start of the process, with `Facts`
- Deadline: 10 s ([Deadlines](protocol.md#deadlines))
- Retry: never on the first process. On a restarted process the host stops
  the process and starts it again after its backoff
  ([Exit and restart](process.md#exit-and-restart)).

`Configure` sets the plugin up from the entry's facts. It alone accepts or
refuses the entry's config.

- The host caps the inbox's `slots` at 64. It holds up to 8 × `slots`
  messages in each session's line, and up to 8 × `slots` sessions waiting
  for a slot.
- The host MUST refuse every run of an agent whose runs may raise approvals
  (`AgentView.may_raise_approvals` in
  [plugin.proto](../proto/aura/plugin/v1/plugin.proto)). An ingress MUST
  refuse such an agent in `Configure`.

| Condition | Result | Caller action |
|---|---|---|
| `configured` with `inbox` | The entry is an ingress | The host applies the inbox limits above and goes on with setup |
| `configured` whose `inbox.slots` is 0, on the first process | As an `error` | As an `error` |
| `configured` without `inbox` | The entry is not an ingress | The host goes on with setup |
| `error` of either case, or no case, on the first process | The entry's start fails | The host never retries it |
| `error` of either case, or no case, on a restarted process | The restart fails | The host stops the process and starts it again after its backoff |
| The call crashes | As an `error` | As an `error` |

### PluginService.Start

- Served by: the plugin
- Required: yes, of every plugin
- Called: once per attempt, on every start of the process
  ([Exit and restart](process.md#exit-and-restart))
- Deadline: what is left of 60 s across its attempts
  ([Deadlines](protocol.md#deadlines))
- Retry: on `transient` alone, as below

The host MUST retry a `transient` error until 60 s from the first attempt
have passed. It waits for the error's `retry_after`, or else for its own
backoff, and never less than 500 ms. A `retry_after` past what is left of
the 60 s fails the start.

| Condition | Result | Caller action |
|---|---|---|
| `started` | The process has started | The host goes on with setup |
| `transient`, with time left | The start may still succeed | The host retries after `retry_after` or its backoff, never sooner than 500 ms |
| `transient` whose `retry_after` passes what is left of the 60 s | The start fails | As a failed start |
| `failed`, no case, or a broken call, on the first process | The entry's start fails | None |
| A failed start on a restarted process | The restart fails | The host stops the process and starts it again after its backoff |

## Runs

A plugin starts runs through the inbox, and `AnswererService.Prepare`
describes each.

### Run descriptions

[runs.proto](../proto/aura/plugin/v1/runs.proto) describes each field of
`RunDescription`.

- A field left unset keeps the host's default.
- A description past one of its limits ([Limits](protocol.md#limits))
  refuses its message.
- `trace_fields` keys go under `{name}.`, where `{name}` is the entry's name
  ([Names and sessions](protocol.md#names-and-sessions)).
- `scope_data` needs the plugin to serve `ToolsService`. A scope that does
  not begin refuses the message.
- The server's streaming timeout bounds the run.

### Reading a run

`RunsService.Events` reads a run the host delivered to this entry on this
pod, by its id, from the start of the run's `Deliver` call until that call
returns. It answers `gone` for any other run.

The stream carries the run's answer as `text` parts from the run's start,
then the run's outcome.

- The host MUST send the text so that a stream's `text` parts, joined in
  order, equal `Completed.answer` when the run completes. When the run ends
  any other way, the parts hold the text it streamed before it ended.
- In a single agent's run, each turn's streamed text follows the last
  turn's. A blank line, `\n\n`, comes before the first text of a turn that
  follows a turn that streamed text.
- An orchestrated run streams its answer once the answer is whole.

### RunsService.Events

- Served by: the host
- Required: no. The plugin calls it as it needs.
- Called: by the plugin, as a server stream it opens by run id, inside an
  export call or with no call id ([Streams](protocol.md#streams))
- Deadline: none of the host's. The plugin MAY set one
  ([Deadlines](protocol.md#deadlines)).
- Retry: open a new stream, which reads from the run's start again, paced as
  [Streams](protocol.md#streams) says

The host MUST end the stream only as this table says.

| Condition | Result | Caller action |
|---|---|---|
| The run streams text | `text` parts, in order | Keep reading |
| The run has ended and its text is sent | `outcome`, the stream's last part | Stop. `outcome.ended_at` starts a `Deliver` call's `after_run_end` |
| The run is not one the host delivered to this entry on this pod, or its id does not parse | `gone`, the stream's only part | Stop |
| The run's `Deliver` call returns while a stream opened with no call id is open | `gone`, the stream's last part | Stop |
| The outcome alone passes 16 MiB | `OUT_OF_RANGE`, final | Stop |
| The export call the stream was opened in ends | `FAILED_PRECONDITION`, the stream's normal end | None |
| The plugin cancels the stream, or it breaks | Parts in flight are lost to this stream | Open a new stream, which reads from the run's start |

## Inbox and answerer

The inbox queues an ingress's messages in this pod's memory and answers them
through `AnswererService`. A message is at most 256 KiB
([Limits](protocol.md#limits)), so a plugin keeps a larger payload itself and
the message carries the payload's key. A message lives on the pod that queued
it, and a pod that stops or is lost loses the messages it holds
([Guarantees](../SPEC.md#guarantees)).

### InboxService.Submit

- Served by: the host
- Required: no. An ingress calls it for each message it queues.
- Called: by the plugin, inside an export call or with no call id
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines))
- Retry: not safe to repeat ([Retries](protocol.md#retries)). A plugin
  cannot tell a submit whose answer was lost from one that never ran.

`Submit` takes a place in the line of the session `rest` gives
([Names and sessions](protocol.md#names-and-sessions)) and queues the message
there in one call. The host mints the id the message's run takes as it
queues the message.

| Condition | Result | Caller action |
|---|---|---|
| The message is queued | `submitted` | None |
| The server is shutting down | `error.shutting_down` | Leave the message to another pod |
| The session's line is full | `error.conversation_full` | None |
| The message passes 256 KiB | `error.too_large` | Do not repeat it for this message |
| The entry set no inbox, the host's handle has not arrived, or the call came in a setup call | `error.unavailable` | None |
| No case | Read as `error.unavailable` | As `unavailable` |
| `rest` passes 1 KiB | `INVALID_ARGUMENT` | None |
| A call id that names no export call in flight | `FAILED_PRECONDITION` | None |

### Answerer calls

These rules hold for `Prepare` and `Deliver`. An ingress serves
`AnswererService` and MUST implement both RPCs.

- A `Prepare` call that ends with any status but `OK`, `UNIMPLEMENTED` or
  `OUT_OF_RANGE` runs once more, as its next attempt. The plugin MUST make
  `Prepare`'s side effects safe to repeat. A second failure is final.
- `Deliver` runs once. When it ends with any status but `OK`, the host MUST
  cancel the message's run if it goes on, and MUST log the failure.
- An `UNIMPLEMENTED` call is logged and never repeated
  ([Statuses](protocol.md#statuses)).
- The host MUST bring every submitted message that `Prepare` does not skip
  to one `Deliver` call, unless the host lets the message go before its run,
  such as at shutdown. The host MUST log each message it lets go, and the
  plugin hears nothing of it.

### AnswererService.Prepare

- Served by: the plugin, as an ingress
- Required: yes
- Called: once per submitted message the host does not let go of first, and
  once more after a failure
- Deadline: 60 s ([Deadlines](protocol.md#deadlines))
- Retry: as [Answerer calls](#answerer-calls) says

`InboxMessage.run_id` is minted as the message is submitted, so `Prepare`
records it before the run starts.

| Condition | Result | Caller action |
|---|---|---|
| `run` | The run starts. When `scope_data` is set, the scope begins first | The host delivers the run |
| `skip` | The message never reaches `Deliver` | None |
| No case | The reply breaks the contract's shape | The host calls once more, then delivers the message as `refused` |
| A description past a limit, or a scope that does not begin | The run does not start | The host delivers the message as `refused` |
| The call crashes | A failed attempt | The host calls once more. A second failure is final |
| `UNIMPLEMENTED` | No answer | The host logs it and never repeats it |

### AnswererService.Deliver

- Served by: the plugin, as an ingress
- Required: yes
- Called: once per submitted message that `Prepare` does not skip and that
  the host does not let go of before its run
- Deadline: for a started run, `after_run_end` past the run's
  `RunOutcome.ended_at`. A `refused` delivery has one hour
  ([Deadlines](protocol.md#deadlines)).
- Retry: never ([Answerer calls](#answerer-calls))

`Deliver` holds the session's turn and the answer slot until it returns. A
started delivery hands the run `InboxMessage.run_id` names. A plugin reads
`ended_at` from the last part of `RunsService.Events`. One that does not
read it knows no bound.

| Condition | Result | Caller action |
|---|---|---|
| `started` | The run started | The plugin reads the run and answers the message |
| `refused` | The host did not start the run | None |
| `Delivery` with no case | A broken shape | The plugin MUST refuse it with `INVALID_ARGUMENT` |
| The call crashes | The delivery fails | The host cancels the run if it goes on, logs the failure, and never calls again |

## Background work

### BackgroundService.Run

- Served by: the plugin, when it lists `BackgroundService` in `serves`
- Required: yes, of a plugin that serves `BackgroundService`
- Called: once per process, until the host stops it
- Deadline: none ([Deadlines](protocol.md#deadlines))
- Retry: after a failure, once a backoff has passed, which the host MAY
  stretch to honour `retry_after`

The host's only message is `stop`, which it MUST send before it ends its
side of the stream. `stop` means the server's shutdown has begun.

- On `stop` the plugin MUST stop the work, and MUST answer `done` once the
  work has stopped.
- A stream that ends without `stop`, by a half-close or a cancel, means the
  host gave up the call. It never means shutdown. The plugin MUST stop the
  work, and the host discards its result.
- The plugin MUST make `Run` safe to call again. A plugin with no work MUST
  return `done` at once.

| Condition | Result | Caller action |
|---|---|---|
| A reply read after `stop`, of any case | The work ends as asked | The host logs an `error` reply, and the entry never shows `degraded` for it |
| The stream ends without `stop` | The host gave up the call | The host discards the result |
| `done` read before `stop` | The entry has no more background work on this pod | The host MUST NOT call `Run` again on this pod, across restarts too |
| `error` of either case, read before `stop` | The work failed | The host calls `Run` again after its backoff. The entry shows `degraded` until [Entry status](services.md#entry-status) clears it |
| `UNIMPLEMENTED` or `OUT_OF_RANGE`, read before `stop` | The work cannot run | The host logs it and MUST NOT call `Run` again on this pod. The entry shows `degraded` |
| No case, or a broken call | As an `error` | As an `error` |

## Tools

Each run that gets one of the entry's tools has a scope. The host holds the
scope's state as bytes and passes it to each of the run's calls. A plugin
that lists `ToolsService` MUST implement all three RPCs. The host MUST call
each `ToolsService` RPC at most once per trigger and MUST NOT retry it.

### ToolsService.Catalog

- Served by: the plugin, when it lists `ToolsService` in `serves`
- Required: yes, of a plugin that serves `ToolsService`
- Called: once, after `Configure` on the first process
- Deadline: 10 s ([Deadlines](protocol.md#deadlines))
- Retry: never. The RPC is `NO_SIDE_EFFECTS`.

[tools.proto](../proto/aura/plugin/v1/tools.proto) gives each `ToolSpec`
field's form. Every model provider the host calls accepts the name rule. The
host passes `ToolSpec.parameters` to the model unread, and MUST NOT check a
call's arguments against it.

| Condition | Result | Caller action |
|---|---|---|
| The host accepts a tool | The tool is offered to runs by its `audience` | None |
| `ToolSpec.name` breaks its rule, or `audience` is unspecified | The host refuses the tool | The host leaves it out, and the entry shows `degraded`, naming it |
| The call crashes | No catalog | The host fails the entry's start |

### ToolsService.BeginRun

- Served by: the plugin
- Required: yes, of a plugin that serves `ToolsService`
- Called: once per run that gets one of the entry's tools. A scope a run
  description asks for begins before its run starts.
- Deadline: 4 s ([Deadlines](protocol.md#deadlines))
- Retry: never

| Condition | Result | Caller action |
|---|---|---|
| `begun` | The scope begins with its state and guidance | The host starts the run |
| `error` of either case, or no case | The scope's begin fails | For a scope a run description asked for, the host refuses the message |
| The state passes 64 KiB | The scope's begin fails | As an `error` |
| The call crashes or passes its deadline | The scope's begin fails | As an `error` |

### ToolsService.CallTool

- Served by: the plugin
- Required: yes, of a plugin that serves `ToolsService`
- Called: once per tool call the model makes. One run's calls run in turn,
  each with the state the last left, and other runs' calls run alongside.
- Deadline: 80 s ([Deadlines](protocol.md#deadlines))
- Retry: never. The model may call the tool again.

`ToolCall.arguments` holds integers as the model wrote them
([JSON](protocol.md#json)).

| Condition | Result | Caller action |
|---|---|---|
| `json` | The output reaches the model | The host applies `state` when it is set |
| `error` | The tool's answer, which reaches the model | The host applies `state` as for `json` |
| The call waits over 30 s for its run's earlier calls | The call fails without reaching the plugin | None |
| The call's run stops | The call still runs to its end | The host discards its output |
| The call breaks, answers with no output, or answers with what the host cannot read whole | The call fails | The host keeps the state, and the failure reaches the model |
| The output passes 4 MiB, or the state passes 64 KiB | The call fails ([Limits](protocol.md#limits)) | As a broken call |

## Routes

`HttpHandlerService` serves the plugin's routes. A route's URL is
`/plugins/{name}/{instance key}/{path}`, with the instance key the host gives
the entry ([Names and sessions](protocol.md#names-and-sessions)), on the
server's plugin listener, or on its API listener when no plugin listener
runs. A draining pod answers its routes with 503, so the router sends the
request to another pod ([Guarantees](../SPEC.md#guarantees)). A plugin that
lists `HttpHandlerService` MUST implement both RPCs.

### HttpHandlerService.Routes

- Served by: the plugin, when it lists `HttpHandlerService` in `serves`
- Required: yes, of a plugin that serves `HttpHandlerService`
- Called: once, after `Start`. A restarted process keeps the first
  process's routes ([Exit and restart](process.md#exit-and-restart)).
- Deadline: 10 s ([Deadlines](protocol.md#deadlines))
- Retry: never. The RPC is `NO_SIDE_EFFECTS`.

[http.proto](../proto/aura/plugin/v1/http.proto) gives each `RouteSpec`
field's form.

| Condition | Result | Caller action |
|---|---|---|
| The host accepts a route | The route is mounted | None |
| A path outside its rule, or `METHOD_UNSPECIFIED` | The host refuses the route | The host leaves it out, and the entry shows `degraded`, naming it |
| The call crashes | No routes | The host fails the entry's start |

### HttpHandlerService.Handle

- Served by: the plugin
- Required: yes, of a plugin that serves `HttpHandlerService`
- Called: once per request to one of the routes
- Deadline: no gRPC deadline. The request head carries the call's bounds,
  `respond_within`, out of 10 s, and `after_head`.
- Retry: never

The host sends the request's `head`, then its body as `body` chunks, at most
2 MiB together, then `end`. A request arrives as the client sent it. The host
MUST keep its side of the stream open until the call ends. The plugin MUST
skip a request part with no case.

The plugin MUST send its response's `head`, then the body as `body` chunks,
and finish it with `end`, all within `respond_within`. The host skips a
response part with no case after the head, and answers the client once it
has `end`.

After `end`, the plugin MAY keep its stream open while its call goes on, and
the call ends when the plugin ends its stream. The call may go on for
`after_head`, and the first shutdown phase waits for it.

Because the host may cancel the call at once, a route SHOULD respond before
work that must run to its end. Work that outlasts a response belongs in the
inbox.

| Condition | Result | Caller action |
|---|---|---|
| The plugin sends a head, body chunks and `end` within `respond_within` | The response is whole | The host answers the client |
| The call misses `respond_within`, or its client leaves before it | The call is cancelled at once | None. Work the call began may stop partway |
| The stream ends without a head, the first part has no case, a second head arrives, the status is 1xx, or the body passes 16 MiB | A broken response | The host answers the client with 500 |
| The stream ends or breaks before `end` | A broken response | The host answers the client with 500 |
| The status is 0 or past 999 | A broken response | The host answers the client with 500 |
| The call goes on after `end` | The work runs for up to `after_head` | The first shutdown phase waits for it |

## Testing

This section is informative. It sets no requirement on a host or a plugin.

`aura.plugin.testing.v1` keeps a plugin's outbound traffic inside a host's
test. A plugin under test and the host running it are built from one tree,
so the package makes no compatibility promise, and a breaking change takes a
new package name. Neither side lists it in its handshake's `serves`.

A host's test can hand an entry overrides. The host then calls
`OverridesService.Apply` on every start of the process, right after
`PluginService.Name` and before `PluginService.Configure`, so a plugin learns
it runs in a test only by receiving `Apply`. A plugin built without its SDK's
test support answers `UNIMPLEMENTED`, and the test fails the entry's start,
as it does for a `refused` reply or a reply with no case.

- Redirects, refusals and traps bind the HTTP client of the plugin's SDK.
  Roots bind its HTTP client and its TLS streams. They bind no traffic
  before `Apply`, and no HTTP stack outside the SDK.
- A redirected request keeps its path, query and headers, `host` among them.
  The SDK refuses a request to an origin no redirect names.
- Requests count toward a trap as the plugin names them, before any
  redirect. A trap counts its requests afresh in each process, so a trap
  that sprang springs again after a restart.
- The SDK answers `refused` to a trap whose `nth` is 0.
