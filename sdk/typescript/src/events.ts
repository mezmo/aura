// A run's events as the SDK reads them (B12), and the stream of a run's
// events (B8 to B11).

import { Code, ConnectError } from "@connectrpc/connect";
import { create } from "@bufbuild/protobuf";
import type { JsonObject } from "@bufbuild/protobuf";
import {
  EventRefSchema,
  FollowRunRequestSchema,
  type FollowRunResponse,
  type SessionEvent,
  type UnknownEvent,
  type Usage as UsageMessage,
  type AgentEvent,
  type LifecycleEvent,
  type ToolComplete,
  type EventRef,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { EventTypeNameError, RunStreamError, TransportError } from "./errors.js";
import {
  AgentId,
  CheckpointRef,
  DecisionId,
  EventId,
  type Position,
  type RunId,
  Sequence,
  ToolCallId,
  ToolName,
} from "./ids.js";
import type { Clock } from "./clock.js";
import { Connection, SILENCE_LIMIT_MS } from "./connection.js";
import { codeName, neverReachedAura, type Rpc } from "./transport.js";

export { ReopenWait, SILENCE_LIMIT_MS } from "./connection.js";

/** An event type name a program sends: lower snake case ASCII (B4.9). */
export class EventType {
  private constructor(readonly text: string) {}

  static parse(text: string): EventType {
    if (!/^[a-z0-9_]+$/.test(text)) {
      throw new EventTypeNameError();
    }
    return new EventType(text);
  }

  toString(): string {
    return this.text;
  }
}

/** A set of event type names, each once, in byte order. */
export class EventTypes {
  readonly #names = new Set<string>();

  constructor(first: EventType, ...rest: EventType[]) {
    for (const type of [first, ...rest]) {
      this.#names.add(type.text);
    }
  }

  with(type: EventType): this {
    this.#names.add(type.text);
    return this;
  }

  has(type: EventType): boolean {
    return this.#names.has(type.text);
  }

  /** The names, sorted. */
  names(): string[] {
    return [...this.#names].sort(byBytes);
  }
}

/**
 * Which events a follow reads: every event, only the events of some types,
 * or every event but those of some types (B11.5).
 */
export type EventTypeFilter =
  | { readonly kind: "every" }
  | { readonly kind: "only"; readonly types: EventTypes }
  | { readonly kind: "allBut"; readonly types: EventTypes };

export const EVERY_EVENT: EventTypeFilter = { kind: "every" };

/** The contract's `include_types`, empty unless the filter names the only types to send (B11.5). */
export function includeTypes(filter: EventTypeFilter): string[] {
  return filter.kind === "only" ? filter.types.names() : [];
}

/** The contract's `skip_types`, empty unless the filter names types to leave out (B11.5). */
export function skipTypes(filter: EventTypeFilter): string[] {
  return filter.kind === "allBut" ? filter.types.names() : [];
}

/** Orders text by its UTF-16 code units, which is byte order for ASCII. */
function byBytes(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

/** Tokens a run used. */
export interface Usage {
  readonly promptTokens: bigint;
  readonly completionTokens: bigint;
  readonly totalTokens: bigint;
}

export const NO_USAGE: Usage = { promptTokens: 0n, completionTokens: 0n, totalTokens: 0n };

export function usageFromProto(usage: UsageMessage | undefined): Usage {
  if (usage === undefined) {
    return NO_USAGE;
  }
  return {
    promptTokens: usage.promptTokens,
    completionTokens: usage.completionTokens,
    totalTokens: usage.totalTokens,
  };
}

/** Why a run was cancelled. A word newer than the client is kept as it came (B12.7). */
export type CancelCause = "deadline" | "external" | "unclaimed" | "shutdown" | { unknown: string };

function cancelCause(word: string): CancelCause {
  switch (word) {
    case "deadline":
    case "external":
    case "unclaimed":
    case "shutdown":
      return word;
    default:
      return { unknown: word };
  }
}

/** How a run ended (B12.3). */
export type Ending =
  | { readonly kind: "finished"; readonly usage: Usage }
  | {
      readonly kind: "cancelled";
      readonly cause: CancelCause;
      /** For a log: any client may have written it (B12.8). */
      readonly reason: string | undefined;
      readonly usage: Usage;
    }
  | { readonly kind: "failed"; readonly message: string; readonly usage: Usage }
  | { readonly kind: "parked"; readonly checkpoint: CheckpointRef; readonly usage: Usage };

/** How an ending prints for people (B18.1). */
export function endingText(ending: Ending): string {
  switch (ending.kind) {
    case "finished":
      return "finished";
    case "cancelled": {
      const cause = typeof ending.cause === "string" ? ending.cause : ending.cause.unknown;
      return ending.reason === undefined
        ? `cancelled (${cause})`
        : `cancelled (${cause}): ${ending.reason}`;
    }
    case "failed":
      return `failed: ${ending.message}`;
    case "parked":
      return "parked";
  }
}

/** How a tool call went. A word newer than the client is kept as it came (B12.7). */
export type ToolOutcome =
  | { readonly kind: "succeeded"; readonly result: string }
  | { readonly kind: "failed"; readonly error: string }
  | { readonly kind: "unknown"; readonly word: string };

/** A run's event, read as B12 says. */
export type RunEvent =
  | { readonly kind: "queued" }
  | { readonly kind: "text"; readonly agent: AgentId; readonly text: string }
  | { readonly kind: "reasoning"; readonly agent: AgentId; readonly text: string }
  | {
      readonly kind: "toolStarted";
      readonly agent: AgentId;
      readonly call: ToolCallId;
      readonly tool: ToolName;
    }
  | {
      readonly kind: "toolFinished";
      readonly agent: AgentId;
      readonly call: ToolCallId;
      readonly tool: ToolName;
      readonly outcome: ToolOutcome;
      readonly durationMs: bigint;
    }
  | {
      readonly kind: "approvalPending";
      readonly agent: AgentId;
      readonly decision: DecisionId;
      readonly tool: ToolName;
      readonly mcpServer: string | undefined;
      readonly arguments: JsonObject;
      readonly expiresAt: string;
    }
  | { readonly kind: "ended"; readonly ending: Ending }
  | { readonly kind: "gap" }
  /** A kind this contract knows, kept whole (B12.4). */
  | { readonly kind: "other"; readonly eventType: EventType; readonly event: SessionEvent }
  /** A kind newer than the client (B12.5). */
  | { readonly kind: "unknown"; readonly eventType: string; readonly json: string };

function unexpected(diagnostic: string): TransportError {
  return TransportError.unexpectedResponse(diagnostic);
}

function unknownEvent(unknown: UnknownEvent): RunEvent {
  return { kind: "unknown", eventType: unknown.type, json: unknown.json };
}

/** Keeps a kind this contract knows whole, under its type name (B12.4, B12.9). */
function keptWhole(typeName: string, event: SessionEvent): RunEvent {
  if (!/^[a-z0-9_]+$/.test(typeName)) {
    throw unexpected("an event's type name is not an event type");
  }
  return { kind: "other", eventType: EventType.parse(typeName), event };
}

function idFrom<T>(parse: (text: string) => T, text: string, diagnostic: string): T {
  try {
    return parse(text);
  } catch {
    throw unexpected(diagnostic);
  }
}

function agentId(agent: AgentEvent): AgentId {
  return idFrom(AgentId.parse, agent.agentId, "an agent event's agent id is blank");
}

function toolCallId(text: string): ToolCallId {
  return idFrom(ToolCallId.parse, text, "a tool event's call id is blank");
}

function toolName(text: string): ToolName {
  return idFrom(ToolName.parse, text, "a tool event's tool name is blank");
}

function toolOutcome(complete: ToolComplete): ToolOutcome {
  switch (complete.outcome) {
    case "success":
      if (complete.result === undefined) {
        throw unexpected("a tool call that succeeded holds no result");
      }
      return { kind: "succeeded", result: complete.result };
    case "failure":
      if (complete.error === undefined) {
        throw unexpected("a tool call that failed holds no error");
      }
      return { kind: "failed", error: complete.error };
    default:
      return { kind: "unknown", word: complete.outcome };
  }
}

function readAgentEvent(agent: AgentEvent, event: SessionEvent): RunEvent {
  const kind = agent.kind;
  switch (kind.case) {
    case undefined:
      throw unexpected("an agent event holds no kind");
    case "unknown":
      return unknownEvent(kind.value);
    case "textDelta":
      return { kind: "text", agent: agentId(agent), text: kind.value.content };
    case "reasoning":
      return { kind: "reasoning", agent: agentId(agent), text: kind.value.content };
    case "toolStart":
      return {
        kind: "toolStarted",
        agent: agentId(agent),
        call: toolCallId(kind.value.toolCallId),
        tool: toolName(kind.value.toolName),
      };
    case "toolComplete":
      return {
        kind: "toolFinished",
        agent: agentId(agent),
        call: toolCallId(kind.value.toolCallId),
        tool: toolName(kind.value.toolName),
        outcome: toolOutcome(kind.value),
        durationMs: kind.value.durationMs,
      };
    case "approvalPending":
      return {
        kind: "approvalPending",
        agent: agentId(agent),
        decision: idFrom(DecisionId.parse, kind.value.decisionId, "an approval's decision id is blank"),
        tool: toolName(kind.value.toolName),
        mcpServer: kind.value.toolNamespace,
        arguments: kind.value.arguments ?? {},
        expiresAt: kind.value.expiresAt,
      };
    default:
      return keptWhole(agent.type, event);
  }
}

/**
 * Reads a lifecycle event as B12, B27 and B35 say: `queued` and the four
 * endings are read, every other kind kept whole, `observers_reset` among them.
 */
function readLifecycleEvent(lifecycle: LifecycleEvent, event: SessionEvent): RunEvent {
  const kind = lifecycle.kind;
  switch (kind.case) {
    case undefined:
      throw unexpected("a lifecycle event holds no kind");
    case "unknown":
      return unknownEvent(kind.value);
    case "queued":
      return { kind: "queued" };
    case "finished":
      return { kind: "ended", ending: { kind: "finished", usage: usageFromProto(kind.value.usage) } };
    case "cancelled":
      return {
        kind: "ended",
        ending: {
          kind: "cancelled",
          cause: cancelCause(kind.value.cause),
          reason: kind.value.reason,
          usage: usageFromProto(kind.value.usage),
        },
      };
    case "failed":
      return {
        kind: "ended",
        ending: { kind: "failed", message: kind.value.error, usage: usageFromProto(kind.value.usage) },
      };
    case "parked":
      return {
        kind: "ended",
        ending: {
          kind: "parked",
          checkpoint: idFrom(CheckpointRef.parse, kind.value.checkpoint, "a parked run's checkpoint is blank"),
          usage: usageFromProto(kind.value.usage),
        },
      };
    default:
      return keptWhole(lifecycle.type, event);
  }
}

/** Reads a session event as rule B12 says. */
export function runEventFromSessionEvent(event: SessionEvent): RunEvent {
  const payload = event.payload;
  switch (payload.case) {
    case undefined:
      throw unexpected("an event holds no payload");
    case "unknown":
      return unknownEvent(payload.value);
    case "agent":
      return readAgentEvent(payload.value, event);
    case "lifecycle":
      return readLifecycleEvent(payload.value, event);
  }
}

/** The event's place on its session's stream. */
export function eventPosition(event: SessionEvent): Position {
  return positionFrom(event.id, event.seq, "an event's id is blank", "an event's number is zero");
}

/** The place an event reference names. */
export function positionFromRef(ref: EventRef): Position {
  return positionFrom(ref.id, ref.seq, "a closing's event id is blank", "a closing's event number is zero");
}

function positionFrom(id: string, seq: bigint, blankId: string, zeroSeq: string): Position {
  const event = idFrom(EventId.parse, id, blankId);
  if (seq === 0n) {
    throw unexpected(zeroSeq);
  }
  return { event, sequence: Sequence.of(seq) };
}

/** A run and the last event read of it: where a later read opens (B8.5). */
export interface ResumePoint {
  readonly run: RunId;
  readonly after: Position | undefined;
}

/** A refusal no try can change, read by its code alone (B9.3), or none to try again. */
function streamRefusal(error: unknown): RunStreamError | undefined {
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
      return RunStreamError.runNotFound();
    case Code.InvalidArgument:
      return RunStreamError.refused();
    default:
      return RunStreamError.internal(codeName(connectError.code));
  }
}

/**
 * A run's events, read after a position or from the run's start. It reopens
 * a stream that drops after the last event read (B9), and ends at the end
 * of the run's stream or a refusal no try can change. A refusal rejects one
 * `next()`, and the stream ends after it.
 */
export class RunEvents implements AsyncIterableIterator<RunEvent> {
  readonly #run: RunId;
  #position: Position | undefined;
  readonly #connection: Connection<FollowRunResponse>;
  readonly #clock: Clock;
  /** When AURA last served this read, or when the read was made until it has. */
  #auraServedAt: number;
  /** When the stream being read opened, and when AURA had last served the read before it. */
  #opened: { at: number; auraServedBefore: number } | undefined;

  constructor(rpc: Rpc, clock: Clock, run: RunId, after: Position | undefined, filter: EventTypeFilter) {
    this.#run = run;
    this.#position = after;
    this.#clock = clock;
    this.#auraServedAt = clock.now();
    this.#connection = new Connection(clock, (signal) => {
      this.#opened = { at: clock.now(), auraServedBefore: this.#auraServedAt };
      const request = create(FollowRunRequestSchema, {
        runId: run.text,
        includeTypes: includeTypes(filter),
        skipTypes: skipTypes(filter),
      });
      if (this.#position !== undefined) {
        request.after = create(EventRefSchema, {
          id: this.#position.event.text,
          seq: this.#position.sequence.value,
        });
      }
      return rpc.followRun(request, { signal });
    });
  }

  get run(): RunId {
    return this.#run;
  }

  /** The last event read, or where the read opened until one is read (B8.4). */
  get position(): Position | undefined {
    return this.#position;
  }

  /** When AURA last served this read, on the client's clock (B22.1). */
  get auraServedAt(): number {
    return this.#auraServedAt;
  }

  /**
   * Notes that AURA served the read with the given message (B22.1), unless
   * it closes a stream that opened less than 45s ago (B22.5). Such a stream
   * was not served, so the read goes back to when AURA last served it
   * before the stream opened.
   */
  #noteServed(message: FollowRunResponse): void {
    const now = this.#clock.now();
    const opened = this.#opened;
    this.#auraServedAt =
      message.item.case === "closing" && opened !== undefined && now - opened.at < SILENCE_LIMIT_MS
        ? opened.auraServedBefore
        : now;
  }

  resumePoint(): ResumePoint {
    return { run: this.#run, after: this.#position };
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async return(): Promise<IteratorResult<RunEvent>> {
    this.#connection.end();
    return { done: true, value: undefined };
  }

  async next(): Promise<IteratorResult<RunEvent>> {
    for (;;) {
      const outcome = await this.#connection.next();
      switch (outcome.kind) {
        case "ended":
          return { done: true, value: undefined };
        case "endedByAura":
          this.#connection.end();
          return { done: true, value: undefined };
        case "stopped": {
          const refusal = streamRefusal(outcome.failure);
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
      this.#noteServed(outcome.message);
      const item = outcome.message.item;
      switch (item.case) {
        case undefined:
        case "heartbeat":
          continue;
        case "gap":
          this.#connection.itemGiven();
          return { done: false, value: { kind: "gap" } };
        case "closing":
          if (item.value.resumeAfter !== undefined) {
            try {
              this.#position = positionFromRef(item.value.resumeAfter);
            } catch (error) {
              this.#connection.end();
              throw RunStreamError.transport(error as TransportError);
            }
          }
          this.#connection.reopen();
          continue;
        case "event": {
          let position: Position;
          let event: RunEvent;
          try {
            position = eventPosition(item.value);
            event = runEventFromSessionEvent(item.value);
          } catch (error) {
            this.#connection.end();
            throw RunStreamError.transport(error as TransportError);
          }
          this.#position = position;
          this.#connection.itemGiven();
          return { done: false, value: event };
        }
      }
    }
  }
}
