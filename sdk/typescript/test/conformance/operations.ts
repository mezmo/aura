// The case's operations, made on the TypeScript SDK.

import {
  AgentId,
  AgentName,
  Aura,
  BaseUrl,
  BearerToken,
  CancelReason,
  type CancelCause,
  ApprovalAnswer,
  CheckpointRef,
  ClaimToken,
  ClientTool,
  ClientToolCall,
  type ClientToolResult,
  ClientTools,
  type Clock,
  type Ending,
  endingText,
  NO_USAGE,
  type Reply,
  Conversation,
  DecisionId,
  DenialReason,
  EventId,
  EventType,
  EventTypes,
  ExtraHeader,
  History,
  IdempotencyKey,
  Instructions,
  LabelKey,
  ListingRetryPolicy,
  Labels,
  LabelValue,
  McpServer,
  McpServerName,
  McpServers,
  McpServerUrl,
  McpToolName,
  Message,
  MessageAuthor,
  type Position,
  Prompt,
  type Protocol,
  RunEvents,
  RunGroups,
  RunId,
  RunListing,
  type RuntimeEventFilter,
  type RuntimeEventType,
  RuntimeEventTypes,
  RunTimeout,
  SessionId,
  Sequence,
  SessionName,
  SessionTarget,
  StartRetryPolicy,
  StartRun,
  Tool,
  Toolbox,
  ToolCallId,
  ToolFailure,
  ToolName,
  ToolsVia,
  Webhook,
  WebhookUrl,
  webhook,
} from "../../src/index.js";
import { HostToken, ToolHost } from "../../src/hosted-tools.js";
import type { Case, Json, JsonObject } from "./case.js";
import * as render from "./render.js";

/** Runs a check that may refuse, and renders what it gives or the refusal. */
function result<T>(make: () => T, show: (value: T) => Json): Json {
  let value: T;
  try {
    value = make();
  } catch (thrown) {
    return render.error(thrown);
  }
  return render.ok(show(value));
}

async function resultOf<T>(make: () => Promise<T>, show: (value: T) => Json): Promise<Json> {
  let value: T;
  try {
    value = await make();
  } catch (thrown) {
    return render.error(thrown);
  }
  return render.ok(show(value));
}

function text(op: JsonObject, key: string): string {
  const value = op[key];
  if (typeof value !== "string") {
    throw new Error(`the operation needs \`${key}\` as text: ${JSON.stringify(op)}`);
  }
  return value;
}

function texts(value: Json | undefined): string[] {
  if (!Array.isArray(value)) {
    throw new Error(`not a list of text: ${JSON.stringify(value)}`);
  }
  return value.map((item) => {
    if (typeof item !== "string") {
      throw new Error(`not text: ${JSON.stringify(item)}`);
    }
    return item;
  });
}

/** A value the case gives, which the case means to be valid. */
function given<T>(make: () => T, what: string): T {
  try {
    return make();
  } catch (error) {
    throw new Error(`the case gives an invalid ${what}: ${String(error)}`);
  }
}

function eventTypes(value: Json | undefined): EventTypes {
  const [first, ...rest] = texts(value).map((name) => EventType.parse(name));
  if (first === undefined) {
    throw new Error("at least one event type");
  }
  return new EventTypes(first, ...rest);
}

/** A follow or the run watch, which can be told which event types to send. */
interface Filterable {
  include(types: EventTypes): unknown;
  skip(types: EventTypes): unknown;
}

/**
 * Makes the filter calls an operation names, in order: those its `filters`
 * list gives, or `include` and then `skip` when it gives them.
 */
function applyFilters(op: JsonObject, follow: Filterable): void {
  const call = (key: string, types: Json): void => {
    const parsed = given(() => eventTypes(types), "event types");
    if (key === "include") {
      follow.include(parsed);
    } else if (key === "skip") {
      follow.skip(parsed);
    } else {
      throw new Error(`a filter call is \`include\` or \`skip\`, not \`${key}\`: ${JSON.stringify(op)}`);
    }
  };
  const filters = op["filters"];
  if (filters === undefined) {
    for (const key of ["include", "skip"]) {
      if (op[key] !== undefined) {
        call(key, op[key]);
      }
    }
    return;
  }
  if (op["include"] !== undefined || op["skip"] !== undefined) {
    throw new Error(`an operation gives \`filters\` or \`include\` and \`skip\`, not both: ${JSON.stringify(op)}`);
  }
  if (!Array.isArray(filters)) {
    throw new Error("`filters` is a list");
  }
  for (const filter of filters) {
    const entries = Object.entries(filter as JsonObject);
    if (entries.length !== 1) {
      throw new Error(`a filter is one call and its types: ${JSON.stringify(filter)}`);
    }
    const [key, types] = entries[0]!;
    call(key, types as Json);
  }
}

