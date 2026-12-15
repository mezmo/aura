// A tool defined once, answered as a client tool or served on a host
// (B36), as crates/aura-sdk/tests/tools.rs checks the Rust SDK's.

import { readdirSync, readFileSync } from "node:fs";
import { createServer, request as httpRequest } from "node:http";
import type { AddressInfo } from "node:net";
import { connect } from "node:net";
import { inspect } from "node:util";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { afterEach, describe, expect, test } from "vitest";
import {
  ClientToolCall,
  Conversation,
  McpServerName,
  McpServerUrl,
  Prompt,
  SecretHeaders,
  StartRun,
  Tool,
  Toolbox,
  type ToolContext,
  ToolContextError,
  ToolFailure,
  ToolboxError,
  ToolCallId,
  ToolName,
  ToolsVia,
  HostTokenError,
} from "../src/index.js";
import { HostToken, ToolHost } from "../src/hosted-tools.js";
import { secretHeaderEntries } from "../src/mcp.js";
import { startRequest } from "../src/start.js";
import type { McpServer } from "../src/index.js";

const REQUESTER_HEADER = "x-requester";

/** The values of a run: who asked. */
interface Requester {
  readonly name: string;
}

const REQUESTER_CONTEXT: ToolContext<Requester> = {
  toHeaders(requester) {
    const headers = new SecretHeaders();
    headers.insert(REQUESTER_HEADER, requester.name);
    return headers;
  },
  fromHeaders(headers) {
    const name = headers.get(REQUESTER_HEADER);
    if (name === null) {
      throw ToolContextError.missingHeader(REQUESTER_HEADER);
    }
    return { name };
  },
};

function toolName(name: string): ToolName {
  return ToolName.parse(name);
}

/** A tool that needs nothing from its run and gives its arguments back. */
function echoTool(): Tool<undefined> {
  return new Tool(toolName("echo"), "Gives its arguments back.", { type: "object", properties: { text: { type: "string" } } }, async (_runValues, args) => ({
    echoed: args,
  }));
}

/** A tool that greets as the run's requester, counting the calls that reach it, and fails on an empty name. */
function greetTool(callsMade: { count: number }): Tool<Requester> {
  return new Tool<Requester>(
    toolName("greet"),
    "Greets someone on behalf of whoever asks.",
    { type: "object", properties: { name: { type: "string" } } },
    async (requester, args) => {
      callsMade.count += 1;
      const name = (args as { name?: unknown } | null)?.name;
      if (typeof name !== "string" || name === "") {
        throw new ToolFailure("`name` is empty");
      }
      return { greeting: `hello ${name}, from ${requester.name}` };
    },
  );
}

function echoToolbox(): Toolbox<undefined> {
  const toolbox = new Toolbox<undefined>();
  toolbox.insert(echoTool());
  return toolbox;
}

function greetToolbox(callsMade: { count: number }): Toolbox<Requester> {
  const toolbox = new Toolbox<Requester>();
  toolbox.insert(greetTool(callsMade));
  return toolbox;
}

function call(tool: string, args: string, id = "call_1"): ClientToolCall {
  return new ClientToolCall(ToolCallId.parse(id), toolName(tool), args);
}

/** The result the toolbox gives one client tool call. */
async function answered<C>(toolbox: Toolbox<C>, runValues: C, tool: string, args: string): Promise<string> {
  const results = await toolbox.answer(runValues, [call(tool, args)]);
  expect(results).toHaveLength(1);
  expect(results[0]?.call.id.text).toBe("call_1");
  return results[0]?.result ?? "";
}

