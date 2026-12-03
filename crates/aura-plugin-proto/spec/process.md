# Process and lifecycle

This file covers how a plugin process starts, meets its host, runs and stops.
The protos under `proto/` define the contract's messages and services, and
their comments describe each item. This spec set holds the rules each side
keeps.

## Packages and files

| Package | Role |
|---|---|
| `aura.plugin.v1` | The contract |
| `aura.plugin.testing.v1` | A host's tests alone (see [Testing](execution.md#testing)) |

`aura.plugin.v1` is one package split by capability into
`aura/plugin/v1/{capability}.proto`. A peer never sees which file holds an
item.

| File | Host serves on `host.sock` | Plugin serves on `plugin.sock` |
|---|---|---|
| `plugin.proto` | `HostService` | `PluginService` |
| `log.proto` | `LogService` | |
| `kv.proto`, `records.proto`, `bus.proto` | `KvService`, `RecordsService`, `BusService` | |
| `runs.proto` | `RunsService` | |
| `inbox.proto` | `InboxService` | |
| `answerer.proto` | | `AnswererService` |
| `background.proto` | | `BackgroundService` |
| `tools.proto` | | `ToolsService` |
| `http.proto` | | `HttpHandlerService` |
| `types.proto` | Shared messages | |

- Every RPC takes `{Service}{Rpc}Request` and returns
  `{Service}{Rpc}Response`.
- Every other name is unique across the package's files.
- Every file is proto3, which protoc 3.15 or later compiles, and sets no
  custom option.
- No file of `aura.plugin.v1` imports `aura.plugin.testing.v1`.

## Process model

A `[[plugins]]` entry with `name = "grpc"` runs one plugin process, in one of
two modes.

- In launch mode the entry's `command` names an executable, which the host
  starts, stops and restarts.
- In connect mode the entry's `connect` names a directory where a process
  that something else runs serves the plugin.
- The operator MUST set exactly one of `command` and `connect` in an entry.

Each process has a directory holding two sockets.

- The host MUST serve `host.sock` for this entry alone, so a call's socket ties
  it to its entry.
- The plugin MUST serve `plugin.sock`.
- Both sockets carry gRPC over HTTP/2 without TLS.
- Both sides MUST ignore a request's authority.
- One process serves one host. A process MUST NOT serve a second host, so a
  host that comes back meets a fresh process.

The process learns where the sockets are from these environment variables.

| Variable | Holds |
|---|---|
| `AURA_PLUGIN_HOST_SOCKET` | The path of `host.sock` |
| `AURA_PLUGIN_SOCKET` | The path where the plugin binds `plugin.sock` |
| `AURA_PLUGIN_LIFELINE` | How the plugin learns its host has gone, `stdin` or `connection`. Unset means `connection`. |

## Launch mode

For each process the host MUST make a private directory, mode 0700, and
start the executable with a clean environment holding only these:

- the server's `PATH`, `HOME` and `TMPDIR`;
- the entry's `env` table;
- `AURA_PLUGIN_HOST_SOCKET` and `AURA_PLUGIN_SOCKET`;
- `AURA_PLUGIN_LIFELINE=stdin`.

Stdin is a pipe whose write end the host holds.

- The plugin MUST NOT use stdin for anything but reading end of file.
- The plugin MUST exit within 5 s once it reads end of file on stdin.
- The plugin MUST exit once a stream to `host.sock` breaks and `host.sock`
  then refuses a connection.

The host MUST log the process's stdout and stderr line by line under the
entry's id.

## Connect mode

In connect mode the host only connects. Whatever runs the plugin starts,
restarts and stops its process.

- The host MUST NOT make or remove the directory.
- The host MUST hold a lock on `host.sock.lock` in the directory while it
  serves `host.sock`. It MUST fail the entry's start when another host keeps
  the lock for 2 s.
- Under the lock, the host MUST replace a `host.sock` that refuses a
  connection, and MUST fail the entry's start over one that accepts or
  answers in any other way. So two entries never share a directory.
- The host MUST make `host.sock` mode 0660, and the plugin MUST make
  `plugin.sock` mode 0660, so the two processes may run as different users
  that share a group.
- The operator MUST provide a directory in which both may create files.
- The operator MUST set `AURA_PLUGIN_HOST_SOCKET` and `AURA_PLUGIN_SOCKET` in
  the plugin's environment, and MUST leave `AURA_PLUGIN_LIFELINE` unset.
- Stdin carries no lifeline in connect mode, and the plugin MUST ignore it.
- The operator MUST keep each socket path within 100 bytes.

The plugin binds in this order.

1. It MUST wait until `host.sock` accepts a connection.
2. It MUST remove a `plugin.sock` that refuses a connection, then serve.
3. A `plugin.sock` that accepts a connection MUST fail the plugin's start, so
   one plugin never takes another's socket.