function position(value: Json | undefined): Position {
  const spec = value as JsonObject;
  return {
    event: given(() => EventId.parse(text(spec, "id")), "event id"),
    sequence: given(() => Sequence.of(BigInt(spec["seq"] as number)), "sequence"),
  };
}

function labels(pairs: Json | undefined): Labels {
  const set = new Labels();
  for (const pair of pairs as [string, string][]) {
    set.insert(LabelKey.parse(pair[0]), LabelValue.parse(pair[1]));
  }
  return set;
}

function mcpServer(spec: JsonObject): McpServer {
  const server = new McpServer(McpServerName.parse(text(spec, "name")), McpServerUrl.parse(text(spec, "url")));
  for (const [name, value] of (spec["headers"] as [string, string][] | undefined) ?? []) {
    server.header(name, value);
  }
  if (spec["tools"] !== undefined) {
    const [first, ...rest] = texts(spec["tools"]).map((tool) => given(() => McpToolName.parse(tool), "MCP tool name"));
    if (first === undefined) {
      throw new Error("at least one tool");
    }
    server.tools(first, ...rest);
  }
  return server;
}

/**
 * Adds each client tool the specs give to the given set, in order, and stops
 * at the first one the set refuses.
 */
function insertClientTools(tools: ClientTools, specs: Json | undefined): void {
  for (const spec of specs as JsonObject[]) {
    const description = spec["description"];
    tools.insert(
      new ClientTool(
        given(() => ToolName.parse(text(spec, "name")), "tool name"),
        typeof description === "string" ? description : "",
        (spec["parameters"] as JsonObject | undefined) ?? {},
      ),
    );
  }
}

function clientToolCall(spec: JsonObject): ClientToolCall {
  return new ClientToolCall(
    given(() => ToolCallId.parse(text(spec, "id")), "tool call id"),
    given(() => ToolName.parse(text(spec, "tool")), "tool name"),
    text(spec, "arguments"),
  );
}

/** One run's client tool calls and the results the program gave them. */
function clientToolResults(specs: Json | undefined): ClientToolResult[] {
  return (specs as JsonObject[]).map((spec) => clientToolCall(spec["call"] as JsonObject).withResult(text(spec, "result")));
}

function messages(value: Json | undefined): History {
  const history = new History();
  for (const message of (value as JsonObject[] | undefined) ?? []) {
    if (typeof message["user"] === "string") {
      const author = message["author"];
      history.push(
        typeof author === "string"
          ? Message.userWithAuthor(given(() => MessageAuthor.parse(author), "message author"), message["user"])
          : Message.user(message["user"]),
      );
    } else if (typeof message["assistant"] === "string") {
      history.push(Message.assistant(message["assistant"]));
    } else if (message["client_tool_results"] !== undefined) {
      history.push(Message.clientToolResults(clientToolResults(message["client_tool_results"])));
    } else {
      throw new Error(`not a message this port reads yet: ${JSON.stringify(message)}`);
    }
  }
  return history;
}

function conversation(spec: JsonObject, earlierKey: string): Conversation {
  const prompt = given(() => Prompt.parse(text(spec, "prompt")), "prompt");
  const made = messages(spec[earlierKey]).prompt(prompt);
  if (typeof spec["prompt_author"] === "string") {
    const author = spec["prompt_author"];
    made.withPromptAuthor(given(() => MessageAuthor.parse(author), "prompt author"));
  }
  for (const results of (spec["client_tool_results"] as Json[] | undefined) ?? []) {
    made.withClientToolResults(clientToolResults(results));
  }
  return made;
}

/**
 * The start the spec gives. Throws the SDK's refusal of a start from the
 * session, which the operation renders as its result.
 */
