# Compatibility

These rules let a host and a plugin built against different revisions of
`aura.plugin.v1` work together. The handshake, where each side states its
revision, is in [Handshake](process.md#handshake).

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
- A set of values the spec set names in prose grows the same way.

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

- scope states and scope data;
- inbox messages.

Before a restarted process's `Configure` (see
[Exit and restart](process.md#exit-and-restart)), the host MUST compare the
restarted process with the first process on:

- `PluginServiceNameResponse.name`;
- `PluginServiceNameResponse.revision`;
- `PluginServiceNameResponse.serves`, as a set;
- whatever else the host uses to tell builds apart.

When any compared item differs, the host MUST:

- stop the process;
- restart the entry no more;
- fail the entry with an error that names what differs.

`PluginServiceNameResponse.version` is a label the host shows in logs, and a
host MAY also use it to tell builds apart.