The plugin MUST serve the first host whose
[`HostService.Shutdown`](#hostserviceshutdown) stream opens. Once that stream
ends or fails, the plugin MUST exit, and whatever runs it starts a fresh
process.

## Handshake

[`PluginService.Name`](execution.md#pluginservicename) is the handshake.
`PluginServiceNameRequest.host` describes the host, and
`PluginServiceNameResponse` describes the plugin
([`plugin.proto`](../proto/aura/plugin/v1/plugin.proto)). Each states its
[revision](compatibility.md#revisions) of `aura.plugin.v1` and the full names
of the services it serves.

- The host MUST fail the entry's start over a plugin revision of 0, or one
  above its own.
- Both sides then use the plugin's revision. The host MUST write at the
  plugin's revision, and the plugin writes at its own.
- Until the entry's first `Name` returns, the host MUST write as revision 1.
- The plugin MUST treat a `HostInfo` revision of 0 as a host bug.
- Each message MUST keep to the revision in force when it is written.
- A stream opened before `Name` returns, such as `HostService.Shutdown`,
  carries items of the plugin's revision from then on. The plugin MUST NOT
  reopen it for that.
- A restarted process's `Name` MUST repeat its first process's revision and
  services. Otherwise the host MUST stop it before `Configure` (see
  [Builds](compatibility.md#builds)).

### Serves

- The host MUST list in `HostInfo.serves` every service it has.
- The plugin MUST list in `PluginServiceNameResponse.serves` the services it
  serves beside `PluginService`.
- The host MUST NOT call a plugin service the plugin does not list.
- The host MUST fail the entry's start over a listed service it does not
  know.

## Setup order

The host MUST wait for `plugin.sock` to accept a connection, then make these
setup calls one at a time, skipping a service the plugin does not serve.

- A launched process has 10 s to serve `plugin.sock`.
- A connected process has the entry's start timeout, since it may still be
  starting.

1. [`PluginService.Name`](execution.md#pluginservicename)
2. [`OverridesService.Apply`](execution.md#overridesserviceapply), for an
   entry whose test hands it overrides
3. [`PluginService.Configure`](execution.md#pluginserviceconfigure)
4. [`ToolsService.Catalog`](execution.md#toolsservicecatalog)
5. [`PluginService.Start`](execution.md#pluginservicestart)
6. [`HttpHandlerService.Routes`](execution.md#httphandlerserviceroutes)

The host MUST make every other export call only after `Start` returns. Those
calls overlap, so the plugin MUST serve them concurrently.

## Exit and restart

A launched process has gone when it exits. A connected process has gone when
the host's connection to `plugin.sock` breaks.

- The host MUST make one connection to each process and never a second. So a
  launched process whose connection breaks while it runs is stopped as at
  [shutdown](#shutdown) and counts as gone.
- Once a process has gone, every export call in flight fails as a crash of
  that call (see [Statuses](protocol.md#statuses)).
- The host MUST end a connected process's
  [`HostService.Shutdown`](#hostserviceshutdown) stream once that process has
  gone, so a process the host can no longer call exits.

What the host does next depends on whether the entry has started.

- When the process goes before `Start` and `Routes` have returned, the entry's
  start fails.
- When it goes after, the host MUST start the process again after a backoff
  in launch mode, or bind `host.sock` again and wait for `plugin.sock` to
  accept in connect mode.
- The host then MUST make only the first three setup calls, `Name`, `Apply`
  (for an entry whose test hands it overrides) and `Configure`, and hand
  `Configure` the state `Start` returned.
- The host MUST NOT call `Start`, `Catalog` or `Routes` again, so the entry
  keeps its first process's catalog and routes.
- [Builds](compatibility.md#builds) says what the host checks before the
  restarted process's `Configure`.

## Shutdown

Once the server's shutdown begins, [`HostService.Shutdown`](#hostserviceshutdown)
says so and [`BackgroundService.Run`](execution.md#backgroundservicerun) gets a
`stop`.

In launch mode, once the server's shutdown phases have run, the host MUST send
the process SIGTERM, then SIGKILL 10 s later.

- SIGTERM means only that this process stops.
- The host MUST send SIGTERM whenever it stops a process.

In connect mode the host cannot signal the process.

- Once the server's shutdown phases have run, the host MUST end the
  `HostService.Shutdown` stream, wait up to 5 s for the plugin to close its
  connection, and then close its own side.
- The plugin then exits (see [Connect mode](#connect-mode)).
- The host MUST also end the stream whenever it lets go of a connected
  process, such as one whose build changed.

A plugin may rely on what the host never does.

- The host MUST NOT run one process for several entries.
- The host MUST NOT adopt a launched process across its own restart.
- The host MUST NOT reach a plugin over another transport.

### `HostService.Shutdown`

`HostService.Shutdown` tells the plugin that this pod's server is shutting
down, and ends when the host stops or lets go of the process
([`plugin.proto`](../proto/aura/plugin/v1/plugin.proto)).

| | |
|---|---|
| Served by | The host, on `host.sock`, on every host |
| Required | Yes, of the host |
| Called | By the plugin, one stream per process. The host answers it from the process's start, before [the host's handle](protocol.md#the-hosts-handle) arrives. |
| Deadline | None (see [Deadlines](protocol.md#deadlines)) |
| Retry | None. A connect-mode plugin exits rather than reopen the stream (see [Retries](protocol.md#retries)). |

The host MUST send one message once this pod's server begins to shut down,
whatever call the stream came in, and MUST hold the stream open until it stops
or lets go of the process. The message always means this pod's server is
shutting down. The host MUST NOT send it when only the process stops.

| Condition | Result | Caller action |
|---|---|---|
| The server's shutdown begins while the stream is open | One message | Treat this pod's server as shutting down |
| The server's shutdown has already begun when the stream opens | One message at once | Treat this pod's server as shutting down |
| `Name` returns and the revision in force changes | The stream carries items of the plugin's revision from then on | Keep the stream. The plugin MUST NOT reopen it for the change. |
| The host stops or lets go of the process, such as when its build changed or the process has gone | The stream ends | In connect mode, exit. In launch mode the host also sends SIGTERM. |
| Only the process stops, with no server shutdown | No message. SIGTERM in launch mode. | Treat it as this process stopping alone |
| The stream fails | The stream breaks | In connect mode, exit, and whatever runs the plugin starts a fresh process. In launch mode, exit once `host.sock` also refuses a connection. |