function start(spec: JsonObject): StartRun {
  const made = new StartRun(conversation(spec, "messages"));
  if (spec["history_from_session"] === true) {
    made.historyFromSession();
  }
  const session = spec["session"] as JsonObject | undefined;
  if (session !== undefined) {
    if (typeof session["named"] === "string") {
      const name = session["named"];
      made.session(SessionTarget.named(given(() => SessionName.parse(name), "session name")));
    } else {
      const name = text(session, "named_for_agent");
      made.session(SessionTarget.namedForAgent(given(() => SessionName.parse(name), "session name")));
    }
  }
  if (typeof spec["agent"] === "string") {
    const agent = spec["agent"];
    made.agent(given(() => AgentName.parse(agent), "agent name"));
  }
  if (spec["liveness"] === "cancel" || spec["liveness"] === "continue") {
    made.liveness(spec["liveness"]);
  }
  if (typeof spec["timeout_secs"] === "number") {
    const seconds = spec["timeout_secs"];
    made.timeout(given(() => RunTimeout.fromSecs(seconds), "timeout"));
  }
  if (spec["labels"] !== undefined) {
    made.labels(given(() => labels(spec["labels"]), "set of labels"));
  }
  if (spec["when_busy"] === "refuse" || spec["when_busy"] === "queue") {
    made.whenBusy(spec["when_busy"]);
  }
  if (typeof spec["idempotency_key"] === "string") {
    const key = spec["idempotency_key"];
    made.idempotencyKey(given(() => IdempotencyKey.parse(key), "idempotency key"));
  }
  if (typeof spec["instructions"] === "string") {
    const instructions = spec["instructions"];
    made.instructions(given(() => Instructions.parse(instructions), "instructions"));
  }
  for (const hook of (spec["webhooks"] as JsonObject[] | undefined) ?? []) {
    made.webhook(
      new Webhook(
        given(() => WebhookUrl.parse(text(hook, "url")), "webhook URL"),
        given(() => eventTypes(hook["events"]), "event types"),
      ),
    );
  }
  for (const server of (spec["mcp_servers"] as JsonObject[] | undefined) ?? []) {
    given(() => made.mcpServer(given(() => mcpServer(server), "MCP server")), "MCP servers");
  }
  if (typeof spec["claim_token"] === "string") {
    const token = spec["claim_token"];
    made.claimToken(given(() => ClaimToken.parse(token), "claim token"));
  }
  if (spec["client_tools"] !== undefined) {
    made.clientTools(
      given(() => {
        const tools = new ClientTools();
        insertClientTools(tools, spec["client_tools"]);
        return tools;
      }, "set of client tools"),
    );
  }
  return made;
}

/** The runtime watch's filter an operation gives: its `include` types, its `skip` types, or every type when it gives neither. */
function runtimeEventFilter(op: JsonObject): RuntimeEventFilter {
  const types = (value: Json | undefined): RuntimeEventTypes => {
    const [first, ...rest] = texts(value) as RuntimeEventType[];
    if (first === undefined) {
      throw new Error("at least one runtime event type");
    }
    return new RuntimeEventTypes(first, ...rest);
  };
  if (op["include"] !== undefined && op["skip"] !== undefined) {
    throw new Error(`a runtime watch gives \`include\` or \`skip\`, not both: ${JSON.stringify(op)}`);
  }
  if (op["include"] !== undefined) {
    return { kind: "only", types: types(op["include"]) };
  }
  if (op["skip"] !== undefined) {
    return { kind: "allBut", types: types(op["skip"]) };
  }
  return { kind: "every" };
}

/** The deadline per try, first wait, longest wait and window a retry policy's spec gives, each in milliseconds. */
function retryPolicyTimes(spec: JsonObject) {
  const millis = (key: string): number => {
    const value = spec[key];
    if (typeof value !== "number") {
      throw new Error(`a retry policy needs \`${key}\` as a number: ${JSON.stringify(spec)}`);
    }
    return value;
  };
  return {
    deadlinePerTryMs: millis("deadline_per_try_ms"),
    firstWaitMs: millis("first_wait_ms"),
    longestWaitMs: millis("longest_wait_ms"),
    windowMs: millis("window_ms"),
  };
}

/**
 * The groups the op names: its labels, its group keys, and when given the
 * time the groups' first runs started since and the listing's retry policy.
 * Throws the SDK's refusal of them.
 */
