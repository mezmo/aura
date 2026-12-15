// Tools a program defines once and offers a run either way AURA takes them:
// as client tools the program answers itself, or on an MCP server the
// program hosts, from `@mezmo/aura-sdk/hosted-tools` (B36).

import type { JsonObject, JsonValue } from "@bufbuild/protobuf";
import {
  HeaderNameError,
  HeaderValueError,
  McpServersError,
  ToolboxError,
  type ToolContextError,
  ToolOfferError,
} from "./errors.js";
import { ClientTool, type ClientToolCall, type ClientToolResult, ClientTools } from "./client-tools.js";
import type { ToolName } from "./ids.js";
import { type McpServer, type McpServerName, SecretHeaders } from "./mcp.js";
import type { StartRun } from "./start.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/** What AURA puts before an MCP tool's error where the model reads it. */
const TOOL_ERROR_PREFIX = "Tool returned an error: ";

/** Why a tool gave no output, in the plain words the model reads. A tool's call throws it. */
export class ToolFailure extends Error {
  constructor(readonly words: string) {
    super(words);
    Object.defineProperty(this, "name", { value: "ToolFailure", enumerable: false });
  }
}

/**
 * A tool's call: the values of the run that calls it and the call's
 * arguments in, the call's output out. A call that fails throws a
 * `ToolFailure`, whose words the model reads. The signal aborts once the
 * call's answer is no longer wanted, as when the tools' host stops.
 */
export type ToolCall<C> = (runValues: C, args: JsonValue, signal: AbortSignal) => Promise<JsonValue>;

/**
 * How the values of a run, the program's own type `C`, travel on a hosted
 * call: written as headers on the run's entry for the host's server, and
 * read back from each call's headers (B36.6).
 */
export interface ToolContext<C> {
  /** The run's values as headers. */
  toHeaders(runValues: C): SecretHeaders;
  /**
   * The run's values read back from the headers of one of its calls.
   * Throws a `ToolContextError` naming the header that is missing or
   * unreadable, never its value.
   */
  fromHeaders(headers: Headers): C;
}

/** For tools that need no values of their run: it writes no headers and reads from any (B36.6). */
export const NO_RUN_VALUES: ToolContext<undefined> = {
  toHeaders: () => new SecretHeaders(),
  fromHeaders: () => undefined,
};

/**
 * A tool a program defines once: its name, what it does, the JSON Schema of
 * its arguments, and its call (B36.1).
 */
export class Tool<C> {
  readonly definition: ClientTool;

  constructor(
    name: ToolName,
    description: string,
    /** The JSON Schema of the tool's arguments. */
    parameters: JsonObject,
    readonly call: ToolCall<C>,
  ) {
    this.definition = new ClientTool(name, description, parameters);
  }

  get name(): ToolName {
    return this.definition.name;
  }

  toString(): string {
    return `Tool(${this.name.text})`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}

let callOfTool: <C>(toolbox: Toolbox<C>, tool: string) => ToolCall<C> | undefined;

/** The tools a program offers its runs: no name twice, in the order they were added (B36.2). */
export class Toolbox<C> {
  readonly #definitions = new ClientTools();
  readonly #calls = new Map<string, ToolCall<C>>();

  static {
    callOfTool = (toolbox, tool) => toolbox.#calls.get(tool);
  }

  /** Adds a tool, or refuses it and leaves the toolbox as it was (B36.2). */
  insert(tool: Tool<C>): void {
    if (this.#calls.has(tool.name.text)) {
      throw ToolboxError.duplicateName(tool.name.text);
    }
    this.#definitions.insert(tool.definition);
    this.#calls.set(tool.name.text, tool.call);
  }

  /** The tools as a start offers them to run as client tools (B36.3). */
  clientTools(): ClientTools {
    const tools = new ClientTools();
    for (const tool of this.#definitions.values()) {
      tools.insert(tool);
    }
    return tools;
  }

  /**
   * Answers one run's client tool calls, in the order the run made them
   * (B36.3). Each call's output is its result, written as JSON text. A call
   * that gives no output is answered with the words of its failure (B36.4),
   * after the words AURA puts before an MCP tool's error, so the model reads
   * a failed call alike whichever way the tool was offered (B36.5). An error
   * a tool throws that is not a `ToolFailure` is the program's own, and
   * rejects the answer.
   */
  async answer(runValues: C, calls: readonly ClientToolCall[]): Promise<ClientToolResult[]> {
    const results: ClientToolResult[] = [];
    for (const call of calls) {
      const outcome = await this.#outcomeOf(runValues, call);
      const result =
        outcome.kind === "output"
          ? jsonText(outcome.output)
          : `${TOOL_ERROR_PREFIX}${failedCallWords(outcome.failed, call.tool.text)}`;
      results.push(call.withResult(result));
    }
    return results;
  }

  async #outcomeOf(
    runValues: C,
    call: ClientToolCall,
  ): Promise<{ kind: "output"; output: JsonValue } | { kind: "failed"; failed: FailedCall }> {
    const toolCall = this.#calls.get(call.tool.text);
    if (toolCall === undefined) {
      return { kind: "failed", failed: { kind: "noSuchTool" } };
    }
    let args: JsonValue;
    try {
      args = JSON.parse(call.arguments) as JsonValue;
    } catch (error) {
      return { kind: "failed", failed: { kind: "argumentsNotJson", position: jsonErrorPosition(error) } };
    }
    try {
      return { kind: "output", output: await toolCall(runValues, args, new AbortController().signal) };
    } catch (thrown) {
      if (thrown instanceof ToolFailure) {
        return { kind: "failed", failed: { kind: "failed", failure: thrown } };
      }
      throw thrown;
    }
  }

