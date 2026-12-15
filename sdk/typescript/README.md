# @mezmo/aura-sdk

The TypeScript port of the AURA SDK. It is the client generated from the contract, `crates/aura-runtime-proto/proto/aura/runtime/v1/runtime.proto`, plus the behaviour layer written again from `crates/aura-sdk/BEHAVIOUR.md`. The Rust SDK in `crates/aura-sdk` is the reference.

The library uses only `fetch` and other web APIs at runtime, so it runs in Node 24 and in edge runtimes. `npm run build` compiles it without Node's types to keep it that way.

The one part that needs Node is the tool host, which serves a `Toolbox` as an MCP server over streamable HTTP for runs that reach their tools there (B36). It is its own entry point, `@mezmo/aura-sdk/hosted-tools` (`ToolHost`, `HostToken`, `HostedTools`), which the rest of the library never imports. It runs on `node:http` and the official MCP SDK, `@modelcontextprotocol/sdk`, an optional peer dependency that a program serving tools installs. `npm run build` compiles it apart, with Node's types (`tsconfig.hosted-tools.json`), and `test/tools.test.ts` checks that no other file of `src/` imports a `node:` module or the MCP SDK.

## Layout

- `src/gen/`: generated, never edited. `runtime_pb.ts` holds the messages and the service, and `contract_version.ts` the contract version, read from `crates/aura-runtime-proto/src/lib.rs`.
- `src/`: the behaviour layer, written by hand.
- `test/conformance/`: the runner for the language-neutral cases in `sdk/conformance/`.

## Generate, build and test

```bash
npm install
npm run generate   # src/gen/ from the proto, with buf and protoc-gen-es from node_modules
npm run build      # dist/, the library then the tool host
npm run typecheck  # the library, the tests and the example
npm test           # the conformance cases
npm run cases      # CASES.md, from a run of the conformance cases
```

## Example

`examples/terminal-chat.ts` is the Rust SDK's `terminal_chat` example written against this package. Each line typed is a prompt, and the answer prints as it is written. [Ctrl-C] cancels the run. Killed mid-answer and started again, it shows the rest of that answer, then picks the conversation up, from its place saved in `.aura-chat.json`. It offers the agent one client tool, the directory it runs in, and asks at the terminal for an approval a run waits on.

```bash
AURA_URL=http://localhost:8080 npm run example
```

The server needs the runtime service on (`AURA_RUNTIME_SERVICE=true`), and `[agent].enable_client_tools = true` for the tool. The example runs on Node, which strips its types, against `dist/`, which `npm run example` builds first.

## The conformance cases

Every wait the library makes, before a reopen, a start sent again or a stream found silent, goes through the client's `Clock` (`AuraBuilder.clock`, the platform's `setTimeout` unless given), so the library uses no Node-only API for time. A case on the paused clock runs on `test/conformance/clock.ts`: time stands still, and once the program and the test server have been quiet for 15ms of real time it moves straight to the next wait that is due. The runner notes each call and frame the server sends, and each `fetch` the SDK makes, as activity.

`npm test` reads every case in `sdk/conformance/cases/` from the repo, so the cases are never copied. Each case runs against a stub Connect server in the test process, and the runner compares the results and the calls the server got as the Rust runner does (`crates/aura-sdk/tests/conformance/`).

The test list `npm test` prints is the case list: each case passes, fails, or is skipped with its reason in its name. `npm run cases` (`scripts/cases.mjs`) runs them and writes that list to `CASES.md`, by rule. A case is skipped as `not ported yet` while any rule it names is not ported, with the claims that are not.

A case with `tls` runs against an `https` server whose CA the runner makes with the `openssl` command, so `openssl` must be on the `PATH`. A `fetch` client has no root store of its own, so for the case the runner sets the process's default one with `tls.setDefaultCACertificates`. What `fetch` cannot do is skipped with the reason: Node's `fetch` offers only HTTP/1.1, and a `fetch` client cannot read the root store to refuse an empty one when it is built (B25.3).