function runGroups(op: JsonObject): RunGroups {
  const groups = RunGroups.of(
    labels(op["labels"]),
    texts(op["group_keys"]).map((key) => given(() => LabelKey.parse(key), "group key")),
  );
  const since = op["started_since_unix_ms"];
  if (since !== undefined) {
    if (typeof since !== "number") {
      throw new Error(`\`started_since_unix_ms\` is a number: ${JSON.stringify(op)}`);
    }
    groups.startedSince(new Date(since));
  }
  if (op["policy"] !== undefined) {
    groups.retryPolicy(ListingRetryPolicy.of(retryPolicyTimes(op["policy"] as JsonObject)));
  }
  return groups;
}

/** A toolbox of the tools the specs give, each answering every call with its `output`, or failing with its `failure` words. */
function toolbox(specs: Json | undefined): Toolbox<undefined> {
  const made = new Toolbox<undefined>();
  for (const spec of specs as JsonObject[]) {
    const failure = spec["failure"];
    const output = spec["output"];
    if (typeof failure !== "string" && output === undefined) {
      throw new Error(`a tool gives \`output\` or \`failure\`: ${JSON.stringify(spec)}`);
    }
    const description = spec["description"];
    made.insert(
      new Tool<undefined>(
        given(() => ToolName.parse(text(spec, "name")), "tool name"),
        typeof description === "string" ? description : "",
        (spec["parameters"] as JsonObject | undefined) ?? {},
        async () => {
          if (typeof failure === "string") {
            throw new ToolFailure(failure);
          }
          return output as Json;
        },
      ),
    );
  }
  return made;
}

/** The toolbox served on a host, as the spec gives it: the URL AURA would reach the host at, and its token. Nothing in a case calls the host. */
function toolHost(served: Toolbox<undefined>, spec: JsonObject): Promise<ToolHost<undefined>> {
  return ToolHost.serve(served, {
    listen: { host: "127.0.0.1", port: 0 },
    url: given(() => McpServerUrl.parse(text(spec, "url")), "host URL"),
    token: given(() => HostToken.parse(text(spec, "token")), "host token"),
  });
}

/**
 * The host's tools offered as the spec gives them, under its `server_name`:
 * every tool, or only the tools `only` names. Throws the SDK's refusal of
 * the names.
 */
function offerOnHost(host: ToolHost<undefined>, spec: JsonObject): ToolsVia<undefined> {
  let tools;
  if (spec["only"] === undefined) {
    tools = host.everyTool();
  } else {
    const [first, ...rest] = texts(spec["only"]).map((name) => given(() => McpToolName.parse(name), "MCP tool name"));
    if (first === undefined) {
      throw new Error("`only` names at least one tool");
    }
    tools = host.onlyTools(first, ...rest);
  }
  return ToolsVia.hostedServer(tools, given(() => McpServerName.parse(text(spec, "server_name")), "server name"));
}

/** Reads a stream's items until it ends or `take` are read. */
async function read<T>(stream: AsyncIterator<T>, take: number | undefined, show: (item: T) => Json) {
  const items: Json[] = [];
  for (;;) {
    if (take !== undefined && items.length >= take) {
      return { items, end: "taken" };
    }
    try {
      const next = await stream.next();
      if (next.done) {
        return { items, end: "ended" };
      }
      items.push(show(next.value));
    } catch (thrown) {
      items.push(render.error(thrown));
    }
  }
}

function cancelCause(value: Json | undefined): CancelCause {
  switch (value) {
    case "deadline":
    case "external":
    case "unclaimed":
    case "shutdown":
      return value;
    default:
      return { unknown: text(value as JsonObject, "unknown") };
  }
}

function ending(spec: JsonObject): Ending {
  const usage = NO_USAGE;
  if (spec["finished"] !== undefined) {
    return { kind: "finished", usage };
  }
  const cancelled = spec["cancelled"] as JsonObject | undefined;
  if (cancelled !== undefined) {
    const reason = cancelled["reason"];
    return {
      kind: "cancelled",
      cause: cancelCause(cancelled["cause"]),
      reason: typeof reason === "string" ? reason : undefined,
      usage,
    };
  }
  const failed = spec["failed"] as JsonObject | undefined;
  if (failed !== undefined) {
    return { kind: "failed", message: text(failed, "message"), usage };
  }
  const parked = spec["parked"] as JsonObject;
  return { kind: "parked", checkpoint: given(() => CheckpointRef.parse(text(parked, "checkpoint")), "checkpoint"), usage };
}

