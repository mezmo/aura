# Host services

The plugin calls these services on `host.sock` to report its status and send
its logs. The protos describe each field.

## Entry status

The host MUST NOT probe the plugin's health. The plugin reports its own state
through [`HostService.SetStatus`](#hostservicesetstatus).

While any of these causes holds, the host MUST report the entry `degraded`
and name the first cause that holds, in this order:

1. A route or a tool the host left out. This cause never clears.
2. A failed restart of a process that exited. It clears once a later
   restart's [`Start`](execution.md#pluginservicestart) returns `started`.
3. A background failure. It clears once the host receives a `SetStatus` sent
   after the host began the next
   [`BackgroundService.Run`](execution.md#backgroundservicerun) call, or once
   that run returns `done`.
4. A process that exited. It clears once its restart's `Start` returns
   `started` (see [Exit and restart](process.md#exit-and-restart)).

When no cause holds, the host MUST report the status the plugin last set, or
`running` once `BackgroundService.Run` returned `done` with no status set
since.

- The host MUST keep a status set while a cause holds, and report it once
  every cause has cleared.
- The host MUST report an entry whose plugin serves `BackgroundService` as
  `starting` until the plugin sets a status or its work returns `done`.
- The host MUST report an entry whose plugin does not serve
  `BackgroundService` as `running` from the moment the host's handle arrives
  until the plugin sets a status.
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

`LogService.Emit` carries the plugin's lines in order, on one stream that
serves every export call.

- The plugin keeps one stream open for its life. The host MUST end the stream
  when the process exits.
- The plugin MUST name in each record's `call_id` the export call the record
  belongs to.
- The host MUST treat a record whose call id names no call in flight as
  belonging to no call.
- The host MUST skip a record with no kind.
- The host MUST NOT fail the stream over a record it cannot place. A record
  past the 16 MiB message limit still ends the stream, and the records behind
  it are lost.

[Log level](protocol.md#log-level) says which levels the host logs, and
[Limits](protocol.md#limits) gives the size of a line.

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
| A record the host can place | Logged with its call's export, session, run and path, inside its call's span | None |
| `call_id` names no call in flight | Logged outside any call | None |
| A record with no kind | Skipped | None |
| A record past the 16 MiB message limit | The stream ends with `OUT_OF_RANGE`, and the records behind it are lost | Keep each record within the limits |
| The process exits | The host ends the stream | None |