describe("a toolbox", () => {
  test("a tool named twice is refused and the toolbox stays as it was", () => {
    const toolbox = echoToolbox();
    expect(() => toolbox.insert(echoTool())).toThrow(ToolboxError);
    expect(toolbox.clientTools().values().map((tool) => tool.name.text)).toEqual(["echo"]);
  });

  test("the client tools offered are the tools defined", () => {
    const tool = greetTool({ count: 0 });
    const toolbox = new Toolbox<Requester>();
    toolbox.insert(tool);
    const [greet] = toolbox.clientTools().values();
    expect(greet?.name.text).toBe("greet");
    expect(greet?.description).toBe(tool.definition.description);
    expect(greet?.parameters).toEqual(tool.definition.parameters);
  });

  test("client calls are answered in order with the tool's output", async () => {
    const results = await echoToolbox().answer(undefined, [
      call("echo", '{"text": "one"}', "call_1"),
      call("echo", '{"text": "two"}', "call_2"),
    ]);
    expect(results.map((result) => [result.call.id.text, result.result])).toEqual([
      ["call_1", '{"echoed":{"text":"one"}}'],
      ["call_2", '{"echoed":{"text":"two"}}'],
    ]);
  });

  test("failed client calls read as tool errors naming the tool", async () => {
    const callsMade = { count: 0 };
    const toolbox = greetToolbox(callsMade);
    const ana = { name: "ana" };
    expect(await answered(toolbox, ana, "nope", "{}")).toBe("Tool returned an error: no tool named `nope`");
    expect(await answered(toolbox, ana, "greet", "not json")).toBe(
      "Tool returned an error: the arguments of `greet` are wrong: not JSON",
    );
    expect(callsMade.count).toBe(0);
    expect(await answered(toolbox, ana, "greet", '{"name": ""}')).toBe(
      "Tool returned an error: `greet` failed: `name` is empty",
    );
  });

  test("offered as client tools the start carries the toolbox's tools", () => {
    const start = new StartRun(Conversation.of(Prompt.parse("hi")));
    ToolsVia.clientTools(echoToolbox()).offerTo(start, undefined);
    expect(startRequest(start, undefined).request.clientTools.map((tool) => tool.name)).toEqual(["echo"]);
  });
});