function reply(spec: JsonObject): Reply {
  const usage = NO_USAGE;
  const answered = spec["answered"] as JsonObject | undefined;
  if (answered !== undefined) {
    return { kind: "answered", text: text(answered, "text"), usage };
  }
  const cancelled = spec["cancelled"] as JsonObject | undefined;
  if (cancelled !== undefined) {
    const reason = cancelled["reason"];
    return {
      kind: "cancelled",
      cause: cancelCause(cancelled["cause"]),
      reason: typeof reason === "string" ? reason : undefined,
      partial: text(cancelled, "partial"),
      usage,
    };
  }
  const failed = spec["failed"] as JsonObject | undefined;
  if (failed !== undefined) {
    return { kind: "failed", message: text(failed, "message"), usage };
  }
  const clientToolCalls = spec["client_tool_calls"] as JsonObject | undefined;
  if (clientToolCalls !== undefined) {
    return {
      kind: "clientToolCalls",
      calls: (clientToolCalls["calls"] as JsonObject[]).map(clientToolCall),
      usage,
    };
  }
  return { kind: "parked", partial: text(spec["parked"] as JsonObject, "partial"), usage };
}

function item(pair: Json | undefined, index: number): string {
  const value = (pair as Json[])[index];
  if (typeof value !== "string") {
    throw new Error(`not a pair of text: ${JSON.stringify(pair)}`);
  }
  return value;
}

/** Prints a value every way it prints (B18, B19). */
function print(value: JsonObject): Json {
  if (typeof value["bearer_token"] === "string") {
    const token = value["bearer_token"];
    return render.printedForms(given(() => BearerToken.parse(token), "bearer token"));
  }
  if (typeof value["claim_token"] === "string") {
    const token = value["claim_token"];
    return render.printedForms(given(() => ClaimToken.parse(token), "claim token"));
  }
  if (value["extra_header"] !== undefined) {
    const header = value["extra_header"];
    return render.printedForms(given(() => ExtraHeader.of(item(header, 0), item(header, 1)), "extra header"));
  }
  if (typeof value["base_url"] === "string") {
    const url = value["base_url"];
    return render.printedForms(given(() => BaseUrl.parse(url), "base URL"));
  }
  if (typeof value["webhook_url"] === "string") {
    const url = value["webhook_url"];
    return render.printedForms(given(() => WebhookUrl.parse(url), "webhook URL"));
  }
  if (value["mcp_server"] !== undefined) {
    const spec = value["mcp_server"] as JsonObject;
    return render.printedForms(given(() => mcpServer(spec), "MCP server"));
  }
  if (typeof value["mcp_server_url"] === "string") {
    const url = value["mcp_server_url"];
    return render.printedForms(given(() => McpServerUrl.parse(url), "MCP server URL"));
  }
  if (value["ending"] !== undefined) {
    return { printed: [endingText(ending(value["ending"] as JsonObject))] };
  }
  throw new Error(`not a value the print operation knows: ${JSON.stringify(value)}`);
}

/** What `parse` makes of each type of value, and how a made value renders. */
const PARSERS: { [type: string]: (text: string) => { text: string } | object } = {
  RunId: RunId.parse,
  SessionId: SessionId.parse,
  EventId: EventId.parse,
  AgentId: AgentId.parse,
  AgentName: AgentName.parse,
  SessionName: SessionName.parse,
  ToolCallId: ToolCallId.parse,
  ToolName: ToolName.parse,
  CheckpointRef: CheckpointRef.parse,
  McpToolName: McpToolName.parse,
  McpServerName: McpServerName.parse,
  Prompt: Prompt.parse,
  Instructions: Instructions.parse,
  MessageAuthor: MessageAuthor.parse,
  CancelReason: CancelReason.parse,
  DecisionId: DecisionId.parse,
  DenialReason: DenialReason.parse,
  EventType: EventType.parse,
  LabelKey: LabelKey.parse,
  LabelValue: LabelValue.parse,
  IdempotencyKey: IdempotencyKey.parse,
  SessionNameFromSessionId: (given) => SessionName.fromSessionId(SessionId.parse(given)),
  SessionIdFromName: (given) => SessionId.fromName(SessionName.parse(given)),
};

