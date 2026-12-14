// A run's reply, read from its events to its ending (B13).

import { ReplyError, RunStreamError, TransportError } from "./errors.js";
import type { CancelCause, Ending, RunEvent, RunEvents, Usage } from "./events.js";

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
  | { readonly kind: "parked"; readonly partial: string; readonly usage: Usage };

function unexpected(diagnostic: string): ReplyError {
  return ReplyError.stream(RunStreamError.transport(TransportError.unexpectedResponse(diagnostic)));
}

/** What a reply needs of a run's events, gathered as they are read. */
export class RunTranscript {
  #prompt: string | undefined;
  #promptAuthor: string | undefined;
  #textWritten = "";
  #completedContent: string | undefined;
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
        if (payload.case === "agent" && payload.value.kind.case === "completed") {
          this.#completedContent = payload.value.kind.value.content;
        } else if (payload.case === "lifecycle") {
          const kind = payload.value.kind;
          if (kind.case === "started") {
            this.#prompt = kind.value.prompt;
          } else if (kind.case === "accepted") {
            this.#promptAuthor = kind.value.promptAuthor;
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
   * The reply the ending makes (B13.1 to B13.5). A gap that took the
   * `completed` a finished or cancelled run's reply needs is `LostEvents`
   * (B13.7).
   */
  intoReply(ending: Ending): Reply {
    switch (ending.kind) {
      case "finished":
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

  /** Why a read ended before the run's ending. */
  endedBeforeTheEnding(): ReplyError {
    return this.#gapSeen ? ReplyError.lostEvents() : unexpected("a run's events ended before the run's ending");
  }
}

/** Reads a run's events to its ending (B13.6: from its start). */
export async function readWholeRun(events: RunEvents): Promise<{ transcript: RunTranscript; ending: Ending }> {
  const transcript = new RunTranscript();
  try {
    for (;;) {
      let next: IteratorResult<RunEvent>;
      try {
        next = await events.next();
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
