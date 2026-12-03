# The aura.plugin contract

`aura.plugin.v1` is the contract between Aura and a plugin that runs as a
process of its own and speaks gRPC over two Unix sockets. The protos in
`proto/` define its messages and services, and their comments describe each
item. This spec set holds the rules each side keeps. Plugin and SDK authors
read it to build a plugin, and host implementers read it to build a host.

## Notational conventions

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD",
"SHOULD NOT", "RECOMMENDED", "NOT RECOMMENDED", "MAY", and "OPTIONAL" in this
spec set are to be interpreted as described in BCP 14
([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119),
[RFC 8174](https://www.rfc-editor.org/rfc/rfc8174)) when, and only when, they
appear in all capitals, as shown here.

- Each requirement names the party it binds. That is the plugin, the host or
  the operator, or a role such as reader, writer, sender or receiver, which
  binds whichever side fills it.
- A plugin that meets every MUST and MUST NOT the set places on the plugin
  conforms. A host that meets every one placed on the host conforms.

## Terminology

| Term | Meaning |
|---|---|
| agent | The Aura agent an entry is on. `Facts.agent` describes it without its configuration or system prompt. |
| answerer call | An export call of `AnswererService`. |
| build | One build of a plugin. The host tells builds apart by the executable's SHA-256 digest in launch mode and by `PluginServiceNameResponse.version` in connect mode. |
| connect mode | The mode in which the entry's `connect` names a directory where a process that something else runs, such as the kubelet, serves the plugin. The host only connects. |
| entry | A `[[plugins]]` entry with `name = "grpc"` on one agent. It runs one plugin process on each pod. |
| export call | A call the host makes to a service the plugin serves on `plugin.sock`. Every export call carries `aura-call-id`. |
| follower | The host's record of a run it delivered to the entry on this pod, holding the run's events within the limits and its outcome. `RunsService` reads a run through its follower. |
| handle | A `uint64` id this pod's host gives out for a reservation. It means something only on the `host.sock` that gave it, and lasts until the export call that received it returns. |
| host | The part of an Aura server that runs an entry's plugin on its pod. It serves `host.sock` for the entry and calls the plugin on `plugin.sock`. |
| host call | A call the plugin makes to a service the host serves on `host.sock`. |
| the host's handle | The host's access to the server on the entry's behalf, which most host calls need. It arrives as the entry starts, and no setup call has it. |
| ingress | An entry whose `Configure` returned inbox limits. The host queues its messages in the inbox, and its `AnswererService` answers them. |
| instance key | The id `Started.instance_key` sets, which tells apart entries under one name. A plugin with routes sets one. |
| launch mode | The mode in which the entry's `command` names an executable that the host starts, stops and restarts. |
| name | The entry's `owner.name`, which `PluginService.Name` declares. |
| operator | The person who configures the server and its entries and deploys the plugin. |
| plugin | The program that implements the plugin side of the contract, built against one revision of `aura.plugin.v1`. |
| pod | One running Aura server and its host. An entry runs on every pod, and its stores are shared across them. |
| process | One running instance of the plugin. A process serves one host and never a second. |
| release | A published tag, `v*-nightly.N`, `v*-beta.N` or `v*`, whose `aura` binary compiles the gRPC host by default. |
| reservation | A place in a session's line, which `InboxService.Reserve` takes and a submit spends. The host gives it out as a handle. |
| rest | The plugin's part of a session id, which `InboxService.Reserve` takes. |
| revision | The number of a state of `aura.plugin.v1`, which rises by one per release that changes the package or a rule of the spec set. Each side states its revision in the handshake. |
| run | One run of the entry's agent, with an id, events and an outcome. A plugin starts runs through the inbox. |
| scope | The state the host holds as bytes for one run that gets one of the entry's tools. `ToolsService.BeginRun` begins it, and each of the run's `CallTool` calls receives it. |
| session | A line of messages and the runs that answer them, named `{name}:{identity}:{rest}`. The identity is the entry's instance key, or its entry id and agent for an entry without one. |
| setup call | One of the export calls the host makes one at a time as a process starts, in the order `spec/process.md` gives. |
| store call | A call of `KvService`, `RecordsService` or `BusService`. |

## Files

Each RPC has one section, in one file, stating who serves it, whether it is
required, when and how often it is called, its deadline and retry rule, and
a table of its outcomes. Those sections link to the cross-cutting rules in
`spec/protocol.md` rather than restate them.

| File | Holds |
|---|---|
| [`spec/process.md`](spec/process.md) | Packages and files, the process model, launch and connect modes, the handshake, setup order, exit and restart, and shutdown with `HostService.Shutdown` |
| [`spec/protocol.md`](spec/protocol.md) | The rules every call keeps, from oneofs, statuses and call metadata to names, the host's handle, durations, JSON, limits, deadlines, handles and streams, retries and compression |
| [`spec/compatibility.md`](spec/compatibility.md) | Revisions, growth, narrowing fields, guarantees in prose, session event schemas, major versions and builds |
| [`spec/services.md`](spec/services.md) | The host services a plugin calls for its status, logs and stores, `HostService.SetStatus`, `LogService`, `KvService`, `RecordsService` and `BusService` |
| [`spec/execution.md`](spec/execution.md) | Setup calls, runs, the inbox and answerer, background work, tools, routes and testing, through `PluginService`, `RunsService`, `InboxService`, `AnswererService`, `BackgroundService`, `ToolsService`, `HttpHandlerService` and `OverridesService` |
