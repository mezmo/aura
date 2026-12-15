// A toolbox served as an MCP server over streamable HTTP, for runs that
// reach their tools there (B36.7 to B36.15). Node alone serves it, so it is
// `@mezmo/aura-sdk/hosted-tools`, apart from the rest of the SDK, which
// runs on `fetch`.

import { randomUUID, timingSafeEqual } from "node:crypto";
import { createServer, type IncomingHttpHeaders, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { ListenOptions } from "node:net";
import { Server as McpProtocolServer } from "@modelcontextprotocol/sdk/server/index.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";
import {
  CallToolRequestSchema,
  type CallToolResult,
  ListToolsRequestSchema,
  type ListToolsResult,
} from "@modelcontextprotocol/sdk/types.js";
import type { JsonObject, JsonValue } from "@bufbuild/protobuf";
import { HostedToolsError, HostTokenError, ToolContextError } from "./errors.js";
import { McpServer, type McpServerName, type McpServerUrl, McpToolName, secretHeaderEntries } from "./mcp.js";
import {
  type FailedCall,
  failedCallWords,
  jsonText,
  NO_RUN_VALUES,
  type ToolContext,
  type Toolbox,
  toolCallOf,
  ToolFailure,
  type ToolsOfHost,
} from "./tools.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/** The path the host answers MCP on. */
const MCP_PATH = "/mcp";

/** How long a stopped host waits for the answers to requests it took before it ends its MCP sessions. */
const LONGEST_WAIT_FOR_ANSWERS_MS = 5_000;

/** How long a request still open at the end gets for its 503 to be sent, before its connection is cut. */
const LONGEST_WAIT_FOR_LAST_ANSWERS_MS = 100;

let secretOfToken: (token: HostToken) => string;
/** A run's entry's headers: the run's values, then the host's bearer token in `Authorization`. */
let entryHeadersOf: <C>(host: ToolHost<C>, runValues: C) => [string, string][];
let hostedToolsOf: <C>(host: ToolHost<C>, names: readonly McpToolName[] | undefined) => HostedTools<C>;

/**
 * The secret every request to a host carries as a bearer token: visible
 * ASCII, not empty (B36.8). It prints as `<redacted>` (B36.12).
 */
export class HostToken {
  readonly #secret: string;

  static {
    secretOfToken = (token) => token.#secret;
  }

  private constructor(secret: string) {
    this.#secret = secret;
  }

  /**
   * A token the program keeps: visible ASCII with no space, so it reads back
   * whole after `Bearer `, and not empty (B36.8).
   */
  static parse(secret: string): HostToken {
    if (secret === "") {
      throw HostTokenError.empty();
    }
    if (!/^[\x21-\x7e]+$/.test(secret)) {
      throw HostTokenError.notVisibleAscii();
    }
    return new HostToken(secret);
  }

  /** A new random token: the 32 hex digits of a version 4 UUID (B36.8). */
  static random(): HostToken {
    return new HostToken(randomUUID().replaceAll("-", ""));
  }

  /** The token as text, the one way to write it out, for a program that keeps it to serve its host with again. */
  secretText(): string {
    return this.#secret;
  }

  toString(): string {
    return "<redacted>";
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return this.toString();
  }
}

/**
 * Whether the request's `Authorization` carries the token, compared in time
 * that does not depend on where the two first differ (B36.8).
 */
function tokenCarriedBy(token: HostToken, headers: IncomingHttpHeaders): boolean {
  const authorization = headers.authorization;
  if (authorization === undefined || !authorization.startsWith("Bearer ")) {
    return false;
  }
  const given = Buffer.from(authorization.slice("Bearer ".length));
  const wanted = Buffer.from(secretOfToken(token));
  return given.length === wanted.length && timingSafeEqual(given, wanted);
}

/** Where the host listens, the URL AURA reaches its `/mcp` at, and its token. */
export interface ToolHostOptions {
  /** Where the host listens, as `net.Server.listen` takes it, such as `{ port: 8090 }`. */
  readonly listen: ListenOptions;
  /** The URL AURA reaches the host's `/mcp` at, such as `http://tools.internal:8090/mcp`, which each run's entry names. */
  readonly url: McpServerUrl;
  readonly token: HostToken;
}

/**
 * A toolbox served as an MCP server over streamable HTTP at `/mcp`, and the
 * bearer token every request to it carries (B36.7, B36.8).
 */
export class ToolHost<C> {
  readonly #toolbox: Toolbox<C>;
  readonly #runValues: ToolContext<C>;
  readonly #url: McpServerUrl;
  readonly #token: HostToken;
  readonly #server: Server;
  /** Each open MCP session's transport, by the session's id. */
  readonly #sessions = new Map<string, StreamableHTTPServerTransport>();
  /** Every request the host took whose answer has not ended. */
  readonly #openRequests = new Set<ServerResponse>();
  /** The answers to the `POST`s the host took, each settled once its answer has been sent or dropped. */
  readonly #answersBeingSent = new Set<Promise<void>>();
  readonly #hostStopped = new AbortController();
  #stopping: Promise<void> | undefined;

  static {
    entryHeadersOf = (host, runValues) => [
      ...secretHeaderEntries(host.#runValues.toHeaders(runValues)),
      ["authorization", `Bearer ${secretOfToken(host.#token)}`],
    ];
  }

  private constructor(toolbox: Toolbox<C>, runValues: ToolContext<C>, options: ToolHostOptions) {
    this.#toolbox = toolbox;
    this.#runValues = runValues;
    this.#url = options.url;
    this.#token = options.token;
    this.#server = createServer((request, response) => {
      void this.#answer(request, response);
    });
  }

  /**
   * Serves the toolbox until the host is stopped, and resolves once it
   * listens (B36.7). Each call's run values are read from its headers with
   * the given `runValues`. Without it, the tools take none.
   *
   * Every request carries the given token as a bearer token. A program that
   * serves its host again after a restart with the token it kept answers the
   * calls of runs started before the restart (B36.9).
   */
  static serve(toolbox: Toolbox<undefined>, options: ToolHostOptions): Promise<ToolHost<undefined>>;
  static serve<C>(
    toolbox: Toolbox<C>,
    options: ToolHostOptions & { readonly runValues: ToolContext<C> },
  ): Promise<ToolHost<C>>;
  static async serve<C>(
    toolbox: Toolbox<C>,
    options: ToolHostOptions & { readonly runValues?: ToolContext<C> },
  ): Promise<ToolHost<C>> {
    const host = new ToolHost(toolbox, options.runValues ?? (NO_RUN_VALUES as ToolContext<C>), options);
    await new Promise<void>((resolve, reject) => {
      host.#server.once("error", reject);
      host.#server.listen(options.listen, () => {
        host.#server.off("error", reject);
        resolve();
      });
    });
    return host;
  }

  get toolbox(): Toolbox<C> {
    return this.#toolbox;
  }

  /** The URL AURA reaches the server at. */
  get url(): McpServerUrl {
    return this.#url;
  }

  /** Every tool the host serves, to offer a run (B36.13). */
  everyTool(): HostedTools<C> {
    return hostedToolsOf(this, undefined);
  }

  /**
   * Only the named tools of the host, to offer a run (B36.14). A name the host
   * does not serve refuses the whole set, naming the first such name as the
   * names sort by their text, so no offer names a tool the host would not
   * call (B36.15).
   */
  onlyTools(first: McpToolName, ...rest: McpToolName[]): HostedTools<C> {
    const names = [...new Map([first, ...rest].map((name) => [name.text, name])).values()].sort((left, right) =>
      left.text < right.text ? -1 : left.text > right.text ? 1 : 0,
    );
    const notServed = names.find((name) => toolCallOf(this.#toolbox, name.text) === undefined);
    if (notServed !== undefined) {
      throw HostedToolsError.notServed(notServed.text);
    }
    return hostedToolsOf(this, names);
  }

  /**
   * One run's entry for this server, under the given name on the run,
   * offering every tool the host serves: the entry `HostedTools.mcpServer`
   * gives for `everyTool` (B36.9).
   */
  mcpServer(name: McpServerName, runValues: C): McpServer {
    return this.everyTool().mcpServer(name, runValues);
  }

  /**
   * Stops the host, and resolves once it has stopped (B36.11). It takes no
   * more requests: an idle connection closes at once, and a request that
   * reaches it after the stop gets 503 and is not run. A tool call still
   * running ends at once with a tool error, and its signal aborts. The host
   * then waits at most 5s for the answers to the requests it took, the
   * stopped calls' errors among them, so their callers read them, and ends
   * its open MCP sessions. A request still open then gets 503, and an answer
   * still being sent ends with an error, which closes its connection.
   */
  stop(): Promise<void> {
    this.#stopping ??= this.#stop();
    return this.#stopping;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.stop();
  }

  async #stop(): Promise<void> {
    this.#hostStopped.abort();
    const closed = new Promise<void>((resolve) => this.#server.close(() => resolve()));
    this.#server.closeIdleConnections();
    // An answer a client never reads is given up after the wait.
    await settledWithin([...this.#answersBeingSent], LONGEST_WAIT_FOR_ANSWERS_MS);
    await Promise.allSettled([...this.#sessions.values()].map((transport) => transport.close()));
    const lastAnswers: Promise<void>[] = [];
    for (const response of this.#openRequests) {
      if (!response.headersSent) {
        lastAnswers.push(new Promise((resolve) => response.writeHead(503, { connection: "close" }).end(resolve)));
      }
    }
    await settledWithin(lastAnswers, LONGEST_WAIT_FOR_LAST_ANSWERS_MS);
    this.#server.closeAllConnections();
    await closed;
  }

  /**
   * Answers one request: 401 without the host's token, before its body is
   * read, then 503 once the host has stopped, and otherwise MCP at `/mcp`
   * (B36.8, B36.11).
   */
  async #answer(request: IncomingMessage, response: ServerResponse): Promise<void> {
    if (!tokenCarriedBy(this.#token, request.headers)) {
      response.writeHead(401, { connection: "close" }).end();
      return;
    }
    if (this.#hostStopped.signal.aborted) {
      response.writeHead(503, { connection: "close" }).end();
      return;
    }
    if (new URL(request.url ?? "/", "http://host").pathname !== MCP_PATH) {
      response.writeHead(404).end();
      return;
    }
    this.#openRequests.add(response);
    let answerSent: (() => void) | undefined;
    if (request.method === "POST") {
      const answer = new Promise<void>((resolve) => {
        answerSent = resolve;
      });
      this.#answersBeingSent.add(answer);
      void answer.then(() => this.#answersBeingSent.delete(answer));
    }
    response.once("close", () => {
      this.#openRequests.delete(response);
      answerSent?.();
    });
    try {
      await this.#answerMcp(request, response);
    } catch {
      if (!response.headersSent) {
        response.writeHead(500).end();
      }
    }
  }

  /**
   * Hands the request to its MCP session's transport, or for a request that
   * names no session, to a new session's, which an `initialize` opens.
   */
  async #answerMcp(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const sessionId = request.headers["mcp-session-id"];
    if (typeof sessionId === "string") {
      const transport = this.#sessions.get(sessionId);
      if (transport === undefined) {
        response
          .writeHead(404, { "content-type": "application/json" })
          .end(JSON.stringify({ jsonrpc: "2.0", error: { code: -32001, message: "Session not found" }, id: null }));
        return;
      }
      await transport.handleRequest(request, response);
      return;
    }
    const transport: StreamableHTTPServerTransport = new StreamableHTTPServerTransport({
      sessionIdGenerator: () => randomUUID(),
      onsessioninitialized: (id) => {
        this.#sessions.set(id, transport);
      },
    });
    transport.onclose = () => {
      if (transport.sessionId !== undefined) {
        this.#sessions.delete(transport.sessionId);
      }
    };
    await this.#mcpProtocolServer().connect(transport);
    await transport.handleRequest(request, response);
    if (transport.sessionId === undefined) {
      // The request opened no session, so nothing will reach this transport again.
      await transport.close();
    }
  }

  /** The toolbox as one MCP session's server answers it. */
  #mcpProtocolServer(): McpProtocolServer {
    const server = new McpProtocolServer(
      { name: "@mezmo/aura-sdk", version: "0.0.0" },
      { capabilities: { tools: {} } },
    );
    server.setRequestHandler(ListToolsRequestSchema, () => this.#listTools());
    server.setRequestHandler(CallToolRequestSchema, (request, extra) =>
      this.#callTool(
        request.params.name,
        (request.params.arguments ?? {}) as JsonObject,
        extra.requestInfo?.headers ?? {},
        extra.signal,
      ),
    );
    return server;
  }

  /** The toolbox's tools with their names, descriptions and schemas (B36.7). */
  #listTools(): ListToolsResult {
    return {
      tools: this.#toolbox
        .clientTools()
        .values()
        .map((tool) => ({
          name: tool.name.text,
          description: tool.description,
          inputSchema: tool.parameters as ListToolsResult["tools"][number]["inputSchema"],
        })),
    };
  }

  /**
   * Calls the tool with the run's values read from the call's headers
   * (B36.6). A call that gives no output is a tool error in the words of its
   * failure, which AURA hands the model, never a protocol error (B36.5). A
   * call still running when the host stops ends as such a tool error, so the
   * host's stop waits on no call (B36.11).
   */
  async #callTool(
    tool: string,
    args: JsonObject,
    callHeaders: { [name: string]: string | string[] | undefined },
    callStopped: AbortSignal,
  ): Promise<CallToolResult> {
    const outcome = await this.#outcomeOf(tool, args, callHeaders, callStopped);
    return outcome.kind === "output"
      ? { content: [{ type: "text", text: jsonText(outcome.output) }], isError: false }
      : { content: [{ type: "text", text: failedCallWords(outcome.failed, tool) }], isError: true };
  }

  async #outcomeOf(
    tool: string,
    args: JsonObject,
    callHeaders: { [name: string]: string | string[] | undefined },
    callStopped: AbortSignal,
  ): Promise<{ kind: "output"; output: JsonValue } | { kind: "failed"; failed: FailedCall }> {
    const toolCall = toolCallOf(this.#toolbox, tool);
    if (toolCall === undefined) {
      return { kind: "failed", failed: { kind: "noSuchTool" } };
    }
    let runValues: C;
    try {
      runValues = this.#runValues.fromHeaders(headersFrom(callHeaders));
    } catch (error) {
      if (error instanceof ToolContextError) {
        return { kind: "failed", failed: { kind: "noRunValues", error } };
      }
      throw error;
    }
    const hostStopped = this.#hostStopped.signal;
    const stop = whenAborted(hostStopped);
    try {
      const output = await Promise.race([
        toolCall(runValues, args, AbortSignal.any([hostStopped, callStopped])),
        stop.aborted,
      ]);
      return output === HOST_STOPPED ? { kind: "failed", failed: { kind: "hostStopped" } } : { kind: "output", output };
    } catch (thrown) {
      if (thrown instanceof ToolFailure) {
        return { kind: "failed", failed: { kind: "failed", failure: thrown } };
      }
      throw thrown;
    } finally {
      stop.forget();
    }
  }

  /** Its URL as it prints (B19.3), its token as `<redacted>`, and its tools' names (B36.12). */
  toString(): string {
    return `ToolHost(${String(this.#url)}, token: ${String(this.#token)}, ${String(this.#toolbox)})`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}

/**
 * Tools of one host that a run is offered: every tool the host serves, or
 * some of them, each one a tool it serves (B36.13, B36.14).
 */
export class HostedTools<C> implements ToolsOfHost<C> {
  /** The names offered, sorted, or none for every tool. */
  readonly #names: readonly McpToolName[] | undefined;

  static {
    hostedToolsOf = (host, names) => new HostedTools(host, names);
  }

  private constructor(
    readonly host: ToolHost<C>,
    names: readonly McpToolName[] | undefined,
  ) {
    this.#names = names;
  }

  get toolbox(): Toolbox<C> {
    return this.host.toolbox;
  }

  /**
   * One run's entry for the host's server, under the given name on the run:
   * the host's URL, its bearer token in `Authorization`, the run's values as
   * headers, and the names of the tools offered (B36.9). AURA sends the
   * headers back on each of the run's calls. A value header named
   * `authorization` gives way to the bearer token. Throws the refusal of a
   * header the entry cannot carry.
   */
  mcpServer(name: McpServerName, runValues: C): McpServer {
    const server = new McpServer(name, this.host.url);
    for (const [header, value] of entryHeadersOf(this.host, runValues)) {
      server.header(header, value);
    }
    const [first, ...rest] =
      this.#names ??
      this.host.toolbox
        .clientTools()
        .values()
        .map((tool) => McpToolName.parse(tool.name.text));
    return first === undefined ? server : server.tools(first, ...rest);
  }

  /** Its host as it prints, and the names offered (B36.12). */
  toString(): string {
    const names = this.#names === undefined ? "every tool" : this.#names.map((name) => name.text).join(", ");
    return `HostedTools(${String(this.host)}, ${names})`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}

const HOST_STOPPED: unique symbol = Symbol("the host stopped");

/** A promise of the signal's abort, and a way to stop listening for it. */
function whenAborted(signal: AbortSignal): { aborted: Promise<typeof HOST_STOPPED>; forget: () => void } {
  let forget = () => {};
  const aborted = new Promise<typeof HOST_STOPPED>((resolve) => {
    if (signal.aborted) {
      resolve(HOST_STOPPED);
      return;
    }
    const onAbort = () => resolve(HOST_STOPPED);
    signal.addEventListener("abort", onAbort, { once: true });
    forget = () => signal.removeEventListener("abort", onAbort);
  });
  return { aborted, forget };
}

/** Waits until every promise settles, or the given milliseconds pass. */
async function settledWithin(promises: readonly Promise<unknown>[], ms: number): Promise<void> {
  let timer: NodeJS.Timeout | undefined;
  await Promise.race([
    Promise.allSettled(promises),
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, ms);
    }),
  ]);
  clearTimeout(timer);
}

/** A call's headers, as MCP hands them over, as the `Headers` a program's `ToolContext` reads. */
function headersFrom(callHeaders: { [name: string]: string | string[] | undefined }): Headers {
  const headers = new Headers();
  for (const [name, value] of Object.entries(callHeaders)) {
    for (const each of Array.isArray(value) ? value : value === undefined ? [] : [value]) {
      headers.append(name, each);
    }
  }
  return headers;
}
