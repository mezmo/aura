# @mezmo/aura-sdk

The TypeScript port of the AURA SDK. It is the client generated from the contract, `crates/aura-runtime-proto/proto/aura/runtime/v1/runtime.proto`, plus the behaviour layer written again from `crates/aura-sdk/BEHAVIOUR.md`. The Rust SDK in `crates/aura-sdk` is the reference.

The library uses only `fetch` and other web APIs at runtime, so it runs in Node 24 and in edge runtimes. `npm run build` compiles it without Node's types to keep it that way.

## Layout

- `src/gen/`: generated, never edited. `runtime_pb.ts` holds the messages and the service, and `contract_version.ts` the contract version, read from `crates/aura-runtime-proto/src/lib.rs`.
- `src/`: the behaviour layer, written by hand.
- `test/conformance/`: the runner for the language-neutral cases in `sdk/conformance/`.

## Generate, build and test

```bash
npm install
npm run generate   # src/gen/ from the proto, with buf and protoc-gen-es from node_modules
npm run build      # dist/
npm run typecheck  # the library and the tests
npm test           # the conformance cases
```

## The conformance cases

Every wait the library makes, before a reopen, a start sent again or a stream found silent, goes through the client's `Clock` (`AuraBuilder.clock`, the platform's `setTimeout` unless given), so the library uses no Node-only API for time. A case on the paused clock runs on `test/conformance/clock.ts`: time stands still, and once the program and the test server have been quiet for 15ms of real time it moves straight to the next wait that is due. The runner notes each call and frame the server sends, and each `fetch` the SDK makes, as activity.

`npm test` reads every case in `sdk/conformance/cases/` from the repo, so the cases are never copied. Each case runs against a stub Connect server in the test process, and the runner compares the results and the calls the server got as the Rust runner does (`crates/aura-sdk/tests/conformance/`).

The test list `npm test` prints is the case list: each case passes, fails, or is skipped with its reason in its name. A case is skipped as `not ported yet` while any rule it names is not ported, with the claims that are not.

A case with `tls` runs against an `https` server whose CA the runner makes with the `openssl` command, so `openssl` must be on the `PATH`. A `fetch` client has no root store of its own, so for the case the runner sets the process's default one with `tls.setDefaultCACertificates`. What `fetch` cannot do is skipped with the reason: Node's `fetch` offers only HTTP/1.1, and a `fetch` client cannot read the root store to refuse an empty one when it is built (B25.3).
