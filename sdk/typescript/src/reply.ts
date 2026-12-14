// A run's reply, read from its events to its ending (B13).

import type { ToolRequested } from "./gen/aura/runtime/v1/runtime_pb.js";
import { ClientToolCall } from "./client-tools.js";
import type { Clock } from "./clock.js";
import { ReplyError, RunStreamError, TransportError } from "./errors.js";
import type { CancelCause, Ending, RunEvent, RunEvents, Usage } from "./events.js";
import { ToolCallId, ToolName } from "./ids.js";

/** How a run answered (B13). */
export type Reply =
  | { readonly kind: "answered"; readonly text: string; readonly usage: Usage }
  | {
      readonly kind: "cancelled";
      readonly cause: CancelCause;
      readonly reason: string | undefined;
      /** The text of every `text_delta` read before the ending, joined in order. */
      readonly partial: string;
      readonly usage: Usage;
    }
  | { readonly kind: "failed"; readonly message: string; readonly usage: Usage }
  | { readonly kind: "parked"; readonly partial: string; readonly usage: Usage }
  /** The run finished by calling tools its client runs, and waits for their results in a next run. */
  | { readonly kind: "clientToolCalls"; readonly calls: readonly ClientToolCall[]; readonly usage: Usage };

function unexpected(diagnostic: string): ReplyError {
  return ReplyError.stream(RunStreamError.transport(TransportError.unexpectedResponse(diagnostic)));
}

/**
 * What a reply needs of a run's events, gathered as they are read: the
 * prompt its `started` gave, the prompt's author and the names of the client
 * tools its `accepted` names, the text written, the content of its
 * `completed`, the tool calls it requested, and whether a gap was read.
 */
export class RunTranscript {
  #prompt: string | undefined;
  #promptAuthor: string | undefined;
  #clientToolNames: string[] = [];
  #textWritten = "";
  #completedContent: string | undefined;
  readonly #requestedCalls: ToolRequested[] = [];
  #gapSeen = false;

  /** Adds an event, and gives the run's ending once it is read. */
  add(event: RunEvent): Ending | undefined {
    switch (event.kind) {
      case "text":
        this.#textWritten += event.text;
        break;
      case "gap":
        this.#gapSeen = true;
        break;
      case "ended":
        return event.ending;
      case "other": {
        const payload = event.event.payload;
        if (payload.case === "agent") {
          const kind = payload.value.kind;
          if (kind.case === "completed") {
            this.#completedContent = kind.value.content;
          } else if (kind.case === "toolRequested") {
            this.#requestedCalls.push(kind.value);
          }
        } else if (payload.case === "lifecycle") {
          const kind = payload.value.kind;
          if (kind.case === "started") {
            this.#prompt = kind.value.prompt;
          } else if (kind.case === "accepted") {
            this.#promptAuthor = kind.value.promptAuthor;
            this.#clientToolNames = kind.value.clientTools.map((tool) => tool.name);
          }
        }
        break;
      }
      default:
        break;
    }
    return undefined;
  }

  get prompt(): string | undefined {
    return this.#prompt;
  }

  get promptAuthor(): string | undefined {
    return this.#promptAuthor;
  }

  get gapSeen(): boolean {
    return this.#gapSeen;
  }

