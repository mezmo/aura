# Wire protocol

These rules hold for every call on `host.sock` and `plugin.sock`. Each RPC's
section links here rather than restating them.

## Oneofs

### Case shapes

- A oneof case is a message when it is an error or carries more than one
  value.
- A case whose payload is one message or one value uses that type directly.
- A marker of success or absence is `google.protobuf.Empty`.
- An `other` case is a string, a description for logs.
- A case never changes shape. A case that later needs more becomes a new case.
- A writer, host or plugin, MUST NOT send a new case to a reader whose
  revision does not name it (see [Revisions](compatibility.md#revisions)).

### Reading no case

A proto3 reader reads a case it does not know as no case. Each oneof has a
reading for no case, which never changes within this major version. A
message's own documented reading wins over the rules below.

- A result read with no case is an error. Its RPC's section says which.
- A oneof with an `other` case that marks no stream's last part reads no case
  as `other`. The reader MUST treat `other` as final for the call and MUST log
  it.
- A case that marks a stream's last part, such as
  `RunsServiceEventsResponse.outcome`, comes on no part before it. The RPC's
  section says what a stream that ends without one means.
- The reader MUST skip a stream part with no case. The exception is an
  `HttpHandlerServiceHandleResponse` before the response's head (see
  [`HttpHandlerService.Handle`](execution.md#httphandlerservicehandle)).
- Where a case selects what the reader does, as in `Delivery` and
  `AnswererServicePrepareResponse`, the reader MUST refuse no case as a broken
  shape.
- In a request, the reader MUST refuse a case it does not know in a oneof that
  has no `other` case and is no stream part.
- In a request, the reader MUST refuse an enum value it does not know, unless
  the enum's docs give a reading for one.
- The reader refuses each of these with the RPC's typed refusal where it has
  one, or else with `INVALID_ARGUMENT`. It MUST NOT read such a value as a
  default.
- Where an enum's unspecified value has a documented default, only the unset
  value gets that default.

## Statuses

Results and errors travel in messages. The receiver MUST return `OK` for a
call that runs to its end, whatever its result. Any other status means the
call broke.

| Status | Meaning | Caller action |
|---|---|---|
| `UNAVAILABLE` | The other side is gone or not yet reachable. | A repeat may help, within [Retries](#retries). |
| `DEADLINE_EXCEEDED`, `CANCELLED` | The deadline passed or a side gave up. | The caller's policy decides. A tonic client reports its own deadline as `CANCELLED`. |
| `UNIMPLEMENTED` | The receiver lacks the RPC or its service. | Final. The caller never repeats it. |
| `OUT_OF_RANGE` | A message went past its receiver's limit. | Final. |
| `FAILED_PRECONDITION` | The call's id names no export call in flight, or its stream outlived its export call. | A stream that ends this way with its export call has reached its normal end (see [Streams](#streams)). |
| `INVALID_ARGUMENT` | The call broke the contract's shape. A required field, case or enum value was unset or unknown to the receiver, or a duration or timestamp was invalid. | The rules below apply. |
| Any other, `INTERNAL`, `UNKNOWN` and `RESOURCE_EXHAUSTED` among them | The other side crashed. | Never read as transient. gRPC libraries send `RESOURCE_EXHAUSTED` both for an oversize message and for load shedding, so it reads as a crash that the RPC's own rules may repeat. |

- Each plugin service says which RPCs a plugin that serves it MUST implement.
  For an RPC the plugin must implement, the host MUST NOT repeat a call that
  answers `UNIMPLEMENTED`, MUST NOT treat it as a crash, and MUST log it.
- The plugin MUST read `UNIMPLEMENTED` on a host call as a host bug.
- The host MUST treat an export call as a crash of that call when it ends with
  any status but `OK`, `UNIMPLEMENTED` or `OUT_OF_RANGE`, or when its stream
  breaks.
- The plugin MUST queue an export call it cannot take yet, within the call's
  deadline, and MUST NOT shed it.
- A host call that ends with any status but `OK` may or may not have taken
  effect, whatever its code. gRPC libraries differ on a lost connection, which
  tonic reports as `UNKNOWN` and grpc-go as `UNAVAILABLE`.
- Every message, reason and description text, and every status message, is
  for people and logs. It may change in any release. A reader MUST NOT match on
  it.
- A condition a reader acts on has a case, a reason or a field.

## Call metadata

| Key | On | Value |
|---|---|---|
| `aura-call-id` | every export call | The call's opaque ASCII id |
| `aura-log-level` | every export call | The most verbose level the host logs for the entry as it builds the call (see [Log level](#log-level)) |

- The host MUST send both keys on every export call.
- The host MUST make each `aura-call-id` unique within the entry and MUST NOT
  repeat one, across its own restarts too.
- A reader MUST compare `aura-call-id` for equality alone.
- A host call the plugin makes inside an export call MUST send that call's
  `aura-call-id` back. The id ties the host call to its export call for setup
  calls, call-scoped streams and the log's context.
- A host call without an `aura-call-id` runs outside any export call.
- The host MUST fail a host call with `FAILED_PRECONDITION` when its id names
  no export call in flight.
- `LogService.Emit` carries call ids in its records instead (see
  [`LogService.Emit`](services.md#logserviceemit)).

### Log level

- The host MUST write `aura-log-level` as the number of one of `Level`'s five
  named values in decimal ASCII, such as `9` (see
  [`log.proto`](../proto/aura/plugin/v1/log.proto)).
- The value is the most verbose level the host logs for the entry, or
  `LEVEL_ERROR` when it logs none.
- The plugin MUST ignore an `aura-log-level` value that is not exactly one of
  those five numbers, and keep the level it last took.
- The host MUST log a `LogLine` whose level is unset or unknown at
  `LEVEL_WARN`, and mark it.

## Names and sessions

Each entry runs under a name, `owner.name`, which
[`PluginService.Name`](execution.md#pluginservicename) declares.

- The plugin MUST declare a name of two parts joined by one dot, each part 1
  to 64 of `[a-z0-9-]`.
- Names without a dot belong to the server's own plugins.
- The name begins the entry's route prefix `/plugins/{name}/{instance key}/`,
  its sessions and its runs' trace fields.
- Entries of one build can share a name, such as one on each of two agents.
  Their instance keys tell them apart.

The host gives each entry its instance key, `{entry id}-{agent uuid}`.

- The entry id is the `[[plugins]]` entry's `id`, 1 to 64 of `[a-z0-9_-]`,
  which `Facts.entry_id` carries.
- The agent uuid is the version 5 UUID of the agent's id, `AgentView.id`,
  under the OID namespace ([RFC 9562](https://www.rfc-editor.org/rfc/rfc9562)),
  in lowercase hyphenated form.
- The key is the same on every pod and across restarts, so a plugin can work
  out its route prefix from its facts.

A session is named `{name}:{instance key}:{rest}`. The rest is the plugin's,
and `InboxService.Submit` takes it.

## The host's handle

Most host calls need the host's handle on the server. The handle arrives as
the entry starts.

- The host MUST answer `HostService.Shutdown`, `HostService.SetStatus` and
  `LogService` from the process's start.
- Until the handle arrives, the host MUST answer `InboxService.Submit` with
  `unavailable`, and `RunsService.Events` with `gone`, since the host has
  delivered no run.
- A host call made inside a setup call never has the handle, so waiting cannot
  help it. There the host MUST answer `InboxService.Submit` with
  `unavailable`.

## Durations and timestamps

- A writer MUST send every `google.protobuf.Duration` valid as
  `duration.proto` defines it. Seconds lie within ±315,576,000,000, nanos
  within ±999,999,999, and both share one sign.
- A writer MUST saturate a longer duration at the longest valid one.
- No field takes a negative duration unless its docs say how it reads one.
- No bound is ever a large value, only an explicit case or a documented unset
  field.
- Each field says what unset and zero mean.
- A writer MUST NOT send an invalid `google.protobuf.Timestamp`. A valid one,
  as `timestamp.proto` defines it, lies from 0001-01-01T00:00:00Z to
  9999-12-31T23:59:59.999999999Z, with nanos from 0 to 999,999,999.
- The receiver MUST fail a request holding an invalid duration or timestamp,
  or a negative duration in a field whose docs give it no reading, with
  `INVALID_ARGUMENT`.
- A reader MUST treat an answer holding one as a broken call. A negative
  duration whose field's docs read it, such as `TransientError.retry_after`,
  is no such value.
- The receiver of a request stream part holding one, such as a `RequestHead`,
  MUST fail its call once it can end it. Until then the receiver reads the
  duration as zero.

## JSON

A string this contract calls JSON is UTF-8 JSON text
([RFC 8259](https://www.rfc-editor.org/rfc/rfc8259)) with no duplicate keys.

- JSON the plugin writes MUST keep to I-JSON
  ([RFC 7493](https://www.rfc-editor.org/rfc/rfc7493)), with no number past a
  double's precision.
- JSON the host builds from the operator's config MUST keep to I-JSON too.
- JSON the host relays from a model, in `ToolCall.arguments`, holds integers
  as the model wrote them, up to 64 bits.
- The plugin MUST read such an integer with a parser that keeps 64-bit
  integers when it needs the value exact, and MUST declare an id that may
  pass 2^53 as a string in `ToolSpec.parameters`.

### Config

[`Facts.config_json`](../proto/aura/plugin/v1/plugin.proto) maps the entry's
TOML `settings.config` table to JSON this way.

- A TOML string, boolean, array or table maps to itself.
- An integer within ±(2^53 - 1) maps to a number.
- The host MUST refuse a larger integer, and `inf`, `-inf` and `nan`, as the
  server loads its config, naming the key. The operator writes an id past
  2^53 - 1 as a string.
- A float maps to a number, or to an integer when it has no fraction and its
  size is below 2^53.
- The host MUST refuse a TOML date, time or date-time as the server loads its
  config, naming the key. The operator writes a date or time as a string.

## Limits

The plugin MUST keep to these limits, and the host MUST always allow them.
Each limit says what fails.

| Limit | Value |
|---|---|
| A gRPC message on either socket | 16 MiB |
| A session's `rest` in `Submit` | 1 KiB |
| An inbox message | 256 KiB |
| A route response's body | 16 MiB |
| A run description's scope data | 64 KiB |
| A run description's trace fields | 32, keys up to 64 bytes, values up to 4 KiB |
| A run description's run prompt | 256 KiB |
| A run description's history | 4 MiB |
| A scope's state | 64 KiB |
| A tool's output | 4 MiB |
| A log line, message and fields together | 64 KiB |
| Calls and streams at once on one connection to `host.sock` | 1,024 |

- Both sides MUST accept 16 MiB messages from the process's start, above
  gRPC's 4 MiB default.
- A sender MUST keep to 16 MiB and MUST fail a larger message itself, with the
  call's typed too-large error where it has one.
- Every other limit, with its framing, fits within 16 MiB.
- The host MAY allow more than a limit, and MUST NOT tell a plugin it does.
- A run description past a limit refuses its message (see
  [Run descriptions](execution.md#run-descriptions)).
- A scope state or tool output past its limit fails the call.
- The host MUST cut a longer log line and mark the cut.
- A `rest` past its limit fails the call with `INVALID_ARGUMENT`.
- A call past the streams limit waits for one to end rather than failing,
  long waits included. So the plugin SHOULD bound its waits, or open another
  connection.

## Deadlines

The host MUST set a gRPC deadline on every export call it bounds, and a plugin
reads what is left of its call from it. The host MUST treat a call past its
deadline as a crash. Each bound is a floor the host MUST NOT lower within this
major version, and MAY raise.

| Call | Deadline |
|---|---|
| [`Name`](execution.md#pluginservicename), [`Configure`](execution.md#pluginserviceconfigure), [`Catalog`](execution.md#toolsservicecatalog), [`Routes`](execution.md#httphandlerserviceroutes) | 10 s |
| [`Start`](execution.md#pluginservicestart) | What is left of 60 s, across its attempts |
| [`Prepare`](execution.md#answererserviceprepare) | 60 s |
| [`Deliver`](execution.md#answererservicedeliver) handed a refused message | 1 hour |
| [`BeginRun`](execution.md#toolsservicebeginrun) | 4 s |
| [`CallTool`](execution.md#toolsservicecalltool) | 80 s |

The other export calls carry no deadline. Each takes its bound from elsewhere.

| Call | Bound |
|---|---|
| `Deliver` handed a started run | `after_run_end` past its run's end ([`answerer.proto`](../proto/aura/plugin/v1/answerer.proto)) |
| [`BackgroundService.Run`](execution.md#backgroundservicerun) | Until the host stops it with `stop` |
| [`Handle`](execution.md#httphandlerservicehandle) | `respond_within` and `after_head` in its request head ([`http.proto`](../proto/aura/plugin/v1/http.proto)) |

- The plugin MAY set a deadline on a host call. The host MUST give up the
  call's work once that deadline passes.

## Streams

A server stream a host call opens, such as a run's text, ends by these rules.

- A stream opened inside an export call ends with that call, with
  `FAILED_PRECONDITION`, which is its normal end.
- A stream opened with no call id lasts until its own last part, until the
  plugin cancels it, or until its process exits or the host stops.

A reader that opens a [`RunsService.Events`](execution.md#runsserviceevents)
stream again, after one that ended with no last part and brought no text,
MUST wait first. The wait starts at 100 ms and doubles to at least 5 s.

## Retries

Each export RPC's section says how often the host calls it for one trigger.
That count is a guarantee of the revision that states it (see
[Guarantees in prose](compatibility.md#guarantees-in-prose)).

A `PluginError`'s case is the plugin's judgment of whether a repeat can help
(see [`types.proto`](../proto/aura/plugin/v1/types.proto)). Each RPC that
returns one says what the host does with each case.

A host call whose answer is lost may still have taken effect. A repeat is
safe only where the call's section says so. Any other repeat may take effect
twice, such as an [`InboxService.Submit`](execution.md#inboxservicesubmit)
that queues its message twice.

## Compression

Nothing on either socket is compressed.

- The host and the plugin MUST NOT set `grpc-encoding` to anything but
  `identity`.
- The host and the plugin MUST NOT set a message's compressed flag.
- A receiver MUST treat a compressed message as a broken call, whatever status
  its library answers with.
