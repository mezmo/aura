// Watching what the runtime tells an operator: journals that keep refusing
// an event their session owes them, and starts refused before their run was
// admitted (B40).

import { Code, ConnectError } from "@connectrpc/connect";
import { create } from "@bufbuild/protobuf";
import {
  type RuntimeEvent as RuntimeEventMessage,
  type SessionJournalStalled as SessionJournalStalledMessage,
  type StartRefused as StartRefusedMessage,
  type WatchRuntimeResponse,
  WatchRuntimeRequestSchema,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { Connection } from "./connection.js";
import { RuntimeWatchError, TransportError } from "./errors.js";
import { EventType } from "./events.js";
import { AgentName, EventId, RunId, SessionId } from "./ids.js";
import { codeName, neverReachedAura } from "./transport.js";
import type { WatchContext } from "./watch.js";

/** The type of a runtime event, as a program names it in a filter, by its wire name. */
export type RuntimeEventType = "session_journal_stalled" | "start_refused";

/** A set of runtime event types: at least one, each once. */
export class RuntimeEventTypes {
  readonly #types = new Set<RuntimeEventType>();

  constructor(first: RuntimeEventType, ...rest: RuntimeEventType[]) {
    for (const type of [first, ...rest]) {
      this.#types.add(type);
    }
  }

  with(type: RuntimeEventType): this {
    this.#types.add(type);
    return this;
  }

  has(type: RuntimeEventType): boolean {
    return this.#types.has(type);
  }

  /** The names, sorted. */
  names(): string[] {
    return [...this.#types].sort();
  }
}

/** Which runtime events the watch asks AURA for, by type. */
export type RuntimeEventFilter =
  | { readonly kind: "every" }
  | { readonly kind: "only"; readonly types: RuntimeEventTypes }
  | { readonly kind: "allBut"; readonly types: RuntimeEventTypes };

export const EVERY_RUNTIME_EVENT: RuntimeEventFilter = { kind: "every" };

/** The kind of a journal store's refusal, as AURA names it, or a word newer than the client. */
export type StoreRefusalClass =
  | "backend_unavailable"
  | "invalid_url"
  | "connect"
  | "connect_timeout"
  | "request"
  | "recoverable"
  | "decode"
  | "conflict"
  | { readonly unknown: string };

const STORE_REFUSAL_CLASSES: readonly string[] = [
  "backend_unavailable",
  "invalid_url",
  "connect",
  "connect_timeout",
  "request",
  "recoverable",
  "decode",
  "conflict",
];

/** Where a refused start came in, or a word newer than the client. */
export type StartIngress = "runs_api" | "chat_completions" | "runtime_service" | { readonly unknown: string };

const START_INGRESSES: readonly string[] = ["runs_api", "chat_completions", "runtime_service"];

/** Why AURA refused a start before its run was admitted, or a word newer than the client. */
export type RefusedStartReason =
  | "invalid_request"
  | "agent_not_found"
  | "agent_required"
  | "session_busy"
  | "session_claimed"
  | "agent_mismatch"
  | "client_tools_not_taken"
  | "mcp_server_not_allowed"
  | "liveness_policy_unsupported"
  | "shutting_down"
  | "store_unavailable"
  | "internal_error"
  | { readonly unknown: string };

const REFUSED_START_REASONS: readonly string[] = [
  "invalid_request",
  "agent_not_found",
  "agent_required",
  "session_busy",
  "session_claimed",
  "agent_mismatch",
  "client_tools_not_taken",
  "mcp_server_not_allowed",
  "liveness_policy_unsupported",
  "shutting_down",
  "store_unavailable",
  "internal_error",
];

/** A word the client knows as itself, and a newer one kept with the word (B40.4). */
function knownWord<T extends string>(word: string, known: readonly string[]): T | { readonly unknown: string } {
  return known.includes(word) ? (word as T) : { unknown: word };
}

/** A journal store refused, again, an event a session owes its journal. */
export interface SessionJournalStalled {
  readonly session: SessionId;
  /** The run the refused event belongs to. */
  readonly run: RunId | undefined;
  /** The id the refused event has once it lands on the session's stream. */
  readonly event: EventId;
  readonly eventType: EventType | undefined;
  /** The try's number among the event's tries, from 1. */
  readonly attempt: number;
  readonly refusalClass: StoreRefusalClass;
}

/** A start AURA refused before its run was admitted. */
export interface RefusedStart {
  readonly ingress: StartIngress;
  /** The session the start named. */
  readonly session: SessionId | undefined;
  /** The agent the start named, or on a chat completion the model it named. */
  readonly agent: AgentName | undefined;
  readonly reason: RefusedStartReason;
  /**
   * The HTTP status the refusal was answered with, or for a start on the
   * runtime contract the one `POST /aura/runs` answers the same refusal with.
   */
  readonly status: number;
}

/** What the runtime tells an operator. */
export type RuntimeEvent =
  | { readonly kind: "sessionJournalStalled"; readonly stalled: SessionJournalStalled }
  | { readonly kind: "startRefused"; readonly refused: RefusedStart }
  /** A kind newer than this client: its type name and the event's JSON. */
  | { readonly kind: "unknown"; readonly eventType: string; readonly json: string };

/** What the runtime watch read next. */
export type RuntimeActivity =
  | { readonly kind: "event"; readonly event: RuntimeEvent }
  /** Runtime events skipped here, with AURA's count, or none when nobody counted them. */
  | { readonly kind: "missed"; readonly missedEvents: bigint | undefined };

function unexpected(diagnostic: string): TransportError {
  return TransportError.unexpectedResponse(diagnostic);
}

function parsedOr<T>(read: () => T, diagnostic: string): T {
  try {
    return read();
  } catch {
    throw unexpected(diagnostic);
  }
}

/** A session id in the form AURA gives one (B4.3, B40.6). */
function sessionId(text: string): SessionId {
  return parsedOr(() => SessionId.parse(text), "a session id is not in the form AURA gives one");
}

/**
 * The stall as AURA sent it, its ids and its event type read as a program's
 * are, and its refusal class kept whatever its word (B40.2, B40.4, B40.6).
 */
function sessionJournalStalled(stalled: SessionJournalStalledMessage): SessionJournalStalled {
  const run = stalled.runId;
  const eventType = stalled.eventType;
  return {
    session: sessionId(stalled.sessionId),
    run: run === undefined ? undefined : parsedOr(() => RunId.parse(run), "a stalled journal's run is not a run id"),
    event: parsedOr(() => EventId.parse(stalled.eventId), "a stalled journal's event is not an event id"),
    eventType:
      eventType === undefined
        ? undefined
        : parsedOr(() => EventType.parse(eventType), "a stalled journal's event type is not an event type"),
    attempt: stalled.attempt,
    refusalClass: knownWord<Exclude<StoreRefusalClass, object>>(stalled.refusalClass, STORE_REFUSAL_CLASSES),
  };
}

/**
 * The refused start as AURA sent it, its words kept whatever they are, a
 * blank agent read as none, and its status an HTTP status from 100 to 999
 * (B40.3 to B40.6).
 */
function refusedStart(refused: StartRefusedMessage): RefusedStart {
  if (!Number.isInteger(refused.status) || refused.status < 100 || refused.status > 999) {
    throw unexpected("a refused start's status is not an HTTP status");
  }
  const session = refused.sessionId;
  const agent = refused.agent;
  let agentName: AgentName | undefined;
  try {
    agentName = agent === undefined ? undefined : AgentName.parse(agent);
  } catch {
    agentName = undefined;
  }
  return {
    ingress: knownWord<Exclude<StartIngress, object>>(refused.ingress, START_INGRESSES),
    session: session === undefined ? undefined : sessionId(session),
    agent: agentName,
    reason: knownWord<Exclude<RefusedStartReason, object>>(refused.reason, REFUSED_START_REASONS),
    status: refused.status,
  };
}

/** One runtime event, of a kind this client reads or a newer one (B40.2, B40.3, B40.7). */
function runtimeEvent(event: RuntimeEventMessage): RuntimeEvent {
  const kind = event.kind;
  switch (kind.case) {
    case "sessionJournalStalled":
      return { kind: "sessionJournalStalled", stalled: sessionJournalStalled(kind.value) };
    case "startRefused":
      return { kind: "startRefused", refused: refusedStart(kind.value) };
    case "unknown":
      return { kind: "unknown", eventType: kind.value.type, json: kind.value.json };
    case undefined:
      throw unexpected("a runtime event holds no kind");
  }
}

/** Whether the watch owes the program a `Missed` (B40.11). */
type MissedEvents = "nothingSentYet" | "allTold" | "untold";

/**
 * What the runtime tells an operator, from the moment the watch opens
 * (B40). It reopens a stream that drops, yielding one `Missed` before the
 * first item after a stop once AURA has sent anything (B40.11), and ends at
 * a refusal no try can change (B40.12).
 */
export class RuntimeWatch implements AsyncIterableIterator<RuntimeActivity> {
  readonly #connection: Connection<WatchRuntimeResponse>;
  #missed: MissedEvents = "nothingSentYet";
  #itemAfterMissed: RuntimeActivity | undefined;

  /** @internal */
  constructor(context: WatchContext, filter: RuntimeEventFilter) {
    // Every open sends the same filter, a reopen included (B40.1).
    const request = create(WatchRuntimeRequestSchema, {
      includeTypes: filter.kind === "only" ? filter.types.names() : [],
      skipTypes: filter.kind === "allBut" ? filter.types.names() : [],
    });
    this.#connection = new Connection(context.clock, (signal) => context.rpc.watchRuntime(request, { signal }));
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async return(): Promise<IteratorResult<RuntimeActivity>> {
    this.#connection.end();
    this.#itemAfterMissed = undefined;
    return { done: true, value: undefined };
  }

  /**
   * The next item: an event gives the event, and a `resync` gives `Missed`
   * with AURA's count. A heartbeat gives nothing, and so does a message of a
   * kind newer than the client, which reads with no item (B40.8, B40.10). A
   * message that cannot be read ends the watch with the error (B40.6).
   */
  async next(): Promise<IteratorResult<RuntimeActivity>> {
    if (this.#connection.ended) {
      this.#itemAfterMissed = undefined;
      return { done: true, value: undefined };
    }
    if (this.#itemAfterMissed !== undefined) {
      const item = this.#itemAfterMissed;
      this.#itemAfterMissed = undefined;
      return { done: false, value: item };
    }
    for (;;) {
      const outcome = await this.#connection.next();
      switch (outcome.kind) {
        case "ended":
          return { done: true, value: undefined };
        case "endedByAura":
          this.#stopped(undefined);
          continue;
        case "stopped":
          this.#stopped(outcome.failure);
          continue;
        case "message":
          break;
      }
      if (this.#missed === "nothingSentYet") {
        this.#missed = "allTold";
      }
      const item = outcome.message.item;
      let activity: RuntimeActivity;
      switch (item.case) {
        case undefined:
        case "heartbeat":
          continue;
        case "closing":
          this.#stopped(undefined);
          continue;
        case "resync":
          activity = { kind: "missed", missedEvents: item.value.missedEvents };
          break;
        case "event":
          try {
            activity = { kind: "event", event: runtimeEvent(item.value) };
          } catch (error) {
            this.#connection.end();
            throw RuntimeWatchError.transport(error as TransportError);
          }
          break;
      }
      return { done: false, value: this.#give(activity) };
    }
  }

  #give(activity: RuntimeActivity): RuntimeActivity {
    this.#connection.itemGiven();
    if (this.#missed === "untold") {
      this.#missed = "allTold";
      this.#itemAfterMissed = activity;
      return { kind: "missed", missedEvents: undefined };
    }
    return activity;
  }

  /** After a stream that stopped, sets the watch to open it again, or throws the refusal that ends it (B40.11, B40.12). */
  #stopped(failure: unknown): void {
    const refusal = runtimeWatchRefusal(failure);
    if (refusal !== undefined) {
      this.#connection.end();
      throw refusal;
    }
    if (this.#missed === "allTold") {
      this.#missed = "untold";
    }
    this.#connection.reopen();
  }
}

/**
 * The refusal that ends the runtime watch, or none for a failure a later
 * try can get past, read by its code alone (B40.12). A call that never
 * reached AURA, and AURA's `UNAVAILABLE`, are tried again.
 * `INVALID_ARGUMENT` refuses the watch's filter, and every other code is
 * AURA's own failure. A refusal keeps none of AURA's words (B19.4).
 */
function runtimeWatchRefusal(error: unknown): RuntimeWatchError | undefined {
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
    case Code.InvalidArgument:
      return RuntimeWatchError.refused();
    default:
      return RuntimeWatchError.internal(codeName(connectError.code));
  }
}