  /**
   * The reply the ending makes (B13.1 to B13.5, B32.5, B32.6). A gap that
   * took the `completed` a finished or cancelled run's reply needs is
   * `LostEvents` (B13.7).
   *
   * A finished run that requested calls of the client tools its `accepted`
   * offered ended to wait for their results, whatever else it wrote. Since a
   * gap may have taken some of those calls, a gap read beside them loses the
   * reply.
   */
  intoReply(ending: Ending): Reply {
    const clientCalls = this.#clientToolCalls();
    switch (ending.kind) {
      case "finished":
        if (clientCalls.length > 0) {
          if (this.#gapSeen) {
            throw ReplyError.lostEvents();
          }
          return { kind: "clientToolCalls", calls: clientCalls, usage: ending.usage };
        }
        if (this.#completedContent !== undefined) {
          return { kind: "answered", text: this.#completedContent, usage: ending.usage };
        }
        if (this.#gapSeen) {
          throw ReplyError.lostEvents();
        }
        throw unexpected("a finished run's events hold no `completed`");
      case "cancelled":
        if (this.#completedContent === undefined && this.#gapSeen) {
          throw ReplyError.lostEvents();
        }
        return {
          kind: "cancelled",
          cause: ending.cause,
          reason: ending.reason,
          partial: this.#textWritten,
          usage: ending.usage,
        };
      case "failed":
        return { kind: "failed", message: ending.message, usage: ending.usage };
      case "parked":
        return { kind: "parked", partial: this.#textWritten, usage: ending.usage };
    }
  }

  /**
   * The calls the run requested of the client tools its `accepted` offered,
   * in the order it requested them, each with its arguments as JSON text:
   * the `unparsed_arguments` when AURA gives them, else the `arguments`
   * object written as JSON, else `{}`. A `tool_requested` of any other tool
   * is the agent's own, and a call with a blank id or tool name is an
   * unexpected response (B32.5).
   */
  #clientToolCalls(): ClientToolCall[] {
    return this.#requestedCalls
      .filter((requested) => this.#clientToolNames.includes(requested.toolName))
      .map((requested) => {
        let id: ToolCallId;
        let tool: ToolName;
        try {
          id = ToolCallId.parse(requested.toolCallId);
        } catch {
          throw unexpected("a client tool call's id is blank");
        }
        try {
          tool = ToolName.parse(requested.toolName);
        } catch {
          throw unexpected("a client tool call's tool name is blank");
        }
        const argumentsText =
          requested.unparsedArguments ??
          (requested.arguments === undefined ? "{}" : JSON.stringify(requested.arguments));
        return new ClientToolCall(id, tool, argumentsText);
      });
  }

  /** Why a read ended before the run's ending. */
  endedBeforeTheEnding(): ReplyError {
    return this.#gapSeen ? ReplyError.lostEvents() : unexpected("a run's events ended before the run's ending");
  }
}

/**
 * Reads a run's events to its ending (B13.6: from its start), or ends with
 * `Unreachable` once AURA has not served the read for the given limit (B22).
 */
export async function readWholeRun(
  events: RunEvents,
  clock: Clock,
  unreachableLimitMs: number,
): Promise<{ transcript: RunTranscript; ending: Ending }> {
  const transcript = new RunTranscript();
  try {
    for (;;) {
      let next: IteratorResult<RunEvent>;
      try {
        next = await nextUnlessUnreachable(events, clock, unreachableLimitMs);
      } catch (error) {
        if (error instanceof RunStreamError) {
          throw ReplyError.stream(error);
        }
        throw error;
      }
      if (next.done) {
        throw transcript.endedBeforeTheEnding();
      }
      const ending = transcript.add(next.value);
      if (ending !== undefined) {
        return { transcript, ending };
      }
    }
  } finally {
    await events.return();
  }
}

const UNREACHABLE: unique symbol = Symbol("unreachable");

/**
 * The read's next item, or `Unreachable` once AURA has not served the read
 * for the limit (B22.2). Each time the wait runs out, it is set again to the
 * limit past when AURA last served the read, since a message that gives the
 * program no item, a heartbeat, still moves that (B22.1).
 */
async function nextUnlessUnreachable(
  events: RunEvents,
  clock: Clock,
  unreachableLimitMs: number,
): Promise<IteratorResult<RunEvent>> {
  const next = events.next();
  for (;;) {
    const left = events.auraServedAt + unreachableLimitMs - clock.now();
    if (left <= 0) {
      // The read is ended by the caller; what the pending read gives then is not wanted.
      next.catch(() => {});
      throw ReplyError.unreachable();
    }
    const timer = new AbortController();
    try {
      const read = await Promise.race([next, clock.sleep(left, timer.signal).then((): typeof UNREACHABLE => UNREACHABLE)]);
      if (read !== UNREACHABLE) {
        return read;
      }
    } finally {
      timer.abort();
    }
  }
}
