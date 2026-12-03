# Compatibility

These rules let a host and a plugin built against different revisions of
`aura.plugin.v1` work together, and let builds of one plugin share its stores.
The handshake, where each side states its revision, is in
[Handshake](process.md#handshake).

## Revisions

- The current revision of `aura.plugin.v1` is 1, which
  `aura_plugin_proto::v1::REVISION` states.
- The growth rules bind the package from its first
  [release](../SPEC.md#terminology). Any change to the released package, or to
  a rule of the spec set, raises the revision by one, once per release.
- Each item a later revision adds says `Since revision N.` in its comment. The
  host MUST send such an item only to a plugin whose revision is N or later.
- A writer, host or plugin, MUST NOT send an RPC, field, oneof case, enum
  value, metadata key or metadata value its reader's revision does not name.
- A set of values the spec set names in prose, such as the
  [session event schemas](#session-event-schemas), grows the same way.

## Growth

Within a major version the package grows only by adding services, RPCs,
messages, fields, enum values, oneof cases, metadata keys and values, and
values of a set the spec set names.

- A rename, removal or renumbering waits for the next major version, and so
  does a change of a field's type, cardinality, presence or oneof.
- A field never changes type, even where the wire types match, such as string
  to message or bool to enum.
- A retired number or name is `reserved` and never used again.
- An existing field, case, value or RPC never changes meaning. A new meaning
  takes a new item.
- A field added after revision 1 gives its zero or empty value the meaning of
  the behaviour before it existed, both ways and in every language, since Go,
  Java and Python read an absent field as zero.
  - Such a field is `optional` only when zero must also be a legal value. A
    reader of an `optional` field MUST check its presence.
  - A repeated or map field added later means the earlier behaviour when
    empty.
  - The field's comment states what its zero means.
- A field or case that narrows what its reader does goes into a new RPC. If
  it goes into an existing one, a writer MUST write it only to a reader whose
  revision names it (see [Narrowing fields](#narrowing-fields)).
- Where a case is the retry decision, a later reason, field or value narrows
  when or how to retry, never whether (see [Retries](protocol.md#retries)).
- A reader MAY drop a field it does not know.
  - A peer MUST NOT rely on getting a field back.
  - Whatever a peer sends back MUST be an id, a token or bytes the other side
    minted.
  - The side that minted such a value MUST identify it alone, never by
    comparing messages.
- A deprecated item carries `deprecated = true` and a comment naming its
  replacement, and works until the next major version.

## Narrowing fields

The host MUST NOT send a field that narrows what the plugin does to a plugin
whose revision predates that field. When the host needs that field to run a
plugin, it MUST refuse to run the plugin rather than leave the field out.

## Guarantees in prose

A guarantee the spec set states in prose, such as how often or in what order
the host makes a call, belongs to the revision that states it.

- The host MUST keep the guarantee for every plugin.
- The host MAY relax it only for a plugin that asks through a field whose
  unset value keeps it.
- Raising a revision never relaxes a guarantee by itself.

## Session event schemas

`SessionEvent.schema` names the schema of `SessionEvent.json`. The layout of
schema 1 is in [Session events](execution.md#session-events).

- The host MUST write every event in the schema the plugin's revision names.
  Revision 1 names schema 1.
- The plugin MUST check `schema` on every event, and MUST NOT parse an event
  whose schema it does not read.
- The plugin MUST skip an event whose kind it does not know.
- On an unknown value of any other tag or enum field, such as `cause`,
  `outcome` or `phase`, the plugin MUST keep the event and read that value,
  with its variant's fields, as unknown.
  - A `tool_complete` or `task_completed` with an unknown `outcome` still ends
    its call or task, as not succeeded.
  - An `approval_completed` with an unknown outcome still completes its
    approval.
- The plugin MUST ignore a field it does not know.

Schema 1 grows only by what an older reader may skip or ignore and still read
the run truly.

- An addition is a new kind, a new value of a tag or enum field, or a new
  field whose absence means the earlier behaviour.
- An addition never changes what the kinds and fields an older reader keeps
  mean.
- Any other change takes the next schema number.
- Every addition raises the revision of `aura.plugin.v1`.

## Major versions

- A breaking change takes the next major version, `aura.plugin.v2`.
- `PluginService.Name` keeps its path, `/aura.plugin.v1.PluginService/Name`,
  for good.
- `PluginServiceNameRequest`, `PluginServiceNameResponse` and `HostInfo` stay
  this package's for good
  ([`plugin.proto`](../proto/aura/plugin/v1/plugin.proto)).

## Builds

The host MUST return the bytes it holds for a process only to the same
[build](../SPEC.md#terminology) of the plugin. Those bytes are:

- `Started.state`;
- scope states and scope data;
- inbox messages;
- inbox messages' checkpoints.

Before a restarted process's `Configure` (see
[Exit and restart](process.md#exit-and-restart)), the host MUST compare the
restarted process with the first process on each item this table marks for
the entry's mode.

| Compared | Launch mode | Connect mode |
|---|---|---|
| `PluginServiceNameResponse.name` | Yes | Yes |
| `PluginServiceNameResponse.revision` | Yes | Yes |
| `PluginServiceNameResponse.serves`, as a set | Yes | Yes |
| The executable's SHA-256 digest, which the host reads again before it launches the process | Yes | No |
| `PluginServiceNameResponse.version` | No | Yes |

Connect mode compares `version` because the host has no executable to hash.
A new image is a new version.

When any compared item differs, the host MUST:

- stop the process;
- restart the entry no more;
- fail the entry with an error that names what differs;
- keep the first process's inbox.

In launch mode `PluginServiceNameResponse.version` is only a label the host
shows in logs. In connect mode it also stands for the build, so two entries
under one name and two versions fail startup as two executables do.

Values in `KvService`, `RecordsService` and `BusService` cross builds both
ways (see [Stores](services.md#stores)). So do a plugin's schemes for keys,
groups, topics, `SubmitOnce` keys and session rests. Stores keep values up to
30 days, and a rolling deploy has older builds reading what newer ones wrote.
