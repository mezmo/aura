// The session watch (B14) and the run watch (B11.4, B9.4 to B9.6).

import { Code, ConnectError } from "@connectrpc/connect";
import { create } from "@bufbuild/protobuf";
import {
  type Session as SessionMessage,
  type SessionChange,
  type SessionEvent as SessionEventMessage,
  type SessionsSnapshot,
  SessionState,
  type WatchRunsResponse,
  WatchRunsRequestSchema,
  type WatchSessionsResponse,
  WatchSessionsRequestSchema,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import type { Clock } from "./clock.js";
import { Connection } from "./connection.js";
import { RunWatchError, SessionWatchError, TransportError } from "./errors.js";
import {
  EVERY_EVENT,
  type EventTypeFilter,
  type EventTypes,
  includeTypes,
  type RunEvent,
  runEventFromSessionEvent,
  skipTypes,
} from "./events.js";
import { AgentName, RunId, SessionId } from "./ids.js";
import { Labels } from "./labels.js";
import { runSummaryFromProto, type RunSummary } from "./run.js";
import { codeName, neverReachedAura, type Rpc } from "./transport.js";

/** What the watches need from the client. */
export interface WatchContext {
  readonly rpc: Rpc;
  readonly clock: Clock;
}

/** A session's live run (B17.4). Only a running run carries the approval flag (B17.5). */
export type RunView =
  | { readonly kind: "preparing"; readonly id: RunId }
  | { readonly kind: "running"; readonly id: RunId; readonly waitsOnApproval: boolean }
  | { readonly kind: "stopping"; readonly id: RunId };

/** What a session is doing (B17.4). */
export type SessionActivity =
  | { readonly kind: "ended" }
  | { readonly kind: "parked" }
  | { readonly kind: "active"; readonly run: RunView };

/** One session as the watch reads it. */
export interface SessionView {
  readonly id: SessionId;
  readonly agent: AgentName;
  readonly activity: SessionActivity;
  /** Its newest run's labels (B17.3). */
  readonly labels: Labels;
}

function unexpected(diagnostic: string): TransportError {
  return TransportError.unexpectedResponse(diagnostic);
}

/** A session id in the form AURA gives one (B17.7). */
function sessionId(text: string): SessionId {
  try {
    return SessionId.parse(text);
  } catch {
    throw unexpected("a session id is not in the form AURA gives one");
  }
}

function newestRun(session: SessionMessage): string | undefined {
  return session.currentRun ?? session.lastRun;
}

/** A session's state as its activity (B17.4, B17.6). */
function sessionActivity(state: SessionState, currentRun: string | undefined): SessionActivity {
  const liveRun = (): RunId => {
    if (currentRun === undefined) {
      throw unexpected("a session with a live run names no current run");
    }
    try {
      return RunId.parse(currentRun);
    } catch {
      throw unexpected("a session's current run is not a run id");
    }
  };
  switch (state) {
    case SessionState.PREPARING:
      return { kind: "active", run: { kind: "preparing", id: liveRun() } };
    case SessionState.RUNNING:
      return { kind: "active", run: { kind: "running", id: liveRun(), waitsOnApproval: false } };
    case SessionState.BLOCKED:
      return { kind: "active", run: { kind: "running", id: liveRun(), waitsOnApproval: true } };
    case SessionState.STOPPING:
      return { kind: "active", run: { kind: "stopping", id: liveRun() } };
    case SessionState.DONE:
      return { kind: "ended" };
    case SessionState.PARKED:
      return { kind: "parked" };
    default:
      throw unexpected("a session's state is not one AURA sends");
  }
}

function sessionView(id: SessionId, session: SessionMessage, labels: Labels): SessionView {
  let agent: AgentName;
  try {
    agent = AgentName.parse(session.agent);
  } catch {
    throw unexpected("a session's agent is not an agent name");
  }
  return { id, agent, activity: sessionActivity(session.state, session.currentRun), labels };
}

/** Every session the watch holds, by id (B14.2). */
export class SessionsView {
  readonly #sessions = new Map<string, SessionView>();

  /** The sessions, by id in byte order. */
  sessions(): SessionView[] {
    return [...this.#sessions.keys()]
      .sort((left, right) => (left < right ? -1 : left > right ? 1 : 0))
      .map((id) => this.#sessions.get(id) as SessionView);
  }

  session(id: SessionId): SessionView | undefined {
    return this.#sessions.get(id.text);
  }

  clone(): SessionsView {
    const copy = new SessionsView();
    for (const [id, view] of this.#sessions) {
      copy.#sessions.set(id, view);
    }
    return copy;
  }

  /** Every session of a snapshot, each with its newest run's labels (B14.1, B17.3). */
  static fromSnapshot(snapshot: SessionsSnapshot): SessionsView {
    const runsById = new Map<string, RunSummary>();
    for (const run of snapshot.runs) {
      const summary = runSummaryFromProto(run);
      runsById.set(summary.id.text, summary);
    }
    const view = new SessionsView();
    for (const session of snapshot.sessions) {
      const id = sessionId(session.sessionId);
      const newest = newestRun(session);
      const run = newest === undefined ? undefined : runsById.get(newest);
      if (run === undefined) {
        throw unexpected("the snapshot does not hold a session's newest run");
      }
      runsById.delete(newest as string);
      view.#sessions.set(id.text, sessionView(id, session, run.labels));
    }
    return view;
  }

  /** Applies a change (B14.5), or says it changed nothing. */
  apply(change: SessionChange): "applied" | "ignored" {
    const run = change.run === undefined ? undefined : runSummaryFromProto(change.run);
    const session = change.session;
    if (session === undefined) {
      if (change.event === undefined) {
        throw unexpected("a session change holds no event");
      }
      this.#sessions.delete(sessionId(change.event.sessionId).text);
      return "applied";
    }
    const id = sessionId(session.sessionId);
    const runIsNewest = run !== undefined && newestRun(session) === run.id.text;
    const known = this.#sessions.get(id.text);
    let labels: Labels;
    if (run !== undefined && runIsNewest) {
      labels = run.labels;
    } else if (known !== undefined) {
      labels = known.labels;
    } else if (run !== undefined) {
      // A change for an older run, of a session the set does not hold: the
      // newest run's change follows it. The row is still read, so a row AURA
      // would never send is an unexpected response.
      sessionView(id, session, new Labels());
      return "ignored";
    } else {
      throw unexpected("a change of a session the watch does not hold names no run");
    }
    this.#sessions.set(id.text, sessionView(id, session, labels));
    return "applied";
  }
}

/**
 * The session watch: the whole set of sessions, first from AURA's snapshot,
 * then after each change (B14). It reopens a stream that drops, starting
 * over from the next snapshot (B9.4), and ends at a refusal no try can
 * change (B9.3).
 */
export class SessionWatch implements AsyncIterableIterator<SessionsView> {
  #view = new SessionsView();
  #snapshotRead = false;
  readonly #connection: Connection<WatchSessionsResponse>;

  constructor(context: WatchContext) {
    this.#connection = new Connection(context.clock, (signal) =>
      context.rpc.watchSessions(create(WatchSessionsRequestSchema, {}), { signal }),
    );
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async return(): Promise<IteratorResult<SessionsView>> {
    this.#connection.end();
    return { done: true, value: undefined };
  }

  async next(): Promise<IteratorResult<SessionsView>> {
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
      const item = outcome.message.item;
      let read: "applied" | "ignored";
      try {
        switch (item.case) {
          case undefined:
          case "heartbeat":
            continue;
          case "resync":
            this.#snapshotRead = false;
            continue;
          case "closing":
            this.#stopped(undefined);
            continue;
          case "sessions":
            this.#view = SessionsView.fromSnapshot(item.value);
            this.#snapshotRead = true;
            read = "applied";
            break;
          case "change":
            if (!this.#snapshotRead) {
              throw unexpected("a session change came before the snapshot of its stream");
            }
            read = this.#view.apply(item.value);
            break;
        }
      } catch (error) {
        this.#connection.end();
        throw SessionWatchError.transport(error as TransportError);
      }
      if (read === "ignored") {
        continue;
      }
      this.#connection.itemGiven();
      return { done: false, value: this.#view.clone() };
    }
  }

  #stopped(failure: unknown): void {
    const refusal = sessionWatchRefusal(failure);
    if (refusal !== undefined) {
      this.#connection.end();
      throw refusal;
    }
    this.#snapshotRead = false;
    this.#connection.reopen();
  }
}

function sessionWatchRefusal(error: unknown): SessionWatchError | undefined {
  if (error === undefined) {
    return undefined;
  }
  const connectError = ConnectError.from(error);
  if (neverReachedAura(connectError) || connectError.code === Code.Unavailable) {
    return undefined;
  }
  return SessionWatchError.internal(codeName(connectError.code));
}

/** An item of the run watch. */
export type RunActivity =
  | { readonly kind: "event"; readonly run: RunId; readonly session: SessionId; readonly event: RunEvent }
  /** Events skipped, with AURA's count, or none when nobody counted them (B9.4, B11.4). */
  | { readonly kind: "missed"; readonly missedEvents: bigint | undefined };

/** Whether the run watch owes the program a `Missed` (B9.6). */
type MissedEvents = "nothingSentYet" | "allTold" | "untold";

/** A watch of every run's events, to be set up then opened. */
export class WatchRuns {
  #filter: EventTypeFilter = EVERY_EVENT;
  readonly #context: WatchContext;

  /** @internal */
  constructor(context: WatchContext) {
    this.#context = context;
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

  events(): RunWatch {
    return new RunWatch(this.#context, this.#filter);
  }
}

/**
 * The run watch: every run's events, with a filter by type. It reopens a
 * stream that drops, yielding one `Missed` before the first item after a
 * stop once AURA has sent anything (B9.6), and ends at a refusal no try can
 * change (B9.3).
 */
export class RunWatch implements AsyncIterableIterator<RunActivity> {
  readonly #connection: Connection<WatchRunsResponse>;
  #missed: MissedEvents = "nothingSentYet";
  #itemAfterMissed: RunActivity | undefined;

  /** @internal */
  constructor(context: WatchContext, filter: EventTypeFilter) {
    // Every open sends the same filter, a reopen included (B11.5).
    this.#connection = new Connection(context.clock, (signal) =>
      context.rpc.watchRuns(
        create(WatchRunsRequestSchema, { includeTypes: includeTypes(filter), skipTypes: skipTypes(filter) }),
        { signal },
      ),
    );
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async return(): Promise<IteratorResult<RunActivity>> {
    this.#connection.end();
    this.#itemAfterMissed = undefined;
    return { done: true, value: undefined };
  }

  async next(): Promise<IteratorResult<RunActivity>> {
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
      let activity: RunActivity;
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
            activity = runActivity(item.value);
          } catch (error) {
            this.#connection.end();
            throw RunWatchError.transport(error as TransportError);
          }
          break;
      }
      return { done: false, value: this.#give(activity) };
    }
  }

  #give(activity: RunActivity): RunActivity {
    this.#connection.itemGiven();
    if (this.#missed === "untold") {
      this.#missed = "allTold";
      this.#itemAfterMissed = activity;
      return { kind: "missed", missedEvents: undefined };
    }
    return activity;
  }

  #stopped(failure: unknown): void {
    const refusal = runWatchRefusal(failure);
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

function runActivity(event: SessionEventMessage): RunActivity {
  if (event.runId === undefined) {
    throw unexpected("an event on the run watch belongs to no run");
  }
  let run: RunId;
  try {
    run = RunId.parse(event.runId);
  } catch {
    throw unexpected("an event's run is not a run id");
  }
  const session = sessionId(event.sessionId);
  return { kind: "event", run, session, event: runEventFromSessionEvent(event) };
}

function runWatchRefusal(error: unknown): RunWatchError | undefined {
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
      return RunWatchError.refused();
    default:
      return RunWatchError.internal(codeName(connectError.code));
  }
}
