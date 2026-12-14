// What a start sends: the conversation and the run's settings (B7).

import { create } from "@bufbuild/protobuf";
import {
  ChatMessageSchema,
  ChatRole,
  type ChatMessage,
  McpServerSchema,
  StartLivenessPolicy,
  StartRunRequestSchema,
  type StartRunRequest,
  StartWhenBusy,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { InstructionsError, MessageAuthorError, TextError, TimeoutError } from "./errors.js";
import { IdempotencyKey } from "./idempotency.js";
import { CLAIM_TOKEN_HEADER, type ClaimToken } from "./claim.js";
import { type AgentName, isBlank, SessionId, type SessionName } from "./ids.js";
import type { Reply } from "./reply.js";
import { Labels } from "./labels.js";
import { type McpServer, McpServers } from "./mcp.js";
import type { Webhook } from "./webhook.js";

const LONGEST_MESSAGE_AUTHOR = 64;
const LONGEST_INSTRUCTIONS_BYTES = 32 * 1024;
const LONGEST_RUN_TIMEOUT_SECS = 86_400;

/** Who wrote a user's message (B30.2). */
export class MessageAuthor {
  private constructor(readonly text: string) {}

  static parse(text: string): MessageAuthor {
    if (isBlank(text)) {
      throw MessageAuthorError.blank();
    }
    const chars = [...text].length;
    if (chars > LONGEST_MESSAGE_AUTHOR) {
      throw MessageAuthorError.tooLong(chars);
    }
    if (/[\p{Cc}\u2028\u2029]/u.test(text)) {
      throw MessageAuthorError.controlCharacter();
    }
    return new MessageAuthor(text);
  }

  toString(): string {
    return this.text;
  }
}

/** One message of a conversation. */
export type Message =
  | { readonly role: "user"; readonly text: string; readonly author?: MessageAuthor }
  | { readonly role: "assistant"; readonly text: string };

export const Message = {
  user(text: string): Message {
    return { role: "user", text };
  },
  userWithAuthor(author: MessageAuthor, text: string): Message {
    return { role: "user", text, author };
  },
  assistant(text: string): Message {
    return { role: "assistant", text };
  },
};

/** A prompt: not blank (B4.5). */
export class Prompt {
  private constructor(readonly text: string) {}

  static parse(text: string): Prompt {
    if (isBlank(text)) {
      throw new TextError("Prompt");
    }
    return new Prompt(text);
  }

  toString(): string {
    return this.text;
  }
}

/** A conversation's messages, in order. */
export class History {
  readonly #messages: Message[];

  constructor(messages: Iterable<Message> = []) {
    this.#messages = [...messages];
  }

  push(message: Message): void {
    this.#messages.push(message);
  }

  messages(): readonly Message[] {
    return this.#messages;
  }

  /**
   * The history with only its newest turns, at most the number given (B23).
   * A new history: this one is left as it is.
   */
  newestTurns(turns: number): History {
    if (!Number.isSafeInteger(turns) || turns < 0) {
      throw new RangeError("a number of turns is a whole number, 0 or more");
    }
    // Every turn but the assistant messages before the first user message
    // starts at a user message, so the newest turns start at the user
    // message that many from the end. With fewer user messages than that,
    // every turn fits, those leading assistant messages included.
    let firstKept = this.#messages.length;
    if (turns > 0) {
      firstKept = 0;
      let usersSeen = 0;
      for (let index = this.#messages.length - 1; index >= 0; index--) {
        if (this.#messages[index]?.role === "user" && ++usersSeen === turns) {
          firstKept = index;
          break;
        }
      }
    }
    return new History(this.#messages.slice(firstKept));
  }

  /** The conversation so far, asked a new prompt. */
  prompt(prompt: Prompt): Conversation {
    return new Conversation(this, prompt);
  }
}

/** A conversation and the prompt that asks it next. */
export class Conversation {
  #promptAuthor: MessageAuthor | undefined;

  constructor(
    readonly earlier: History,
    readonly prompt: Prompt,
  ) {}

  static of(prompt: Prompt): Conversation {
    return new History().prompt(prompt);
  }

  withPromptAuthor(author: MessageAuthor): this {
    this.#promptAuthor = author;
    return this;
  }

  get promptAuthor(): MessageAuthor | undefined {
    return this.#promptAuthor;
  }

  /**
   * The conversation with the run's reply recorded (B16.1 to B16.4): the
   * prompt, then the answer, or the partial text marked as cancelled. A
   * failed or parked run adds the prompt alone.
   */
  record(reply: Reply): History {
    const history = new History(this.messages());
    switch (reply.kind) {
      case "answered":
        history.push(Message.assistant(reply.text));
        break;
      case "cancelled":
        history.push(Message.assistant(cancelledAnswer(reply.partial)));
        break;
      case "failed":
      case "parked":
        break;
    }
    return history;
  }

  /** The earlier messages in order, then the prompt as the last user message (B7.1). */
  messages(): Message[] {
    const prompt =
      this.#promptAuthor === undefined
        ? Message.user(this.prompt.text)
        : Message.userWithAuthor(this.#promptAuthor, this.prompt.text);
    return [...this.earlier.messages(), prompt];
  }
}

/** A cancelled run's partial answer, trimmed and marked as cancelled (B16.2). */
function cancelledAnswer(partial: string): string {
  const trimmed = partial.trim();
  return trimmed === ""
    ? "[Cancelled before any answer]"
    : `${trimmed}\n\n[Cancelled before the answer was finished]`;
}

/** What a run does when the last client following it leaves. */
export type LivenessPolicy = "cancel" | "continue";

/** What a start on a session with a run going does. */
export type WhenBusy = "refuse" | "queue";

/** A run's time limit: 1 to 86400 seconds (B4.8). */
export class RunTimeout {
  private constructor(readonly seconds: number) {}

  static fromSecs(seconds: number): RunTimeout {
    if (!Number.isInteger(seconds) || seconds < 1 || seconds > LONGEST_RUN_TIMEOUT_SECS) {
      throw new TimeoutError(seconds);
    }
    return new RunTimeout(seconds);
  }
}

/** Instructions for one run: not blank, at most 32 KiB of UTF-8 (B29.2). */
export class Instructions {
  private constructor(readonly text: string) {}

  static parse(text: string): Instructions {
    if (isBlank(text)) {
      throw InstructionsError.blank();
    }
    const bytes = new TextEncoder().encode(text).length;
    if (bytes > LONGEST_INSTRUCTIONS_BYTES) {
      throw InstructionsError.tooLong(bytes);
    }
    return new Instructions(text);
  }

  toString(): string {
    return this.text;
  }
}

/** Where a run goes (B7.3). */
export type SessionTarget =
  | { readonly kind: "fresh" }
  | { readonly kind: "named"; readonly name: SessionName }
  | { readonly kind: "namedForAgent"; readonly name: SessionName };

export const SessionTarget = {
  fresh(): SessionTarget {
    return { kind: "fresh" };
  },
  named(name: SessionName): SessionTarget {
    return { kind: "named", name };
  },
  namedForAgent(name: SessionName): SessionTarget {
    return { kind: "namedForAgent", name };
  },
};

/** Whose key a start sends (B28.4). */
export type KeyOrigin = "madeBySdk" | "givenByProgram";

/** A start's request, the headers it sends, and whose key it carries. */
export interface StartRequest {
  readonly request: StartRunRequest;
  readonly headers: [string, string][];
  readonly keyOrigin: KeyOrigin;
}

/** A run to start: its conversation and settings. */
export class StartRun {
  #session: SessionTarget = SessionTarget.fresh();
  #agent: AgentName | undefined;
  #liveness: LivenessPolicy | undefined;
  #timeout: RunTimeout | undefined;
  #labels = new Labels();
  #instructions: Instructions | undefined;
  readonly #webhooks: Webhook[] = [];
  readonly #mcpServers = new McpServers();
  #whenBusy: WhenBusy | undefined;
  #idempotencyKey: IdempotencyKey | undefined;
  #claimToken: ClaimToken | undefined;

  constructor(readonly conversation: Conversation) {}

  session(session: SessionTarget): this {
    this.#session = session;
    return this;
  }
  agent(agent: AgentName): this {
    this.#agent = agent;
    return this;
  }
  liveness(liveness: LivenessPolicy): this {
    this.#liveness = liveness;
    return this;
  }
  timeout(timeout: RunTimeout): this {
    this.#timeout = timeout;
    return this;
  }
  labels(labels: Labels): this {
    this.#labels = labels;
    return this;
  }
  instructions(instructions: Instructions): this {
    this.#instructions = instructions;
    return this;
  }
  webhook(webhook: Webhook): this {
    this.#webhooks.push(webhook);
    return this;
  }
  /** Adds an MCP server, refusing a name given twice (B4.7) and a ninth (B31.3). */
  mcpServer(server: McpServer): this {
    this.#mcpServers.insert(server);
    return this;
  }
  whenBusy(whenBusy: WhenBusy): this {
    this.#whenBusy = whenBusy;
    return this;
  }
  idempotencyKey(key: IdempotencyKey): this {
    this.#idempotencyKey = key;
    return this;
  }

  /** The token the start sends, so it can run on a session the token claims (B20.6). */
  claimToken(token: ClaimToken): this {
    this.#claimToken = token;
    return this;
  }

  /**
   * The session the start names by its id, whose kept claim token it sends
   * (B20.6). AURA hashes any other name, so only a `cs_` id names one.
   */
  targetSessionId(): SessionId | undefined {
    const session = this.#session;
    if (session.kind === "fresh" || !session.name.text.startsWith("cs_")) {
      return undefined;
    }
    try {
      return SessionId.parse(session.name.text);
    } catch {
      return undefined;
    }
  }

  /**
   * The request and headers a start sends (B7.1 to B7.4): labels and
   * webhooks in headers, everything else in the body, and an idempotency key
   * on every start (B28.1).
   */
  intoRequest(tokenTheClientKeeps?: ClaimToken): StartRequest {
    const session = this.#session;
    const request = create(StartRunRequestSchema, {
      messages: this.conversation.messages().map(chatMessage),
      failOnAgentMismatch: session.kind === "namedForAgent",
      livenessPolicy:
        this.#liveness === undefined
          ? StartLivenessPolicy.UNSPECIFIED
          : this.#liveness === "cancel"
            ? StartLivenessPolicy.CANCEL
            : StartLivenessPolicy.CONTINUE,
      whenBusy:
        this.#whenBusy === undefined
          ? StartWhenBusy.UNSPECIFIED
          : this.#whenBusy === "refuse"
            ? StartWhenBusy.REFUSE
            : StartWhenBusy.QUEUE,
      mcpServers: this.#mcpServers.values().map(mcpServerMessage),
    });
    if (session.kind !== "fresh") {
      request.sessionId = session.name.text;
    }
    if (this.#agent !== undefined) {
      request.agent = this.#agent.text;
    }
    if (this.#timeout !== undefined) {
      request.timeoutSecs = this.#timeout.seconds;
    }
    if (this.#instructions !== undefined) {
      request.instructions = this.#instructions.text;
    }
    const headers: [string, string][] = [];
    const labels = this.#labels.headerValue();
    if (labels !== undefined) {
      headers.push(["x-aura-metadata", labels]);
    }
    for (const webhook of this.#webhooks) {
      headers.push(["x-aura-webhook", webhook.headerValue()]);
    }
    const token = this.#claimToken ?? tokenTheClientKeeps;
    if (token !== undefined) {
      headers.push([CLAIM_TOKEN_HEADER, token.hyphenated()]);
    }
    const keyOrigin: KeyOrigin = this.#idempotencyKey === undefined ? "madeBySdk" : "givenByProgram";
    const key = this.#idempotencyKey ?? IdempotencyKey.random();
    headers.push(["idempotency-key", key.text]);
    return { request, headers, keyOrigin };
  }
}

function chatMessage(message: Message): ChatMessage {
  const chat = create(ChatMessageSchema, {
    role: message.role === "user" ? ChatRole.USER : ChatRole.ASSISTANT,
    content: message.text,
  });
  if (message.role === "user" && message.author !== undefined) {
    chat.name = message.author.text;
  }
  return chat;
}

function mcpServerMessage(server: McpServer) {
  return create(McpServerSchema, {
    name: server.name.text,
    url: server.url.url.text,
    headers: Object.fromEntries(server.headers.entries()),
    tools: server.toolNames()?.map((tool) => tool.text) ?? [],
  });
}
