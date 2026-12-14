// Tools a program offers a run and runs itself, the calls a run makes of
// them, and the results the program hands back (B32).

import { create, type JsonObject } from "@bufbuild/protobuf";
import {
  ChatMessageSchema,
  ChatRole,
  ChatToolCallSchema,
  type ChatMessage,
  type ClientTool as ClientToolMessage,
  ClientToolSchema,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { ClientToolsError } from "./errors.js";
import type { ToolCallId, ToolName } from "./ids.js";

/**
 * A tool the program offers a run and runs itself, as an OpenAI function
 * tool describes one: its name, what it does, and the JSON Schema of its
 * arguments.
 */
export class ClientTool {
  constructor(
    readonly name: ToolName,
    readonly description: string,
    /** The JSON Schema of the tool's arguments. */
    readonly parameters: JsonObject = {},
  ) {}

  /** @internal The tool as a start offers it (B32.1). */
  toMessage(): ClientToolMessage {
    return create(ClientToolSchema, {
      name: this.name.text,
      description: this.description,
      parameters: this.parameters,
    });
  }
}

/** The tools one start offers its run: no name twice, in the order they were added. */
export class ClientTools {
  readonly #tools: ClientTool[] = [];

  /** Adds a tool, or refuses it and leaves the tools as they were (B32.2). */
  insert(tool: ClientTool): void {
    if (this.#tools.some((offered) => offered.name.equals(tool.name))) {
      throw ClientToolsError.duplicateName(tool.name.text);
    }
    this.#tools.push(tool);
  }

  values(): readonly ClientTool[] {
    return this.#tools;
  }

  isEmpty(): boolean {
    return this.#tools.length === 0;
  }
}

/** A call a run made of a tool its client runs. */
export class ClientToolCall {
  /**
   * The call's arguments as JSON text, as the model wrote them. Text that is
   * not JSON is the model's, kept as it wrote it.
   */
  readonly arguments: string;

  constructor(
    readonly id: ToolCallId,
    readonly tool: ToolName,
    argumentsText: string,
  ) {
    this.arguments = argumentsText;
  }

  /** The call with the result the program's tool gave it (B32.7). */
  withResult(result: string): ClientToolResult {
    return new ClientToolResult(this, result);
  }
}

/** A call of a client tool and the result the program's tool gave it. */
export class ClientToolResult {
  constructor(
    readonly call: ClientToolCall,
    readonly result: string,
  ) {}
}

/**
 * @internal The messages a start sends for one run's client tool calls and
 * their results (B32.7): the assistant's message that makes the calls, then
 * one tool message for each result, whose content is sent even when the
 * result is empty, since AURA refuses a tool message with none. No results
 * send no message.
 */
export function chatMessages(results: readonly ClientToolResult[]): ChatMessage[] {
  if (results.length === 0) {
    return [];
  }
  const calls = create(ChatMessageSchema, {
    role: ChatRole.ASSISTANT,
    toolCalls: results.map(({ call }) =>
      create(ChatToolCallSchema, { id: call.id.text, name: call.tool.text, arguments: call.arguments }),
    ),
  });
  const answers = results.map(({ call, result }) =>
    create(ChatMessageSchema, { role: ChatRole.TOOL, content: result, toolCallId: call.id.text }),
  );
  return [calls, ...answers];
}
