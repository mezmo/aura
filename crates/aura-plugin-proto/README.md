# aura-plugin-proto

This crate holds the gRPC contract between Aura and a plugin that runs as a
process of its own, and the tonic code generated from it. `SPEC.md` and the
files under `spec/` hold the contract's rules. The contract is one package,
`aura.plugin.v1`, split by capability into the files of
`proto/aura/plugin/v1/`. `aura.plugin.testing.v1` serves a host's tests alone.

## Building

`build.rs` compiles every proto under `proto/` with protox, so the build needs
no `protoc`.

## Generating code in another language

Every file is proto3, which protoc 3.15 or later compiles. No file sets
`go_package`, since no Go module publishes the contract. A Go author names one
through buf's managed mode (`go_package_prefix`) or protoc-gen-go's `M` flags,
giving every file of `aura.plugin.v1` the same one, such as
`--go_opt=Maura/plugin/v1/kv.proto=example.com/gen/aura/plugin/v1;pluginv1`.

## Testing

```bash
cargo test -p aura-plugin-proto
```

`tests/contract` runs `buf lint` with the STANDARD rules `buf.yaml` selects,
through `buf-tools`, which downloads the pinned buf release on its first build.
It checks the rules of the spec set that buf does not and a descriptor shows,
among them the types oneof cases hold, repeated fields, the names generated
code takes, imports, file options, `other` cases, and the docs of durations and
timestamps. It compiles the contract with the vendored protoc and every
generator built into it, and requires protoc to read every file as protox
does.

## Before the first release

Nothing has shipped, so the contract keeps no snapshots and changes in place at
revision 1. `aura-web-server`'s `default` features and `aura-cli`'s
`webserver` feature leave `plugin-grpc` out until then.

The release that turns `plugin-grpc` on by default also adds a breaking-change
check against its tag, `buf breaking` or a test that compiles the tag's protos.
Before revision 2 exists, the host's tests regain checks that a writer sends
nothing past its reader's revision.

## Notes for the next revision

- A revision that adds adoption of a running process, or another transport,
  says what ids, `Facts.pod_id` and the `Emit` and `Shutdown` streams mean
  across it.
- A revision that adds a feature taking effect on another pod, such as a bus
  filter, or a larger store limit, says how a side learns that every pod
  sharing the store honours it, since a rolling deploy mixes revisions.
- Compression would arrive as a handshake list of the encodings a receiver
  decodes.
- A revision that adds an item to the shutdown notice says how a process that
  got the notice before `Name` returned learns of it.