  toString(): string {
    return `Toolbox[${this.#definitions
      .values()
      .map((tool) => tool.name.text)
      .join(", ")}]`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}

/** The call of the toolbox's tool of the given name, if it holds one. Inside the SDK alone. */
export function toolCallOf<C>(toolbox: Toolbox<C>, tool: string): ToolCall<C> | undefined {
  return callOfTool(toolbox, tool);
}

/** A tool's output as the JSON text the model reads. */
export function jsonText(output: JsonValue): string {
  return JSON.stringify(output) ?? "null";
}

/**
 * Where the platform's JSON reader stopped, when its words say. Its words
 * are not kept, since they can repeat the text it read (B36.4).
 */
function jsonErrorPosition(error: unknown): number | undefined {
  const position = error instanceof Error ? /at position (\d+)/.exec(error.message)?.[1] : undefined;
  return position === undefined ? undefined : Number(position);
}

/** Why a call of a tool gave no output. Inside the SDK alone. */
export type FailedCall =
  | { readonly kind: "noSuchTool" }
  | { readonly kind: "argumentsNotJson"; readonly position: number | undefined }
  | { readonly kind: "noRunValues"; readonly error: ToolContextError }
  | { readonly kind: "hostStopped" }
  | { readonly kind: "failed"; readonly failure: ToolFailure };

/**
 * The words the model reads for a failed call of the named tool (B36.4).
 * None repeats the call's arguments or a header's value. Inside the SDK
 * alone.
 */
export function failedCallWords(failed: FailedCall, tool: string): string {
  switch (failed.kind) {
    case "noSuchTool":
      return `no tool named \`${tool}\``;
    case "argumentsNotJson":
      return `the arguments of \`${tool}\` are wrong: not JSON${
        failed.position === undefined ? "" : ` at position ${failed.position}`
      }`;
    case "noRunValues":
      return `\`${tool}\` was not called: ${failed.error.message}`;
    case "hostStopped":
      return `\`${tool}\` was stopped: the tools' host stopped before the call finished`;
    case "failed":
      return `\`${tool}\` failed: ${failed.failure.words}`;
  }
}

/** Tools of a host, as a start offers them on the host's server. */
export interface ToolsOfHost<C> {
  readonly toolbox: Toolbox<C>;
  /** One run's entry for the host's server, under the given name on the run. */
  mcpServer(name: McpServerName, runValues: C): McpServer;
}

type Offer<C> =
  | { readonly kind: "clientTools"; readonly toolbox: Toolbox<C> }
  | { readonly kind: "hostedServer"; readonly tools: ToolsOfHost<C>; readonly name: McpServerName };

/** How a start offers a toolbox's tools to its run (B36.10). */
export class ToolsVia<C> {
  readonly #offer: Offer<C>;

  private constructor(offer: Offer<C>) {
    this.#offer = offer;
  }

  /** As client tools, which the program answers with `Toolbox.answer`. */
  static clientTools<C>(toolbox: Toolbox<C>): ToolsVia<C> {
    return new ToolsVia({ kind: "clientTools", toolbox });
  }

  /**
   * On the hosted server, under the given name on the run: every tool of the
   * host (`ToolHost.everyTool`) or some of them (`ToolHost.onlyTools`).
   */
  static hostedServer<C>(tools: ToolsOfHost<C>, name: McpServerName): ToolsVia<C> {
    return new ToolsVia({ kind: "hostedServer", tools, name });
  }

  /** The toolbox whose tools are offered. */
  get toolbox(): Toolbox<C> {
    return this.#offer.kind === "clientTools" ? this.#offer.toolbox : this.#offer.tools.toolbox;
  }

  /**
   * Offers the tools to the given start's run, and gives the start back: the
   * toolbox's client tools in place of any it offered, or the run's entry for
   * the hosted server beside its other MCP servers (B36.10). Throws a
   * `ToolOfferError` for a header of the run's values the entry cannot carry,
   * or an entry the start's MCP servers refuse (B4.7, B31.3).
   */
  offerTo(start: StartRun, runValues: C): StartRun {
    const offer = this.#offer;
    if (offer.kind === "clientTools") {
      return start.clientTools(offer.toolbox.clientTools());
    }
    let server: McpServer;
    try {
      server = offer.tools.mcpServer(offer.name, runValues);
    } catch (error) {
      if (error instanceof HeaderNameError || error instanceof HeaderValueError) {
        throw ToolOfferError.header(error);
      }
      throw error;
    }
    try {
      return start.mcpServer(server);
    } catch (error) {
      if (error instanceof McpServersError) {
        throw ToolOfferError.mcpServers(error);
      }
      throw error;
    }
  }

  toString(): string {
    const offer = this.#offer;
    return offer.kind === "clientTools"
      ? `ToolsVia.clientTools(${String(offer.toolbox)})`
      : `ToolsVia.hostedServer(${String(offer.tools)}, ${offer.name.text})`;
  }
  [INSPECT](): string {
    return this.toString();
  }
}