/** Values whose print is B19's, which render as `made`. */
const MADE_ONLY: { [type: string]: (text: string) => unknown } = {
  McpServerUrl: McpServerUrl.parse,
  BaseUrl: BaseUrl.parse,
  WebhookUrl: WebhookUrl.parse,
  BearerToken: BearerToken.parse,
  ClaimToken: ClaimToken.parse,
};

function parse(op: JsonObject): Json {
  const type = text(op, "type");
  if (type === "RunTimeout") {
    return result(
      () => RunTimeout.fromSecs(op["seconds"] as number),
      (timeout) => timeout.seconds,
    );
  }
  const repeat = op["repeat"];
  const givenText = typeof repeat === "number" ? text(op, "text").repeat(repeat) : text(op, "text");
  const madeOnly = MADE_ONLY[type];
  if (madeOnly !== undefined) {
    return result(() => madeOnly(givenText), () => "made");
  }
  const parser = PARSERS[type];
  if (parser === undefined) {
    throw new Error(`not a type the parse operation knows yet: ${type}`);
  }
  return result(
    () => parser(givenText) as { text: string },
    (value) => (repeat === undefined ? value.text : "made"),
  );
}

/** The program a case runs: its client, made at its first call. */
export class Program {
  #client: { aura: Aura } | { refused: Json } | undefined;
  /** The tool hosts the case's operations serve, stopped when the case ends. */
  readonly #toolHosts: ToolHost<undefined>[] = [];

  constructor(
    private readonly spec: Case["client"],
    private readonly serverUrl: string,
    private readonly clock: Clock,
  ) {}