describe("the core of the SDK", () => {
  test("imports nothing of Node's and not the MCP SDK, which only the hosted tools need", () => {
    const sourceDirectory = new URL("../src/", import.meta.url);
    const coreFiles = readdirSync(sourceDirectory).filter((file) => file.endsWith(".ts") && file !== "hosted-tools.ts");
    for (const file of coreFiles) {
      const source = readFileSync(new URL(file, sourceDirectory), "utf8");
      expect(source, file).not.toMatch(/from "node:|from "@modelcontextprotocol|import\("node:/);
      expect(source, file).not.toMatch(/hosted-tools\.js/);
    }
  });
});

/** A local port no one listens on as the host starts. */
async function freePort(): Promise<number> {
  const probe = createServer();
  await new Promise<void>((resolve) => probe.listen(0, "127.0.0.1", resolve));
  const { port } = probe.address() as AddressInfo;
  await new Promise<void>((resolve) => probe.close(() => resolve()));
  return port;
}

const hostsServed: ToolHost<unknown>[] = [];

afterEach(async () => {
  await Promise.all(hostsServed.splice(0).map((host) => host.stop()));
});

async function served(toolbox: Toolbox<undefined>, token?: HostToken): Promise<ToolHost<undefined>>;
async function served<C>(toolbox: Toolbox<C>, token: HostToken | undefined, runValues: ToolContext<C>): Promise<ToolHost<C>>;
async function served<C>(toolbox: Toolbox<C>, token = HostToken.random(), runValues?: ToolContext<C>): Promise<ToolHost<C>> {
  const port = await freePort();
  const options = {
    listen: { host: "127.0.0.1", port },
    url: McpServerUrl.parse(`http://127.0.0.1:${port}/mcp`),
    token,
  };
  const host =
    runValues === undefined
      ? ((await ToolHost.serve(toolbox as Toolbox<undefined>, options)) as unknown as ToolHost<C>)
      : await ToolHost.serve(toolbox, { ...options, runValues });
  hostsServed.push(host as ToolHost<unknown>);
  return host;
}

const SERVER_NAME = McpServerName.parse("tools");

function urlOf<C>(host: ToolHost<C>): string {
  return String(host.url);
}

/** The headers of a run's entry, as AURA sends them on each call. */
function headersOf(entry: McpServer): Record<string, string> {
  return Object.fromEntries(secretHeaderEntries(entry.headers));
}

function bearerOf(entry: McpServer): string {
  const authorization = headersOf(entry)["authorization"] ?? "";
  expect(authorization.startsWith("Bearer ")).toBe(true);
  return authorization.slice("Bearer ".length);
}

/** An MCP client as AURA is one for a run, sending the given headers on every call. */
async function mcpClient(url: string, headers: Record<string, string>): Promise<Client> {
  const client = new Client({ name: "test", version: "0" });
  await client.connect(new StreamableHTTPClientTransport(new URL(url), { requestInit: { headers } }));
  return client;
}

interface HostedResult {
  readonly content: readonly { readonly type: string; readonly text?: string }[];
  readonly isError?: boolean;
}

function textOf(result: HostedResult): string {
  return result.content.map((content) => content.text ?? "").join("");
}

/** The hosted result as a client tool's result reads: the output, or the failure's words after what AURA puts before an MCP tool's error. */
function asTheModelReads(result: HostedResult): string {
  return result.isError === true ? `Tool returned an error: ${textOf(result)}` : textOf(result);
}

async function hostedCall(client: Client, tool: string, args: Record<string, unknown>): Promise<HostedResult> {
  return (await client.callTool({ name: tool, arguments: args })) as HostedResult;
}

describe("a tool host", () => {
  test("one tool without run values answers alike both ways", async () => {
    const host = await served(echoToolbox());
    const entry = host.mcpServer(SERVER_NAME, undefined);
    const client = await mcpClient(String(entry.url), headersOf(entry));
    const listed = await client.listTools();
    expect(listed.tools.map((tool) => tool.name)).toEqual(["echo"]);
    for (const [tool, args] of [
      ["echo", { text: "hi" }],
      ["nope", {}],
    ] as const) {
      const hosted = await hostedCall(client, tool, args);
      expect(asTheModelReads(hosted), tool).toBe(await answered(host.toolbox, undefined, tool, JSON.stringify(args)));
    }
    await client.close();
  });

  test("one tool with run values answers alike both ways", async () => {
    const host = await served(greetToolbox({ count: 0 }), undefined, REQUESTER_CONTEXT);
    const ana = { name: "ana" };
    const entry = host.mcpServer(SERVER_NAME, ana);
    expect(entry.toolNames()?.map((name) => name.text)).toEqual(["greet"]);
    const client = await mcpClient(String(entry.url), headersOf(entry));
    for (const [tool, args, words] of [
      ["greet", { name: "bo" }, '{"greeting":"hello bo, from ana"}'],
      ["greet", { name: "" }, "Tool returned an error: `greet` failed: `name` is empty"],
      ["nope", {}, "Tool returned an error: no tool named `nope`"],
    ] as const) {
      expect(asTheModelReads(await hostedCall(client, tool, args)), `${tool} hosted`).toBe(words);
      expect(await answered(host.toolbox, ana, tool, JSON.stringify(args)), `${tool} as a client tool`).toBe(words);
    }
    await client.close();
  });

  test("a hosted call missing the run values is a tool error that calls nothing", async () => {
    const callsMade = { count: 0 };
    const host = await served(greetToolbox(callsMade), undefined, REQUESTER_CONTEXT);
    const entry = host.mcpServer(SERVER_NAME, { name: "ana" });
    const bearerAlone = Object.fromEntries(Object.entries(headersOf(entry)).filter(([name]) => name !== REQUESTER_HEADER));
    const client = await mcpClient(urlOf(host), bearerAlone);
    const result = await hostedCall(client, "greet", { name: "bo" });
    expect(result.isError).toBe(true);
    expect(textOf(result)).toBe("`greet` was not called: the call carries no `x-requester` header");
    expect(callsMade.count).toBe(0);
    await client.close();
  });

  test("a request without the bearer or with another is refused", async () => {
    const host = await served(echoToolbox());
    const refusedHeaders: Record<string, string>[] = [{}, { authorization: "Bearer 00000000000000000000000000000000" }];
    for (const headers of refusedHeaders) {
      const answer = await fetch(urlOf(host), {
        method: "POST",
        headers: { ...headers, "content-type": "application/json" },
        body: "{}",
      });
      expect(answer.status).toBe(401);
      await expect(mcpClient(urlOf(host), headers)).rejects.toThrow();
    }
  });

  test("a request without the bearer is refused before its body is read", async () => {
    const host = await served(echoToolbox());
    const status = await new Promise<number | undefined>((resolve, reject) => {
      const sent = httpRequest(urlOf(host), { method: "POST", headers: { "content-length": "1000" } }, (answer) => {
        resolve(answer.statusCode);
        answer.resume();
        sent.destroy();
      });
      sent.on("error", reject);
      sent.write("{");
      setTimeout(() => reject(new Error("no answer within 10s")), 10_000).unref();
    });
    expect(status).toBe(401);
  });

  test("neither the token nor the run values ever print", async () => {
    const host = await served(greetToolbox({ count: 0 }), undefined, REQUESTER_CONTEXT);
    const requester = { name: "ana-secret" };
    const entry = host.mcpServer(SERVER_NAME, requester);
    const token = bearerOf(entry);
    const offer = ToolsVia.hostedServer(host.everyTool(), SERVER_NAME);
    const printedValues = [
      host,
      entry,
      offer,
      host.everyTool(),
      REQUESTER_CONTEXT.toHeaders(requester),
      entry.headers,
      HostToken.parse(token),
    ];
    for (const value of printedValues) {
      for (const text of [String(value), inspect(value, { depth: 6 }), JSON.stringify(value) ?? ""]) {
        expect(text).not.toContain(token);
        expect(text).not.toContain("ana-secret");
      }
    }
  });

  test("a stopped host takes no more requests", async () => {
    const host = await served(echoToolbox());
    const entry = host.mcpServer(SERVER_NAME, undefined);
    await host.stop();
    await expect(mcpClient(urlOf(host), headersOf(entry))).rejects.toThrow();
  });

  test("a run keeps calling its tools on a host served again with the kept token", async () => {
    const kept = HostToken.parse("kept-secret-1");
    const firstHost = await served(echoToolbox(), kept);
    const entry = firstHost.mcpServer(SERVER_NAME, undefined);
    await firstHost.stop();

    const servedAgain = await served(echoToolbox(), kept);
    const clientOfRun = await mcpClient(urlOf(servedAgain), headersOf(entry));
    expect(textOf(await hostedCall(clientOfRun, "echo", { text: "hi" }))).toBe('{"echoed":{"text":"hi"}}');
    await clientOfRun.close();

    const servedWithAnother = await served(echoToolbox());
    await expect(mcpClient(urlOf(servedWithAnother), headersOf(entry))).rejects.toThrow();
    const answer = await fetch(urlOf(servedWithAnother), {
      method: "POST",
      headers: { ...headersOf(entry), "content-type": "application/json" },
      body: "{}",
    });
    expect(answer.status).toBe(401);
  });

  test("a kept token is visible ASCII and not empty", () => {
    const refusalOf = (secret: string): unknown => {
      try {
        HostToken.parse(secret);
      } catch (error) {
        return (error as HostTokenError).case;
      }
      return undefined;
    };
    expect(refusalOf("")).toBe("Empty");
    for (const refused of ["two words", "tab\there", "café", "line\nbreak"]) {
      expect(refusalOf(refused), JSON.stringify(refused)).toBe("NotVisibleAscii");
    }
    const kept = HostToken.parse("kept-secret-1");
    expect(kept.secretText()).toBe("kept-secret-1");
    expect(inspect(kept)).not.toContain("kept-secret-1");
    expect(HostToken.random().secretText()).toHaveLength(32);
  });

  test("a call running when the host stops ends and its signal aborts", async () => {
    let callStarted = false;
    let callAborted = false;
    const toolbox = new Toolbox<undefined>();
    toolbox.insert(
      new Tool<undefined>(toolName("wait_forever"), "Never answers.", {}, (_runValues, _args, signal) => {
        callStarted = true;
        signal.addEventListener("abort", () => {
          callAborted = true;
        });
        return new Promise(() => {});
      }),
    );
    const host = await served(toolbox);
    const entry = host.mcpServer(SERVER_NAME, undefined);
    const client = await mcpClient(String(entry.url), headersOf(entry));
    const pending = hostedCall(client, "wait_forever", {});
    await expect.poll(() => callStarted, { timeout: 5_000 }).toBe(true);
    const stopped = host.stop();
    const result = await pending;
    expect(result.isError).toBe(true);
    expect(textOf(result)).toBe("`wait_forever` was stopped: the tools' host stopped before the call finished");
    expect(callAborted).toBe(true);
    await stopped;
    await client.close();
  });

  test("an open session's stream ends when the host stops", async () => {
    const host = await served(echoToolbox());
    const headers = headersOf(host.mcpServer(SERVER_NAME, undefined));
    const accepted = "application/json, text/event-stream";
    const initialized = await fetch(urlOf(host), {
      method: "POST",
      headers: { ...headers, accept: accepted, "content-type": "application/json" },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "test", version: "0" } },
      }),
    });
    const sessionId = initialized.headers.get("mcp-session-id");
    expect(sessionId).not.toBeNull();
    await initialized.text();
    const notified = await fetch(urlOf(host), {
      method: "POST",
      headers: { ...headers, accept: accepted, "content-type": "application/json", "mcp-session-id": sessionId ?? "" },
      body: JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }),
    });
    expect(notified.ok).toBe(true);
    const sessionStream = await fetch(urlOf(host), {
      headers: { ...headers, accept: "text/event-stream", "mcp-session-id": sessionId ?? "" },
    });
    expect(sessionStream.ok).toBe(true);
    const stopped = host.stop();
    const reader = sessionStream.body?.getReader();
    const streamEnded = (async () => {
      try {
        while (!(await reader?.read())?.done) {
          // Reads until the stream ends.
        }
      } catch {
        // A stream cut by the host has ended too.
      }
      return true;
    })();
    const withinFiveSeconds = new Promise<false>((resolve) => setTimeout(() => resolve(false), 5_000).unref());
    expect(await Promise.race([streamEnded, withinFiveSeconds])).toBe(true);
    await stopped;
  });

  test("a request whose body never ends is cut once the wait for answers passes", async () => {
    const host = await served(echoToolbox());
    const entry = host.mcpServer(SERVER_NAME, undefined);
    const address = new URL(urlOf(host));
    const connection = connect(Number(address.port), address.hostname);
    await new Promise<void>((resolve) => connection.once("connect", () => resolve()));
    const closed = new Promise<void>((resolve) => connection.once("close", () => resolve()));
    connection.on("error", () => {});
    connection.resume();
    connection.write(
      `POST /mcp HTTP/1.1\r\nHost: ${address.host}\r\nAuthorization: Bearer ${bearerOf(entry)}\r\n` +
        "Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n" +
        'Content-Length: 1000\r\n\r\n{"jsonrpc"',
    );
    await new Promise((resolve) => setTimeout(resolve, 200));
    const stoppedAt = Date.now();
    const stopped = host.stop();
    const withinEightSeconds = new Promise<false>((resolve) => setTimeout(() => resolve(false), 8_000).unref());
    expect(await Promise.race([closed.then(() => true), withinEightSeconds])).toBe(true);
    expect(Date.now() - stoppedAt).toBeGreaterThanOrEqual(4_000);
    await stopped;
  }, 15_000);
});
