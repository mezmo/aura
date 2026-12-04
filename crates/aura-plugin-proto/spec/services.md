# Host services

The plugin calls these services on `host.sock` to report its status, send its
logs and use its stores. The protos describe each field.

## Entry status

The host MUST NOT probe the plugin's health. The plugin reports its own state
through [`HostService.SetStatus`](#hostservicesetstatus).

While any of these causes holds, the host MUST report the entry `degraded`
and name the first cause that holds, in this order:

1. A route or a tool the host left out. This cause never clears.
2. A failed restart of a process that exited. It clears once a later
   restart's [`Configure`](execution.md#pluginserviceconfigure) returns.
3. A background failure. It clears once the host receives a `SetStatus` sent
   after the host began the next
   [`BackgroundService.Run`](execution.md#backgroundservicerun) call, or once
   that run returns `done`.
4. A process that exited. It clears once its restart's `Configure` returns
   (see [Exit and restart](process.md#exit-and-restart)).

When no cause holds, the host MUST report the status the plugin last set, or
`running` once `BackgroundService.Run` returned `done` with no status set
since.

- The host MUST keep a status set while a cause holds, and report it once
  every cause has cleared.
- The host MUST report an entry whose plugin serves `BackgroundService` as
  `starting` until the plugin sets a status or its work returns `done`.
- A status set before [the host's handle](protocol.md#the-hosts-handle)
  arrives applies once the handle arrives, so the plugin need not send it
  again.

### HostService.SetStatus

- Served by: the host, on every host.
- Required: no. The plugin MAY call it at any time, from the process's start,
  before the host's handle arrives too.
- Called: as often as the plugin chooses. It is `IDEMPOTENT`, so a repeat is
  safe.
- Deadline: none beyond one the plugin sets (see
  [Deadlines](protocol.md#deadlines)).
- Retry: the plugin MAY repeat a call that ended with any status but `OK`.
- Fields: [`plugin.proto`](../proto/aura/plugin/v1/plugin.proto).

| Condition | Result | Caller action |
|---|---|---|
| A valid `status` | `OK`. The host records it and reports it when no cause holds. | None |
| Sent before the host's handle arrives | `OK`. The status applies once the handle arrives. | None. The plugin need not send it again. |
| Sent after the host began the next `BackgroundService.Run` following a background failure | `OK`. The background failure clears. | None |
| `REPORTED_STATUS_UNSPECIFIED`, or a value the host does not know | `INVALID_ARGUMENT` | Fix the call |
| Any other status but `OK` | The status may or may not have applied (see [Statuses](protocol.md#statuses)) | Repeat |

## Logging

`LogService.Emit` carries the plugin's lines and spans in order, on one
stream that serves every export call.

- The plugin keeps one stream open for its life. The host MUST end the stream
  when the process exits.
- The plugin MUST name in each record's `call_id` the export call the record
  belongs to.
- The host MUST treat a record whose call id names no call in flight as
  belonging to no call.
- The host MUST treat a span a record names that the stream never opened, or
  has closed, as unnamed.
- The host MUST skip a record with no kind.
- The host MUST NOT fail the stream over a record it cannot place. A record
  past the 16 MiB message limit still ends the stream, and the records behind
  it are lost.
- A span ends when the plugin closes it, when the export call that opened it
  ends, or when its stream ends.

[Log level](protocol.md#log-level) says which levels the host logs, and
[Limits](protocol.md#limits) gives the sizes of a line and a span and the
span counts.

### LogService.Emit

- Served by: the host, on every host.
- Required: the plugin keeps one client stream open for its life.
- Called: once per process, from the process's start. The host answers it
  before the host's handle arrives (see
  [The host's handle](protocol.md#the-hosts-handle)).
- Deadline: none.
- Retry: none. The plugin keeps one stream open for the process's life, and
  the host ends it when the process exits.
- Fields: [`log.proto`](../proto/aura/plugin/v1/log.proto).

| Condition | Result | Caller action |
|---|---|---|
| A record the host can place | Logged with its call's export, session, run and path, inside the span it names, or else its call's span | None |
| `call_id` names no call in flight | Logged outside any call | None |
| The span a record names is unknown or closed | Treated as unnamed | None |
| A record with no kind | Skipped | None |
| A record past the 16 MiB message limit | The stream ends with `OUT_OF_RANGE`, and the records behind it are lost | Keep each record within the limits |
| A span past either span limit | The span records nothing | None |
| The process exits | The host ends the stream | None |

## Stores

`KvService`, `RecordsService` and `BusService` hold the entry's namespace,
which every pod shares. The namespace is the plugin's.

- The host MUST write into the key-value namespace only the claims
  [`InboxService.SubmitOnce`](execution.md#inboxservicesubmitonce) makes at
  keys the plugin names.
- The host MUST keep any state of its own in namespaces of its own.

Every call of these services is a store call.

- [Deadlines](protocol.md#deadlines) bounds a store call's wait for its store.
- [Limits](protocol.md#limits) gives the sizes of keys, values, TTLs, topics
  and payloads. A store call past a limit answers `StoreError.invalid`.
- Before the host's handle arrives, and inside a setup call, a store call
  answers as [The host's handle](protocol.md#the-hosts-handle) says.
- A call that ends with any status but `OK` may or may not have taken effect
  (see [Statuses](protocol.md#statuses)), and [Retries](protocol.md#retries)
  says which calls a plugin may repeat.
- `StoreError`'s cases say whether a repeat can help (see
  [`types.proto`](../proto/aura/plugin/v1/types.proto)).

### Key-value

Every value expires after its `ttl`. The fields are in
[`kv.proto`](../proto/aura/plugin/v1/kv.proto).

#### KvService.Get

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses. It answers once the host's handle
  has arrived.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: `NO_SIDE_EFFECTS`, so a repeat is safe.

| Condition | Result | Caller action |
|---|---|---|
| A value is stored at `key` | `found` | None |
| No value is stored at `key` | `absent` | None |
| `key` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

#### KvService.Put

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: `IDEMPOTENT`, so a repeat is safe.

| Condition | Result | Caller action |
|---|---|---|
| The store takes the value | `done` | None |
| `ttl` unset, zero or outside 1 s to 30 days, `key` or `value` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

#### KvService.PutIfAbsent

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: a repeat is not safe blindly. A repeat after a lost answer sees
  `stored` false, so [Retries](protocol.md#retries) says how a claimant
  repeats.

A `SubmitOnce` claim is the key-value entry at its key, so a claim and a
`PutIfAbsent` on the same key shut each other out (see
[`InboxService.SubmitOnce`](execution.md#inboxservicesubmitonce)).

| Condition | Result | Caller action |
|---|---|---|
| `key` holds no value | `stored` true | None |
| `key` holds a value, a `SubmitOnce` claim or this call's own first attempt whose answer was lost among them | `stored` false | Read the key with `Get` and compare it with the value written |
| `ttl` unset, zero or outside 1 s to 30 days, `key` or `value` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat, as Retry above says |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

### Records

A record is a value that expires, in at most one group. The fields are in
[`records.proto`](../proto/aura/plugin/v1/records.proto).

#### RecordsService.Put

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: not idempotent. A plugin that repeats a `Put` expects `absent` and
  writes a value it can recognize (see [Retries](protocol.md#retries)).

| Condition | Result | Caller action |
|---|---|---|
| The stored record meets `expect`, where unset reads as `any` | `written`, into `group` or none | None |
| The stored record does not meet `expect` | `unmet` | None. A repeat expecting `absent` after a lost answer lands here too. |
| `expect` set with no case, `ttl` unset, zero or outside 1 s to 30 days, `key`, `group` or `value` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat as Retry above says |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

#### RecordsService.Delete

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: `IDEMPOTENT`, so a repeat is safe.

| Condition | Result | Caller action |
|---|---|---|
| A record is stored at `key` | The host removes it and answers `deleted` true | None |
| No record is stored, as a repeat after the first call took effect sees | `deleted` false | None |
| `key` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

#### RecordsService.List

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses, once per page.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: `NO_SIDE_EFFECTS`, so a repeat is safe.

The host MUST return up to `limit` records of `group` in byte order of their
keys, after `after` and excluding it. The host MUST also cap a page by its
values' bytes, keeping its answer within the 16 MiB message limit, so a page
may be short or empty while `next` is set. The
listing ends only when `next` is unset.

| Condition | Result | Caller action |
|---|---|---|
| More records may remain after the page | `page` with `next` set, even when the page is short or empty | Call again with `next` as `after` |
| No records remain | `page` with `next` unset | Stop. The listing has ended. |
| `limit` outside 1 to 100, `group` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| The store fails or misses its bound, or the host's handle has not arrived | `StoreError.unavailable` | Repeat |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

### Bus

The bus is best effort. A subscriber that falls behind loses payloads, gets
them in no promised order, and may get one more than once. The fields are in
[`bus.proto`](../proto/aura/plugin/v1/bus.proto).

#### BusService.Publish

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: as often as the plugin chooses.
- Deadline: the store-call bound (see [Deadlines](protocol.md#deadlines)).
- Retry: a repeat after a lost answer sends the payload again.

The host MUST send the payload to every subscription to `topic` on every pod,
and MUST return once the store has taken it.

| Condition | Result | Caller action |
|---|---|---|
| The store takes the payload | `published` | None |
| The store fails or does not answer in time, or the host's handle has not arrived | `StoreError.unavailable` | Repeat, knowing a repeat after a lost answer sends the payload again |
| `topic` or `payload` past its limit, or the call made inside a setup call | `StoreError.invalid` | Do not repeat |
| A reply with no case | Reads as `StoreError.invalid` | Do not repeat |

#### BusService.Subscribe

- Served by: the host.
- Required: no. The plugin MAY call it at any time.
- Called: the plugin opens it as a server stream. One opened
  inside an export call ends with that call, with `FAILED_PRECONDITION`, its
  normal end. One opened with no call id lasts until the plugin cancels it,
  its process exits or the host stops (see
  [Handles and streams](protocol.md#handles-and-streams)).
- Deadline: none.
- Retry: a plugin that still wants payloads after the stream ends with `OK`
  subscribes again, at the pace
  [Handles and streams](protocol.md#handles-and-streams) gives.

| Condition | Result | Caller action |
|---|---|---|
| The subscription starts | `subscribed`. The stream receives what is published on `topic` from here on. | Read on |
| Payloads are published on `topic` | `payloads` | Handle them |
| The subscribe fails | One `error`, then the stream ends | Act on the error's case |
| An error after `subscribed` | `error`, then the stream ends | Act on the error's case |
| The store ends the subscription | The host MUST subscribe again after a backoff, and the stream goes on | None |
| Payloads waiting past the subscription limits in [Limits](protocol.md#limits) | The host lets the oldest waiting payloads go | None |
| The export call the stream was opened in ends | The stream ends with `FAILED_PRECONDITION` | None |
| The host ends the stream with `OK`, which it MAY do at any time, as when it stops | The stream ends | Subscribe again if payloads are still wanted, paced as Retry above says |
