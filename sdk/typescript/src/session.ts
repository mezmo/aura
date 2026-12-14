// A session's events, across its runs, and claiming the session (B20).

import { Code, ConnectError } from "@connectrpc/connect";
import { create } from "@bufbuild/protobuf";
import {
  EventRefSchema,
  FollowSessionRequestSchema,
  type FollowSessionResponse,
  type SessionEvent as SessionEventMessage,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { CLAIM_TOKEN_HEADER, type ClaimToken, type ClaimTokens, tokenFromAnswer } from "./claim.js";
import type { Clock } from "./clock.js";
import { Connection } from "./connection.js";
import { SessionStreamError, TransportError } from "./errors.js";
import {
  EVERY_EVENT,
  type EventTypeFilter,
  type EventTypes,
  eventPosition,
  includeTypes,
  positionFromRef,
  type RunEvent,
  runEventFromSessionEvent,
  skipTypes,
} from "./events.js";
import { type Position, RunId, type SessionId } from "./ids.js";
import { codeName, neverReachedAura, type Rpc } from "./transport.js";

/** How a follow holds the session's claim. */
type SessionClaim =
  | { readonly kind: "notClaimed" }
  | { readonly kind: "clientToken" }
  | { readonly kind: "givenToken"; readonly token: ClaimToken }
  | { readonly kind: "granted"; readonly token: ClaimToken };

/** One event of a session: the run it belongs to, or none for the session's own. */
export interface SessionEvent {
  readonly run: RunId | undefined;
  readonly event: RunEvent;
}

/** What a session's events need from the client. */
export interface SessionReadContext {
  readonly rpc: Rpc;
  readonly clock: Clock;
  readonly claimTokens: ClaimTokens;
}

/** A read of a session's events, to be set up then opened. */
export class FollowSession {
  #after: Position | undefined;
  #claim: SessionClaim = { kind: "notClaimed" };
  #presence = false;
  #filter: EventTypeFilter = EVERY_EVENT;
  readonly #context: SessionReadContext;

  /** @internal */
  constructor(
    context: SessionReadContext,
    readonly session: SessionId,
  ) {
    this.#context = context;
  }

  /** Opens the read after this position (B8). */
  after(position: Position): this {
    this.#after = position;
    return this;
  }

  /** Claims the session with the token the client keeps for it, else one AURA makes (B20.3). */
  claim(): this {
    this.#claim = { kind: "clientToken" };
    return this;
  }

  /** Claims the session with the given token (B20.3). */
  claimWithToken(token: ClaimToken): this {
    this.#claim = { kind: "givenToken", token };
    return this;
  }

  /** Declares presence: a person reads the session and can answer it. */
  presence(): this {
    this.#presence = true;
    return this;
  }

  /** Reads only the events of these types, in place of any filter set before (B11.5). */
  include(types: EventTypes): this {
    this.#filter = { kind: "only", types };
    return this;
  }

  /** Reads every event but those of these types, in place of any filter set before (B11.5). */
  skip(types: EventTypes): this {
    this.#filter = { kind: "allBut", types };
    return this;
  }

  events(): SessionEvents {
    return new SessionEvents(this.#context, this.session, this.#after, this.#claim, this.#presence, this.#filter);
  }
}

interface SessionMessage {
  readonly message: FollowSessionResponse;
  /** The answer's headers, with the first message of each open only. */
  readonly answerHeaders: Headers | undefined;
}

/**
 * A session's events. It reopens a stream that drops or that AURA ends
 * (B20.7), after the last event read, rejoining its own claim (B20.5), and
 * ends at a refusal no try can change (B20.8). A reset of the session's
 * observers passes on in its place and leaves the claim's token as it was
 * (B35.2, B35.4).
 */
export class SessionEvents implements AsyncIterableIterator<SessionEvent> {
  readonly #context: SessionReadContext;
  readonly #session: SessionId;
  #position: Position | undefined;
  #claim: SessionClaim;
  readonly #connection: Connection<SessionMessage>;

  constructor(
    context: SessionReadContext,
    session: SessionId,
    after: Position | undefined,
    claim: SessionClaim,
    presence: boolean,
    filter: EventTypeFilter,
  ) {
    this.#context = context;
    this.#session = session;
    this.#position = after;
    this.#claim = claim;
    this.#connection = new Connection(context.clock, (signal) => this.#open(signal, presence, filter));
  }

  get session(): SessionId {
    return this.#session;
  }

  /** The last event read, or where the read opened until one is read. */
  get position(): Position | undefined {
    return this.#position;
  }

  /** The token the follow's claim was granted with (B20.4). */
  get claimToken(): ClaimToken | undefined {
    return this.#claim.kind === "granted" ? this.#claim.token : undefined;
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async return(): Promise<IteratorResult<SessionEvent>> {
    this.#connection.end();
    return { done: true, value: undefined };
  }

  async next(): Promise<IteratorResult<SessionEvent>> {
    for (;;) {
      const outcome = await this.#connection.next();
      switch (outcome.kind) {
        case "ended":
          return { done: true, value: undefined };
        case "endedByAura":
          this.#connection.reopen();
          continue;
        case "stopped": {
          const refusal = sessionStreamRefusal(outcome.failure);
          if (refusal !== undefined) {
            this.#connection.end();
            throw refusal;
          }
          this.#connection.reopen();
          continue;
        }
        case "message":
          break;
      }
      const { message, answerHeaders } = outcome.message;
      if (answerHeaders !== undefined && this.#claim.kind !== "notClaimed") {
        let token: ClaimToken;
        try {
          token = tokenFromAnswer(answerHeaders);
        } catch (error) {
          this.#connection.end();
          throw SessionStreamError.transport(error as TransportError);
        }
        this.#context.claimTokens.keep(this.#session, token);
        this.#claim = { kind: "granted", token };
      }
      const item = message.item;
      switch (item.case) {
        case undefined:
        case "heartbeat":
          continue;
        case "gap":
          this.#connection.itemGiven();
          return { done: false, value: { run: undefined, event: { kind: "gap" } } };
        case "closing":
          if (item.value.resumeAfter !== undefined) {
            try {
              this.#position = positionFromRef(item.value.resumeAfter);
            } catch (error) {
              this.#connection.end();
              throw SessionStreamError.transport(error as TransportError);
            }
          }
          this.#connection.reopen();
          continue;
        case "event": {
          let read: { position: Position; event: SessionEvent };
          try {
            read = sessionEvent(item.value);
          } catch (error) {
            this.#connection.end();
            throw SessionStreamError.transport(error as TransportError);
          }
          this.#position = read.position;
          this.#connection.itemGiven();
          return { done: false, value: read.event };
        }
      }
    }
  }

  /** Opens the stream, claiming with the token the claim holds (B20.3, B20.5), with the same filter every time (B11.5). */
  async *#open(signal: AbortSignal, presence: boolean, filter: EventTypeFilter): AsyncGenerator<SessionMessage> {
    let claim = false;
    let token: ClaimToken | undefined;
    switch (this.#claim.kind) {
      case "notClaimed":
        break;
      case "clientToken":
        claim = true;
        token = this.#context.claimTokens.tokenForSession(this.#session);
        break;
      case "givenToken":
      case "granted":
        claim = true;
        token = this.#claim.token;
        break;
    }
    const request = create(FollowSessionRequestSchema, {
      sessionId: this.#session.text,
      claim,
      presence,
      includeTypes: includeTypes(filter),
      skipTypes: skipTypes(filter),
    });
    if (this.#position !== undefined) {
      request.after = create(EventRefSchema, {
        id: this.#position.event.text,
        seq: this.#position.sequence.value,
      });
    }
    const headers: [string, string][] = token === undefined ? [] : [[CLAIM_TOKEN_HEADER, token.hyphenated()]];
    let answerHeaders: Headers | undefined;
    const stream = this.#context.rpc.followSession(request, {
      signal,
      headers,
      onHeader: (received) => {
        answerHeaders = received;
      },
    });
    let first = true;
    for await (const message of stream) {
      yield { message, answerHeaders: first ? (answerHeaders ?? new Headers()) : undefined };
      first = false;
    }
  }
}

function sessionEvent(event: SessionEventMessage): { position: Position; event: SessionEvent } {
  const position = eventPosition(event);
  let run: RunId | undefined;
  if (event.runId !== undefined) {
    try {
      run = RunId.parse(event.runId);
    } catch {
      throw TransportError.unexpectedResponse("an event's run is not a run id");
    }
  }
  return { position, event: { run, event: runEventFromSessionEvent(event) } };
}

/** A refusal no try can change, read by its code alone (B20.8), or none to try again. */
function sessionStreamRefusal(error: unknown): SessionStreamError | undefined {
  if (error === undefined) {
    return undefined;
  }
  const connectError = ConnectError.from(error);
  if (neverReachedAura(connectError)) {
    return undefined;
  }
  switch (connectError.code) {
    case Code.Unavailable:
      return undefined;
    case Code.NotFound:
      return SessionStreamError.sessionNotFound();
    case Code.FailedPrecondition:
      return SessionStreamError.sessionClaimed();
    case Code.InvalidArgument:
      return SessionStreamError.refused();
    default:
      return SessionStreamError.internal(codeName(connectError.code));
  }
}