  #makeClient(): { aura: Aura } | { refused: Json } {
    try {
      const env = this.spec?.env;
      if (env !== undefined) {
        const variables: { [name: string]: string | undefined } = {};
        const url = "AURA_URL" in env ? env["AURA_URL"] : this.serverUrl;
        if (url !== null && url !== undefined) {
          variables["AURA_URL"] = url;
        }
        const token = env["AURA_TOKEN"];
        if (token !== null && token !== undefined) {
          variables["AURA_TOKEN"] = token;
        }
        return { aura: Aura.fromEnv(variables, this.clock) };
      }
      const builder = this.spec?.builder ?? {};
      const serverAddress = this.serverUrl.slice(this.serverUrl.indexOf("://") + 3);
      const url = typeof builder["url"] === "string" ? builder["url"].replace("{server}", serverAddress) : this.serverUrl;
      const made = Aura.builder(given(() => BaseUrl.parse(url), "base URL"));
      if (typeof builder["token"] === "string") {
        const token = builder["token"];
        made.bearerToken(given(() => BearerToken.parse(token), "bearer token"));
      }
      for (const [name, value] of (builder["headers"] as [string, string][] | undefined) ?? []) {
        made.header(given(() => ExtraHeader.of(name, value), "extra header"));
      }
      made.protocol(((builder["protocol"] as string | undefined) ?? "connect") as Protocol);
      if (typeof builder["unreachable_limit_ms"] === "number") {
        made.unreachableLimit(builder["unreachable_limit_ms"]);
      }
      made.clock(this.clock);
      return { aura: made.build() };
    } catch (thrown) {
      return { refused: render.error(thrown) };
    }
  }

  /** Stops every tool host the operations served. */
  async close(): Promise<void> {
    await Promise.all(this.#toolHosts.map((host) => host.stop()));
  }

  async #servedHost(spec: JsonObject, served: Toolbox<undefined>): Promise<ToolHost<undefined>> {
    const host = await toolHost(served, spec);
    this.#toolHosts.push(host);
    return host;
  }

  async run(op: JsonObject): Promise<Json> {
    const name = text(op, "op");
    switch (name) {
      case "parse":
        return parse(op);
      case "extra_header":
        return result(
          () => ExtraHeader.of(text(op, "name"), text(op, "value")),
          () => "made",
        );
      case "labels":
        return result(() => labels(op["pairs"]), render.labels);
      case "mcp_servers":
        return result(
          () => {
            const servers = new McpServers();
            for (const spec of op["servers"] as JsonObject[]) {
              servers.insert(mcpServer(spec));
            }
            return servers;
          },
          () => "made",
        );
      case "client_tools": {
        const tools = new ClientTools();
        try {
          insertClientTools(tools, op["tools"]);
        } catch (thrown) {
          return { ...(render.error(thrown) as JsonObject), tools: render.clientTools(tools) };
        }
        return render.ok(render.clientTools(tools));
      }
      case "build_history": {
        const history = messages(op["messages"]);
        const turns = op["newest_turns"];
        return render.ok(render.history(typeof turns === "number" ? history.newestTurns(turns) : history));
      }
      case "record":
        return render.ok(render.history(conversation(op, "earlier").record(reply(op["reply"] as JsonObject))));
      case "print":
        return print(op["value"] as JsonObject);
      case "webhook_parse":
        return result(() => webhook.parse(text(op, "body")), render.delivery);
      default:
        return this.#call(name, op);
    }
  }

  async #call(name: string, op: JsonObject): Promise<Json> {
    this.#client ??= this.#makeClient();
    if ("refused" in this.#client) {
      return this.#client.refused;
    }
    const aura = this.#client.aura;
    const take = typeof op["take"] === "number" ? op["take"] : undefined;
    switch (name) {
      case "start_run": {
        let made: StartRun;
        try {
          made = start(op["start"] as JsonObject);
          const hosted = op["hosted"] as JsonObject | undefined;
          if (hosted !== undefined) {
            const host = await this.#servedHost(hosted, toolbox(hosted["toolbox"]));
            made = offerOnHost(host, hosted).offerTo(made, undefined);
          }
        } catch (thrown) {
          return render.error(thrown);
        }
        return resultOf(() => aura.startRun(made), render.startOutcome);
      }
      case "start_run_with_retries": {
        let made: StartRun;
        let policy: StartRetryPolicy;
        try {
          made = start(op["start"] as JsonObject);
          const spec = op["policy"] as JsonObject | undefined;
          policy = spec === undefined ? StartRetryPolicy.default() : StartRetryPolicy.of(retryPolicyTimes(spec));
        } catch (thrown) {
          return render.error(thrown);
        }
        const key = given(() => IdempotencyKey.parse(text(op, "key")), "idempotency key");
        return resultOf(() => aura.startRunWithRetries(made, key, policy), render.startOutcome);
      }
      case "answer_in_rounds": {
        let made: StartRun;
        let tools: ToolsVia<undefined>;
        try {
          made = start(op["start"] as JsonObject);
          const hosted = op["hosted"] as JsonObject | undefined;
          tools =
            hosted === undefined
              ? ToolsVia.clientTools(toolbox(op["toolbox"]))
              : offerOnHost(await this.#servedHost(hosted, toolbox(op["toolbox"])), hosted);
        } catch (thrown) {
          return render.error(thrown);
        }
        const mostRuns = op["most_runs"];
        if (typeof mostRuns !== "number") {
          throw new Error(`\`most_runs\` is a number above zero: ${JSON.stringify(op)}`);
        }
        const rounds = aura.answerInRounds(made, tools, undefined, mostRuns);
        if (op["policy"] !== undefined) {
          const spec = op["policy"] as JsonObject;
          rounds.retryPolicy(given(() => StartRetryPolicy.of(retryPolicyTimes(spec)), "retry policy"));
        }
        if (typeof op["first_round"] === "number") {
          rounds.firstRound(op["first_round"]);
        }
        const failingRound = op["program_fails_in_round"];
        const runs: Json[] = [];
        const answered = await resultOf(
          () =>
            rounds.reply((runOfRound) => {
              runs.push(render.runOfRound(runOfRound));
              if (runOfRound.round === failingRound) {
                throw new Error("the program's own work failed");
              }
            }),
          render.lastReply,
        );
        return { ...(answered as JsonObject), runs };
      }
      case "newest_run_of_each_group": {
        let groups: RunGroups;
        try {
          groups = runGroups(op);
        } catch (thrown) {
          return render.error(thrown);
        }
        return resultOf(() => aura.newestRunOfEachGroup(groups), render.newestRuns);
      }
      case "watch_runtime": {
        const watch = aura.watchRuntime(runtimeEventFilter(op));
        const { items, end } = await read(watch, take, render.runtimeActivity);
        await watch.return();
        return { items, end };
      }
      case "start_and_reply": {
        let made: StartRun;
        try {
          made = start(op["start"] as JsonObject);
        } catch (thrown) {
          return render.error(thrown);
        }
        return render.replyOutcome(await aura.startAndReply(made));
      }
      case "runs_with_labels": {
        let pairs: Labels;
        try {
          pairs = labels(op["labels"]);
        } catch (thrown) {
          return render.error(thrown);
        }
        return resultOf(() => aura.runsWithLabels(pairs), (runs) => runs.map((run) => render.summary(run.summary)));
      }
      case "runs": {
        const listing = new RunListing();
        if (op["agent"] !== undefined) {
          listing.agent(given(() => AgentName.parse(text(op, "agent")), "agent"));
        }
        return resultOf(() => aura.runs(listing), (runs) => runs.map((run) => render.summary(run.summary)));
      }
      case "follow":
      case "resume": {
        const run = given(() => RunId.parse(text(op, "run")), "run id");
        const after = op["after"] === undefined ? undefined : position(op["after"]);
        let events: RunEvents;
        if (name === "resume") {
          events = aura.resume({ run, after }).events();
        } else {
          const follow = aura.followRun(run);
          if (after !== undefined) {
            follow.after(after);
          }
          applyFilters(op, follow);
          events = follow.events();
        }
        const { items, end } = await read(events, take, render.runEvent);
        await events.return();
        return { items, end, resume_point: render.resumePoint(events.resumePoint()) };
      }
      case "reply": {
        const follow = aura.followRun(given(() => RunId.parse(text(op, "run")), "run id"));
        if (op["after"] !== undefined) {
          follow.after(position(op["after"]));
        }
        if (op["include"] !== undefined) {
          follow.include(given(() => eventTypes(op["include"]), "event types"));
        }
        return resultOf(() => follow.reply(), render.reply);
      }
      case "cancel": {
        const run = given(() => RunId.parse(text(op, "run")), "run id");
        const reason = given(() => CancelReason.parse(text(op, "reason")), "cancel reason");
        return resultOf(() => aura.cancelRun(run, reason), render.cancelOutcome);
      }
      case "answer_approval": {
        const decision = given(() => DecisionId.parse(text(op, "decision")), "decision id");
        let answer: ApprovalAnswer;
        if (op["allow"] === true) {
          answer = ApprovalAnswer.allow();
        } else {
          const deny = op["deny"] as JsonObject | undefined;
          if (deny === undefined) {
            throw new Error(`an answer allows or denies: ${JSON.stringify(op)}`);
          }
          const reason = deny["reason"];
          answer = ApprovalAnswer.deny(
            typeof reason === "string" ? given(() => DenialReason.parse(reason), "denial reason") : undefined,
          );
        }
        const startSpec = op["start"] as JsonObject | undefined;
        if (startSpec !== undefined) {
          let started;
          try {
            started = await aura.startRun(start(startSpec));
          } catch (thrown) {
            return render.error(thrown);
          }
          return resultOf(() => started.run.answerApproval(decision, answer), () => "answered");
        }
        const run = given(() => RunId.parse(text(op, "run")), "run id");
        return resultOf(() => aura.answerApproval(run, decision, answer), () => "answered");
      }
      case "follow_session": {
        const follow = aura.followSession(given(() => SessionId.parse(text(op, "session")), "session id"));
        if (op["after"] !== undefined) {
          follow.after(position(op["after"]));
        }
        const claim = op["claim"];
        if (claim === true) {
          follow.claim();
        } else if (typeof claim === "string") {
          follow.claimWithToken(given(() => ClaimToken.parse(claim), "claim token"));
        }
        if (op["presence"] === true) {
          follow.presence();
        }
        applyFilters(op, follow);
        const events = follow.events();
        const { items, end } = await read(events, take, render.sessionEvent);
        const at = events.position;
        const token = events.claimToken;
        await events.return();
        return {
          items,
          end,
          position: at === undefined ? null : render.position(at),
          claim_token: token === undefined ? null : token.hyphenated(),
        };
      }
      case "watch_sessions": {
        const watch = aura.watchSessions();
        const { items, end } = await read(watch, take, render.sessions);
        await watch.return();
        return { items, end };
      }
      case "watch_runs": {
        const watchRuns = aura.watchRuns();
        applyFilters(op, watchRuns);
        const watch = watchRuns.events();
        const { items, end } = await read(watch, take, render.runActivity);
        await watch.return();
        return { items, end };
      }
      case "history": {
        const session = given(() => SessionId.parse(text(op, "session")), "session id");
        return resultOf(() => aura.history(session), render.history);
      }
      default:
        throw new Error(`an operation this port does not run yet: ${name}`);
    }
  }
}
