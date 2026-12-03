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
- Called: once per start of the process, with `Facts` and, once `Start` has
  returned, the state it returned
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
| `configured` without `inbox` | The entry is not an ingress | The host goes on with setup |
| `error` of either case, or no case, on the first process | The entry's start fails | The host never retries it |
| `error` of either case, or no case, on a restarted process | The restart fails | The host stops the process and starts it again after its backoff |
| The call crashes | As an `error` | As an `error` |

### PluginService.Start

- Served by: the plugin
- Required: yes, of every plugin
- Called: once per attempt, on the first process alone, and never on a
  restarted process ([Exit and restart](process.md#exit-and-restart))
- Deadline: what is left of 60 s across its attempts
  ([Deadlines](protocol.md#deadlines))
- Retry: on `transient` alone, as below

The host MUST retry a `transient` error until 60 s from the first attempt
have passed. It waits for the error's `retry_after`, or else for its own
backoff, and never less than 500 ms. A `retry_after` past what is left of
the 60 s fails the start.

| Condition | Result | Caller action |
|---|---|---|
| `started`, which the host accepts | The host takes the instance key and the state | The host hands the state to every later `Configure` as `started` |
| `started` with an instance key outside its rule, or a state past 64 KiB ([Limits](protocol.md#limits)) | The host refuses the `Started` | The host fails the entry's start |
| `transient`, with time left | The start may still succeed | The host retries after `retry_after` or its backoff, never sooner than 500 ms |
| `transient` whose `retry_after` passes what is left of the 60 s | The start fails | None |
| `failed`, no case, or a broken call | The start fails | None |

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

### Followers

A run's events have offsets, from 0 for its first. `RunsService` reads a run
the host delivered to this entry on this pod, by its id, through the run's
follower. It answers `gone` for any other run.

The host MUST keep a delivered run readable through `RunsService.Events` and
`RunsService.Status`, with its outcome, while a `Deliver` call of it or a
read of it goes on. It keeps the run's events only as far as
[Limits](protocol.md#limits) allows.

### Session events

`SessionEvent.json` holds one of the run's events whole, as JSON of the
schema `schema` names. [Session event schemas](compatibility.md#session-event-schemas)
says how schemas grow and how a reader reads what it does not know.

- Schema 1 is the JSON of `aura_events::run::SessionEvent`,
  `{session_id, run_id?, seq, at, payload}`. `at` is milliseconds since the
  Unix epoch, and `payload.kind` is `agent` or `lifecycle`.
- A lifecycle event's kind is `payload.event.type`, such as `started` or
  `cancelled`, beside the event's fields.
- An agent event's kind is `payload.event.payload.type`, such as
  `text_delta` or `approval_pending`. `payload.event.agent` names the agent
  that emitted it.
- [`crates/aura-events/testdata/session_events_schema_1.json`](../../aura-events/testdata/session_events_schema_1.json)
  holds one example of every kind.
- In a single agent's run, the host MUST emit `turn_started` before each
  model call, `tool_requested` to announce each tool call, and
  `tool_complete` to end it. The host MUST build the run's answer by joining
  the text of each turn that streamed any, with one blank line between them.

### RunsService.Events

- Served by: the host
- Required: no. The plugin calls it as it needs.
- Called: by the plugin, as a server stream it opens by run id and
  `offset`, inside an export call or with no call id
  ([Handles and streams](protocol.md#handles-and-streams))
- Deadline: none of the host's. The plugin MAY set one
  ([Deadlines](protocol.md#deadlines)).
- Retry: open a new stream from the last `next`

The host sends a message when events from `offset` on are ready, with
`next`. Once it has sent every event it will, it MUST set `end` on the last
message and end the stream. `end` is unset on every message before the last.

- To read on, the plugin passes the last `next` it received as the next
  call's `offset`.
- Over one stream the plugin lost `next` − `offset` − the events it
  received. Those are events the host no longer kept, or let go of as too
  large for a message. The plugin read the run whole only when it lost none.
- The host MUST NOT end a stream with no `end` right after a message with no
  events.
- The host MUST NOT send a message past 16 MiB. It lets go of an event whose
  message alone would pass that, so a stream never ends with `OUT_OF_RANGE`
  over an event. It sends `end` in a message of its own when the outcome
  would push a batch past the limit.

| Condition | Result | Caller action |
|---|---|---|
| Events from `offset` on are ready | A message with `events` and `next`, and `end` unset | Keep reading |
| The run has ended and every event is sent | The last message carries `end.outcome` | Stop. `outcome.ended_at` starts a `Deliver` call's `after_run_end` |
| The run is another entry's or pod's, ended past its follower, or has an id that does not parse | `end.gone`, final | Stop |
| The host's handle has not arrived ([The host's handle](protocol.md#the-hosts-handle)) | `end.not_ready` | Open a new stream later, paced as [Handles and streams](protocol.md#handles-and-streams) says |
| Any other failure | `end.other`, final | Log it and stop |
| The stream ends with no `end` | The run goes on | Open a new stream from the last `next`, paced as [Handles and streams](protocol.md#handles-and-streams) says |
| The outcome alone passes 16 MiB | `OUT_OF_RANGE`, final | Stop |
| An event is too large for a message | The host lets it go | Count it as lost |
| The export call the stream was opened in ends | `FAILED_PRECONDITION`, the stream's normal end | None |
| The plugin cancels the stream, or it breaks | Events in flight are lost to this stream | Read them again from the last `next` |

### RunsService.Status

- Served by: the host
- Required: no. The plugin calls it as it needs.
- Called: by the plugin, any number of times
- Deadline: the plugin's own, which bounds a `wait`
- Retry: safe to repeat. The RPC is `NO_SIDE_EFFECTS`.

`Status` answers the run's outcome once the run has ended. With `wait` it
first waits for the run to end, bounded by the call's deadline.

| Condition | Result | Caller action |
|---|---|---|
| The run has ended | `state` with `outcome` | None |
| The run goes on, without `wait` | `state` with no `outcome` | None |
| `wait`, and the run ends in time | `state` with `outcome` | None |
| `wait`, and the wait ends early | `state` with no `outcome` | Wait again, paced as [Handles and streams](protocol.md#handles-and-streams) says |
| The run is unknown to this entry on this pod | `gone` | Stop |
| The host's handle has not arrived | `not_ready` | None |
| Any other failure, or no case | `other`, final | Log it |

## Inbox and answerer

The inbox queues an ingress's messages and answers them through
`AnswererService`. A message is a pointer, at most 256 KiB
([Limits](protocol.md#limits)), so a payload goes in `KvService` or
`RecordsService` and the message carries its key.

### InboxService.Reserve

- Served by: the host
- Required: no. An ingress calls it for each message it queues.
- Called: by the plugin, inside an export call
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines))
- Retry: not safe to repeat blindly. A lost answer leaves the place held
  until the export call ends.

`Reserve` takes a place in the line of the session `rest` gives
([Names and sessions](protocol.md#names-and-sessions)). The host gives the
place out as a handle ([Handles and streams](protocol.md#handles-and-streams)).

| Condition | Result | Caller action |
|---|---|---|
| A place is free | `reservation`, with its handle and `behind` | Submit the message, or release the place |
| The server is shutting down | `error.shutting_down` | None |
| The session's line is full | `error.conversation_full` | None |
| The entry set no inbox, the host's handle has not arrived, the call came in a setup call, or the entry holds the most handles it may | `error.unavailable` | Past the handle limit, release a reservation or let a call that holds some return |
| No case | Read as `error.unavailable` | As `unavailable` |
| `rest` passes 1 KiB | `INVALID_ARGUMENT` | None |
| No call id | `error.unavailable` | Reserve only inside an export call |
| A call id that names no export call in flight | `FAILED_PRECONDITION` | None |

### InboxService.Submit

- Served by: the host
- Required: no
- Called: by the plugin, with a reservation it holds
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines))
- Retry: not safe to repeat ([Retries](protocol.md#retries)). A plugin
  cannot tell a submit whose answer was lost from one that never ran.

`Submit` hands the message to the inbox. Success spends the reservation, and
the host lets go of its handle. A later submit on it fails with
`FAILED_PRECONDITION`, and releasing it does nothing. A failure keeps the
place.

| Condition | Result | Caller action |
|---|---|---|
| The message is queued | `submitted`, which spends the reservation | None |
| The message passes 256 KiB | `error.too_large`, which keeps the place | Do not repeat it for this message |
| Any other failure, such as a reservation a `SubmitOnce` holds | `error.failed`, which keeps the place | None |
| No case | Read as `error.failed` | As `failed` |
| A spent, released or stale handle | `FAILED_PRECONDITION` | None |

### InboxService.SubmitOnce

- Served by: the host
- Required: no
- Called: by the plugin, with a reservation it holds
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines)), except
  that the host finishes a claim and submit it has begun
- Retry: safe to repeat under the same `key`

The host MUST submit at most once per `key` across the entry's pods. It
claims `key` in the entry's key-value namespace for `ttl`, and submits only
when no one held it.

- The claim is the key-value entry at `key`, whose value the host mints for
  the reservation. So the claim and a
  [`KvService.PutIfAbsent`](services.md#kvserviceputifabsent) on the same key
  shut each other out.
- The host MUST place the claim at `key` itself, and MUST NOT change where it
  places claims within `aura.plugin.v1`.
- The plugin MUST NOT write the key.
- The host MUST finish the claim and the submit together even when the
  plugin cancels the call or its export call ends. No break between the two
  leaves the key claimed and the message unsent.
- The host MUST NOT delete a claim, since a delete could remove one another
  pod took after this one expired.

| Condition | Result | Caller action |
|---|---|---|
| No one held `key` | `submitted` true, which spends the reservation | None |
| Another reservation holds `key` | `submitted` false, which spends the reservation and leaves the line | None |
| `ttl` unset or zero | `error.store`, which keeps the place | Set a `ttl` within [Limits](protocol.md#limits) |
| The store fails, while the export call goes on | `error.store`, which keeps the place | Repeat under the same `key` |
| The store fails after the export call ended | `error.store`, and the place is gone | None |
| The store took a claim the host gave up waiting on | The claim is the reservation's own | Repeat under the same `key`, which queues the message |
| The place was gone by the time the store answered | The claim holds until its `ttl` | None. A `SubmitOnce` under the key meanwhile sees `submitted` false |
| The message passes 256 KiB | `error.too_large`, which keeps the place | Do not repeat it for this message |
| Any other failure | `error.failed`, which keeps the place | None |
| No case | Read as `error.failed` | As `failed` |

### InboxService.ReleaseReservation

- Served by: the host
- Required: no
- Called: by the plugin, for a place no submit spent
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines))
- Retry: safe to repeat. The RPC is `IDEMPOTENT`.

`ReleaseReservation` gives up a place sooner than its export call's end
([Handles and streams](protocol.md#handles-and-streams)).

| Condition | Result | Caller action |
|---|---|---|
| The host holds the handle | The place is released | None |
| The handle was spent or released, or its call has ended | Nothing happens, and the call returns `OK` | None |

### InboxService.Checkpoint

- Served by: the host
- Required: no
- Called: by the plugin, inside an answerer call
- Deadline: the plugin's own ([Deadlines](protocol.md#deadlines))
- Retry: safe to repeat. The RPC is `IDEMPOTENT`.

`Checkpoint` records the checkpoint of the message the current answerer call
serves, in place of the last. The host MUST keep it in memory on this pod
until the message's last call ends, and MUST hand it to each later call as
`InboxMessage.last_checkpoint`. `Prepare`, `Deliver` and `Dropped` share the
one checkpoint. A call can fail between a side effect and its checkpoint, so
a retried call can repeat the last step.

| Condition | Result | Caller action |
|---|---|---|
| Inside an answerer call, within 64 KiB | `recorded` | None |
| The checkpoint passes 64 KiB | `error.invalid` | Do not repeat it |
| The call came in no answerer call | `not_in_answerer` | None |
| No case | Read as `error.invalid` | As `invalid` |

### Answerer calls

These rules hold for `Prepare`, `Deliver` and `Dropped`. An ingress serves
`AnswererService` and MUST implement all three RPCs.

- A call that ends with any status but `OK`, `UNIMPLEMENTED` or
  `OUT_OF_RANGE` runs once more, as its next attempt. The plugin MUST make
  each call's side effects safe to repeat. A second failure is final.
- An `UNIMPLEMENTED` call is logged and never repeated
  ([Statuses](protocol.md#statuses)).
- The host MUST bring every submitted message that `Prepare` does not skip
  to `Dropped`, or to `Deliver` until one call returns. A delivery of a
  started run that fails twice gets one last call as `failed`.

### AnswererService.Prepare

- Served by: the plugin, as an ingress
- Required: yes
- Called: once per submitted message, and once more after a failure
- Deadline: 60 s ([Deadlines](protocol.md#deadlines))
- Retry: as [Answerer calls](#answerer-calls) says

`InboxMessage.run_id` is minted as the message is submitted, so `Prepare`
records it before the run starts.

| Condition | Result | Caller action |
|---|---|---|
| `run` | The run starts. When `scope_data` is set, the scope begins first | The host delivers the run |
| `skip` | The message reaches neither `Deliver` nor `Dropped` | None |
| No case | The reply breaks the contract's shape | The host calls once more, then delivers the message as `refused` |
| A description past a limit, or a scope that does not begin | The run does not start | The host delivers the message as `refused` |
| The call crashes | A failed attempt | The host calls once more. A second failure is final |
| `UNIMPLEMENTED` | No answer | The host logs it and never repeats it |

### AnswererService.Deliver

- Served by: the plugin, as an ingress
- Required: yes
- Called: once per submitted message that `Prepare` does not skip and that
  does not reach `Dropped`, and again as below
- Deadline: for a started or resumed run, `after_run_end` past the run's
  `RunOutcome.ended_at`. A `refused` delivery has one hour, and a `failed`
  one has 30 s ([Deadlines](protocol.md#deadlines)).
- Retry: as [Answerer calls](#answerer-calls) says

`Deliver` holds the session's turn and the answer slot until it returns. A
started, resumed or failed delivery hands the run `InboxMessage.run_id`
names. A plugin reads `ended_at` from `RunsService.Status` or the last
message of `RunsService.Events`. One that reads neither knows no bound.

| Condition | Result | Caller action |
|---|---|---|
| `started` | The run started | The plugin reads the run and answers the message |
| `resumed` | An earlier attempt failed | The plugin reads from `last_checkpoint` what that attempt recorded, such as the offset it had read to, and skips what it already sent. A checkpoint can lag its side effect, so the last step may repeat |
| `failed` | The resumed delivery failed too, and the host stopped the run | The plugin records that the message went unanswered |
| `refused` | The host did not start the run | None |
| `Delivery` with no case | A broken shape | The plugin MUST refuse it with `INVALID_ARGUMENT` |
| A `started` call crashes | A failed attempt | The host calls once more as `resumed` |
| A `resumed` call crashes | A second failure | The host stops the run and makes one last call as `failed` |

### AnswererService.Dropped

- Served by: the plugin, as an ingress
- Required: yes
- Called: once per message the host lets go before its run, and once more
  after a failure
- Deadline: 30 s ([Deadlines](protocol.md#deadlines))
- Retry: as [Answerer calls](#answerer-calls) says

During shutdown `Dropped` runs only within the grace period
([Shutdown](process.md#shutdown)).

| Condition | Result | Caller action |
|---|---|---|
| `reason` is `shutting_down` | The server's shutdown let the message go | The plugin records it |
| `reason` is `other`, or has no case | Read as `other` | The plugin records it |
| The grace period runs out | No more `Dropped` calls | The host cancels a `Dropped` still running and lets go of a message still waiting for one, with no call |
| The call crashes | A failed attempt | The host calls once more. A second failure is final |

## Background work

### BackgroundService.Run

- Served by: the plugin, when it lists `BackgroundService` in `serves`
- Required: yes, of a plugin that serves `BackgroundService`
- Called: once per process, until the host stops it
- Deadline: none ([Deadlines](protocol.md#deadlines))
- Retry: after a failure, a jittered wait from 1 s doubling to 60 s, which
  the host MAY stretch to honour `retry_after`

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
`/plugins/{name}/{instance key}/{path}`, on the server's plugin listener, or
on its API listener when no plugin listener runs. A plugin that lists
`HttpHandlerService` MUST implement both RPCs.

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
| Routes on an entry whose `Start` set no instance key | The host cannot mount them | The server's startup fails |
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
| The call misses `respond_within`, or its client leaves before it | The call is cancelled at once | None. A store write the call began may land with nothing after it |
| The stream ends without a head, the first part has no case, a second head arrives, the status is 1xx, or the body passes 16 MiB | A broken response | The host answers the client with 500 |
| The stream ends or breaks before `end` | A broken response | The host answers the client with 500 |
| The call goes on after `end` | The work runs for up to `after_head` | The first shutdown phase waits for it |

## Testing

`aura.plugin.testing.v1` keeps a plugin's outbound traffic inside a host's
test. A plugin under test and the host running it are built from one tree,
so the package makes no compatibility promise, and a breaking change takes a
new package name. The host and the plugin MUST NOT list it in their
handshake's `serves`.

### OverridesService.Apply

- Served by: a plugin built for tests
- Required: yes, of a plugin that serves `OverridesService`
- Called: only for an entry whose test hands it overrides, whatever its
  build, on every start of the process, as the setup call after `Name`. So a
  plugin learns it runs in a test only by receiving `Apply`.
- Deadline: 10 s ([Deadlines](protocol.md#deadlines))
- Retry: none

`Apply` comes before the host's handle arrives, as every setup call does.

- Redirects, refusals and traps bind the HTTP client of the plugin's SDK.
  Roots bind its HTTP client and its TLS streams. They bind no traffic
  before `Apply`, and no HTTP stack outside the SDK.
- A redirected request keeps its path, query and headers, `host` among them.
  The plugin MUST refuse a request to an origin no redirect names.
- Requests count toward a trap as the plugin names them, before any
  redirect. A trap counts its requests afresh in each process, so a trap
  that sprang springs again after a restart.
- The plugin MUST answer `refused` to a trap whose `nth` is 0.

| Condition | Result | Caller action |
|---|---|---|
| `applied` | The overrides bind from then on | The host goes on with setup |
| `refused`, or no case | Read as `refused` | The host's test fails the entry's start |
| A trap with `nth` 0 | `refused` | The host's test fails the entry's start |
| `UNIMPLEMENTED` | The plugin was built without its SDK's test support | The host's test fails the entry's start |
