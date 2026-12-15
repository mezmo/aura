// The client: how it is built (B1, B2), the headers on every call (B3), and
// its calls.

import { Code, ConnectError, createClient, type Interceptor, type Transport } from "@connectrpc/connect";
import { createConnectTransport, createGrpcWebTransport } from "@connectrpc/connect-web";
import { RuntimeService, type StartRunResponse } from "./gen/aura/runtime/v1/runtime_pb.js";
import { CONTRACT_VERSION } from "./gen/contract_version.js";
import { create } from "@bufbuild/protobuf";
import { CancelRunRequestSchema, ListRunsRequestSchema } from "./gen/aura/runtime/v1/runtime_pb.js";
import { ClaimTokens } from "./claim.js";
import { type Clock, realClock } from "./clock.js";
import {
  CancelError,
  ClientBuildError,
  ConfigError,
  HeaderValueError,
  ReadError,
  ReplyError,
  RunStreamError,
  StartError,
  StartRefusal,
  TransportError,
  UrlError,
} from "./errors.js";
import { EVERY_EVENT, type EventTypeFilter, type EventTypes, type ResumePoint, RunEvents } from "./events.js";
import { authorizationValue, BearerToken, type ExtraHeader, extraHeaderValue } from "./headers.js";
import { type DecisionId, type Position, RunId, type SessionId } from "./ids.js";
import type { Labels } from "./labels.js";
import { type RunListing, runs, runsWithLabels } from "./listing.js";
import { readWholeRun, type Reply } from "./reply.js";
import {
  answerApproval,
  type ApprovalAnswer,
  type CancelOutcome,
  cancelOutcomeFromProto,
  type CancelReason,
  Run,
  runSummaryFromProto,
  type StartOutcome,
} from "./run.js";
import { FollowSession, type SessionReadContext } from "./session.js";
import { History, type KeyOrigin, MessageAuthor, Prompt, type StartRequest, type StartRun, startRequest } from "./start.js";
import { type IdempotencyKey, StartRetryPolicy, startPolicyTries } from "./idempotency.js";
import { newestRunOfEachGroup, type NewestRuns, type RunGroups } from "./recovery.js";
import { AnswerInRounds } from "./rounds.js";
import { EVERY_RUNTIME_EVENT, type RuntimeEventFilter, RuntimeWatch } from "./runtime-watch.js";
import type { ToolsVia } from "./tools.js";
import { SessionWatch, WatchRuns } from "./watch.js";
import { codeName, neverReachedAura, type Rpc, refusalWord, transportError } from "./transport.js";
import { type HttpUrl, parseHttpUrl, parsedUrl, redactedUrl } from "./url.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/** The waits before a start is sent again: 500ms, then 1s (B28.3). */
const WAITS_BEFORE_START_RETRIES_MS = [500, 1_000];

const DEFAULT_UNREACHABLE_LIMIT_MS = 60_000;

let urlOfBase: (baseUrl: BaseUrl) => HttpUrl;

/** Where AURA serves the contract. It prints without its userinfo or query (B19.3). */
export class BaseUrl {
  readonly #url: HttpUrl;

  static {
    urlOfBase = (baseUrl) => baseUrl.#url;
  }

  private constructor(url: HttpUrl) {
    this.#url = url;
  }

  /** An absolute `http` or `https` URL (B2.1). */
  static parse(text: string): BaseUrl {
    return new BaseUrl(parseHttpUrl(text));
  }

  toString(): string {
    return redactedUrl(this.#url);
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return `BaseUrl(${this.toString()})`;
  }
}

/**
 * The wire protocol (B2.2), each with the binary proto codec. gRPC needs
 * HTTP/2 trailers, which `fetch` does not give, so a client of this SDK
 * cannot be built for it.
 */
export type Protocol = "connect" | "grpc" | "grpc_web";

interface Settings {
  readonly baseUrl: BaseUrl;
  readonly bearerToken: BearerToken | undefined;
  readonly extraHeaders: readonly ExtraHeader[];
  readonly protocol: Protocol;
  readonly unreachableLimitMs: number;
  readonly clock: Clock;
}

/** How a client is made. */
export class AuraBuilder {
  #bearerToken: BearerToken | undefined;
  readonly #extraHeaders: ExtraHeader[] = [];
  #protocol: Protocol = "connect";
  #unreachableLimitMs = DEFAULT_UNREACHABLE_LIMIT_MS;
  #clock: Clock = realClock;

  constructor(readonly baseUrl: BaseUrl) {}

  bearerToken(token: BearerToken): this {
    this.#bearerToken = token;
    return this;
  }

  /** Adds a header to every call. Values given for one name go in the order given (B3.3). */
  header(header: ExtraHeader): this {
    this.#extraHeaders.push(header);
    return this;
  }

  protocol(protocol: Protocol): this {
    this.#protocol = protocol;
    return this;
  }

  /** How long a reply's wait goes without reaching AURA (B22.3). */
  unreachableLimit(ms: number): this {
    this.#unreachableLimitMs = ms;
    return this;
  }

  /** The clock every wait of the client goes by: the platform's unless given. */
  clock(clock: Clock): this {
    this.#clock = clock;
    return this;
  }

  /**
   * Builds the client from values already checked, so it can fail only in
   * the transport (B2.4).
   */
  build(): Aura {
    const settings: Settings = {
      baseUrl: this.baseUrl,
      bearerToken: this.#bearerToken,
      extraHeaders: [...this.#extraHeaders],
      protocol: this.#protocol,
      unreachableLimitMs: this.#unreachableLimitMs,
      clock: this.#clock,
    };
    return new Aura(createClient(RuntimeService, transportFor(settings)), settings);
  }
}

/** The headers every call carries (B3.1 to B3.3). */
function headersOnEveryCall(settings: Settings): Interceptor {
  return (next) => (request) => {
    request.header.set("x-aura-contract-version", String(CONTRACT_VERSION));
    if (settings.bearerToken !== undefined) {
      request.header.set("authorization", authorizationValue(settings.bearerToken));
    }
    for (const header of settings.extraHeaders) {
      request.header.append(header.name, extraHeaderValue(header));
    }
    return next(request);
  };
}

/**
 * The transport's base URL and its `fetch`. `fetch` refuses a URL that holds
 * a user or password, which HTTP never sends on the wire anyway, so the base
 * URL goes without them. The base URL's query goes on every call's URL, after
 * the call's path, so the URL is otherwise sent whole (B19.3).
 */
function fetchOptions(url: HttpUrl): { baseUrl: string; fetch: typeof fetch } {
  const parsed = parsedUrl(url);
  const baseUrl = `${parsed.protocol}//${parsed.host}${parsed.pathname.replace(/\/$/, "")}`;
  const query = parsed.search;
  return {
    baseUrl,
    fetch: (input, init) => {
      const target = typeof input === "string" || input instanceof URL ? `${String(input)}${query}` : input;
      return globalThis.fetch(target, init);
    },
  };
}

function transportFor(settings: Settings): Transport {
  const options = {
    ...fetchOptions(urlOfBase(settings.baseUrl)),
    useBinaryFormat: true,
    interceptors: [headersOnEveryCall(settings)],
  };
  switch (settings.protocol) {
    case "connect":
      return createConnectTransport(options);
    case "grpc_web":
      return createGrpcWebTransport(options);
    case "grpc":
      throw ClientBuildError.clientBuild("gRPC needs HTTP/2 trailers, which fetch does not give");
  }
}

/** A refusal of a start as B7.6 reads it. */
function startRefusal(error: ConnectError): StartError {
  if (neverReachedAura(error)) {
    return StartError.transport(transportError(error));
  }
  switch (refusalWord(error)) {
    case "session_busy":
      return StartError.refused("SessionBusy");
    case "session_claimed":
      return StartError.refused("SessionClaimed");
    case "agent_mismatch":
      return StartError.refused("AgentMismatch");
    case "agent_not_found":
      return StartError.refused("UnknownAgent");
    case "client_tools_not_taken":
      return StartError.refused("ClientToolsNotTaken");
  }
  switch (error.code) {
    case Code.InvalidArgument:
      return StartError.refused("InvalidRequest");
    case Code.Unavailable:
      return StartError.refused("Unavailable");
    default:
      return StartError.internal(codeName(error.code));
  }
}

/** Every way `Aura.startAndReply` can end (B21). */
export type ReplyOutcome =
  /** The run ended: the run AURA accepted or found by its key, and its reply (B21.2). */
  | { readonly kind: "replied"; readonly run: Run; readonly reply: Reply }
  /** AURA refused the start, and no run is read (B21.3). */
  | { readonly kind: "refused"; readonly refusal: StartRefusal }
  /** AURA's answer to the start never came back or could not be read; the run may have started (B21.4). */
  | { readonly kind: "startUnanswered"; readonly error: TransportError }
  /** The run started, but its reply could not be read (B21.5, B22.6). */
  | { readonly kind: "replyUnread"; readonly run: Run; readonly error: ReplyError };

/** A client of AURA's runtime contract. */
export class Aura {
  readonly #settings: Settings;
  /** What a session's read needs: the claim token the client keeps for each session it claimed (B20.4) among them. */
  readonly #sessionReadContext: SessionReadContext;

  /** @internal */
  constructor(
    readonly rpc: Rpc,
    settings: Settings,
  ) {
    this.#settings = settings;
    this.#sessionReadContext = { rpc, clock: settings.clock, claimTokens: new ClaimTokens() };
  }

  get clock(): Clock {
    return this.#settings.clock;
  }

  static builder(baseUrl: BaseUrl): AuraBuilder {
    return new AuraBuilder(baseUrl);
  }

  /**
   * A client from `AURA_URL` and, if set, `AURA_TOKEN` (B1). The environment
   * is the program's to give, since `process.env` is Node's alone.
   */
  static fromEnv(env: Readonly<Record<string, string | undefined>>, clock: Clock = realClock): Aura {
    const url = env["AURA_URL"];
    if (url === undefined) {
      throw ConfigError.missingUrl();
    }
    let baseUrl: BaseUrl;
    try {
      baseUrl = BaseUrl.parse(url);
    } catch (error) {
      if (error instanceof UrlError) {
        throw ConfigError.url(error);
      }
      throw error;
    }
    const builder = Aura.builder(baseUrl).clock(clock);
    const token = env["AURA_TOKEN"];
    if (token !== undefined) {
      try {
        builder.bearerToken(BearerToken.parse(token));
      } catch (error) {
        if (error instanceof HeaderValueError) {
          throw ConfigError.token(error);
        }
        throw error;
      }
    }
    try {
      return builder.build();
    } catch (error) {
      if (error instanceof ClientBuildError) {
        throw ConfigError.build(error);
      }
      throw error;
    }
  }

  get unreachableLimitMs(): number {
    return this.#settings.unreachableLimitMs;
  }

  /**
   * Starts a run and answers once AURA has accepted it (B7.5). A start that
   * never reached AURA is sent again with the same key, three tries in all
   * (B28.3).
   */
  async startRun(start: StartRun): Promise<StartOutcome> {
    const { request, headers, keyOrigin } = this.#startCall(start);
    const waits = [...WAITS_BEFORE_START_RETRIES_MS];
    let response;
    for (;;) {
      try {
        response = await this.rpc.startRun(request, { headers });
        break;
      } catch (thrown) {
        const error = ConnectError.from(thrown);
        const wait = neverReachedAura(error) ? waits.shift() : undefined;
        if (wait === undefined) {
          throw startRefusal(error);
        }
        await this.#settings.clock.sleep(wait);
      }
    }
    return this.#startOutcome(response, keyOrigin);
  }

  /**
   * Starts a run with the given key, trying the start again while AURA's
   * answer does not come, and answers once AURA has accepted the run or
   * found the run an earlier start with the key started (B37).
   *
   * The key replaces any the start was given, and every try carries it, so a
   * try sent after one that started the run gets that run back as
   * `foundByKey`. Each try is one call. A call that failed before AURA
   * answered, or that AURA has not answered by the policy's deadline, may
   * have started the run, so it is tried again. AURA's refusal, and an answer
   * that cannot be read, end the start at once. The waits between tries start
   * at the policy's first wait and double up to its longest, and no try
   * begins once the wait before it would end at or past the policy's window,
   * counted from when the first try began: the start then throws a
   * `StartError` of the case `Unanswered`, with how many tries it made.
   */
  async startRunWithRetries(
    start: StartRun,
    key: IdempotencyKey,
    policy: StartRetryPolicy = StartRetryPolicy.default(),
  ): Promise<StartOutcome> {
    const call = this.#startCall(start);
    const headers: [string, string][] = [
      ...call.headers.filter(([name]) => name !== "idempotency-key"),
      ["idempotency-key", key.text],
    ];
    const outcome = await startPolicyTries(policy).untilAnswered(this.clock, async (signal) => {
      try {
        return { response: await this.rpc.startRun(call.request, { headers, signal }) };
      } catch (thrown) {
        const error = ConnectError.from(thrown);
        // A call that never reached AURA may have started the run.
        return neverReachedAura(error) ? undefined : { refusal: startRefusal(error) };
      }
    });
    if (outcome.kind === "unanswered") {
      throw StartError.unanswered(outcome.tries);
    }
    if ("refusal" in outcome.answer) {
      throw outcome.answer.refusal;
    }
    return this.#startOutcome(outcome.answer.response, "givenByProgram");
  }

  /**
   * The request, headers and key of a start, as every try of it sends them,
   * with the claim token the client keeps for the session the start names by
   * its id (B20.6).
   */
  #startCall(start: StartRun): StartRequest {
    const session = start.targetSessionId();
    return startRequest(
      start,
      session === undefined ? undefined : this.#sessionReadContext.claimTokens.tokenForSession(session),
    );
  }

  /** AURA's answer to a start, as the run it accepted or the run it found by a key the program gave (B7.5, B28.4). */
  #startOutcome(response: StartRunResponse, keyOrigin: KeyOrigin): StartOutcome {
    if (response.run === undefined) {
      throw StartError.transport(TransportError.unexpectedResponse("a start's answer holds no run"));
    }
    let summary;
    try {
      summary = runSummaryFromProto(response.run);
    } catch (error) {
      throw StartError.transport(error as TransportError);
    }
    const run = new Run(summary, this.rpc);
    return response.foundByKey && keyOrigin === "givenByProgram"
      ? { kind: "foundByKey", run }
      : { kind: "started", run };
  }

  /**
   * Starts a run and reads its reply in one call (B21). Every way that can
   * end is one outcome, never an error beside it, and a started run is in
   * the outcome whether or not its reply could be read.
   */
  async startAndReply(start: StartRun): Promise<ReplyOutcome> {
    let run: Run;
    try {
      run = (await this.startRun(start)).run;
    } catch (error) {
      if (!(error instanceof StartError)) {
        throw error;
      }
      const refusal = StartRefusal.fromStartError(error);
      return refusal instanceof StartRefusal
        ? { kind: "refused", refusal }
        : { kind: "startUnanswered", error: refusal };
    }
    try {
      return { kind: "replied", run, reply: await this.followRun(run.id).reply() };
    } catch (error) {
      if (!(error instanceof ReplyError)) {
        throw error;
      }
      return { kind: "replyUnread", run, error };
    }
  }

  /** Every run whose labels hold every pair given, oldest first (B24.4 to B24.9). */
  runsWithLabels(labels: Labels): Promise<Run[]> {
    return runsWithLabels(this.rpc, labels);
  }

  /** The runs the listing selects, oldest first (B26). */
  runs(listing: RunListing): Promise<Run[]> {
    return runs(this.rpc, listing);
  }

  /**
   * The newest run of each group the given groups name, with how many runs
   * each group has, and the runs that are in no group (B39). Groups come in
   * the order their first runs started.
   */
  newestRunOfEachGroup(groups: RunGroups): Promise<NewestRuns> {
    return newestRunOfEachGroup(this.rpc, this.clock, groups);
  }

  /**
   * Answers a conversation in rounds, with the given start as the first
   * round's, its tools offered as the given `ToolsVia` says on every round's
   * start with the given run's values, and at most the given number of runs
   * (B38). Nothing is sent until `reply` is called.
   */
  answerInRounds<C>(firstStart: StartRun, tools: ToolsVia<C>, runValues: C, mostRuns: number): AnswerInRounds<C> {
    return new AnswerInRounds(this, firstStart, tools, runValues, mostRuns);
  }

  /** What the runtime tells an operator, from the moment the watch opens, of the types the filter takes (B40). */
  watchRuntime(filter: RuntimeEventFilter = EVERY_RUNTIME_EVENT): RuntimeWatch {
    return new RuntimeWatch(this, filter);
  }

  /** A run's events, from its start. */
  followRun(run: RunId): FollowRun {
    return new FollowRun(this, run);
  }

  /** A run's events after a saved place (B8.5). */
  resume(point: ResumePoint): FollowRun {
    const follow = new FollowRun(this, point.run);
    return point.after === undefined ? follow : follow.after(point.after);
  }

  /** A session's events, across its runs (B20.2). */
  followSession(session: SessionId): FollowSession {
    return new FollowSession(this.#sessionReadContext, session);
  }

  /** Cancels a run, with a reason in words for people (B15). */
  async cancelRun(run: RunId, reason: CancelReason): Promise<CancelOutcome> {
    let response;
    try {
      response = await this.rpc.cancelRun(create(CancelRunRequestSchema, { runId: run.text, reason: reason.text }));
    } catch (thrown) {
      throw cancelRefusal(ConnectError.from(thrown));
    }
    try {
      return cancelOutcomeFromProto(response);
    } catch (error) {
      throw CancelError.transport(error as TransportError);
    }
  }

  /**
   * Answers an approval the given run waits on, which the run's
   * `approval_pending` event names (B33.2). An allowed call runs. A denied
   * one does not: the model reads the denial, with its reason, as the call's
   * error, and the run goes on.
   */
  answerApproval(run: RunId, decision: DecisionId, answer: ApprovalAnswer): Promise<void> {
    return answerApproval(this.rpc, run, decision, answer);
  }

  /** Every session, as a whole set after each change (B14). */
  watchSessions(): SessionWatch {
    return new SessionWatch(this);
  }

  /** Every run's events, across sessions, with a filter by type (B11.4, B11.5). */
  watchRuns(): WatchRuns {
    return new WatchRuns(this);
  }

  /**
   * The session's conversation, rebuilt from its runs oldest first (B16.5).
   * A run with no `started` event and no gap adds nothing: AURA ends a run
   * without `started` when it stops the run before its agent starts. A run
   * that ended calling client tools adds nothing either, since the run given
   * their results asks the same prompt and gives the answer (B32.9).
   */
  async history(session: SessionId): Promise<History> {
    let history = new History();
    for (const run of await this.#runsOldestFirst(session)) {
      let read;
      try {
        read = await readWholeRun(
          new RunEvents(this.rpc, this.clock, run, undefined, EVERY_EVENT),
          this.clock,
          this.unreachableLimitMs,
        );
      } catch (error) {
        throw readErrorFromReply(error);
      }
      const { transcript, ending } = read;
      const promptText = transcript.prompt;
      if (promptText === undefined) {
        if (transcript.gapSeen) {
          throw ReadError.lostEvents();
        }
        continue;
      }
      let prompt: Prompt;
      try {
        prompt = Prompt.parse(promptText);
      } catch {
        throw ReadError.stream(
          RunStreamError.transport(TransportError.unexpectedResponse("a run's `started` prompt is blank")),
        );
      }
      const conversation = history.prompt(prompt);
      const author = transcript.promptAuthor;
      if (author !== undefined) {
        try {
          conversation.withPromptAuthor(MessageAuthor.parse(author));
        } catch {
          throw ReadError.stream(
            RunStreamError.transport(
              TransportError.unexpectedResponse("a run's `accepted` names a prompt author AURA would refuse"),
            ),
          );
        }
      }
      let reply: Reply;
      try {
        reply = transcript.intoReply(ending);
      } catch (error) {
        throw readErrorFromReply(error);
      }
      if (reply.kind === "clientToolCalls") {
        continue;
      }
      history = conversation.record(reply);
    }
    return history;
  }

  /** Every run of the session, oldest first: by when it started, then by id (B16.5, B16.8). */
  async #runsOldestFirst(session: SessionId): Promise<RunId[]> {
    const runs: { startedAt: bigint; id: RunId }[] = [];
    let cursor: string | undefined;
    for (;;) {
      let page;
      try {
        page = await this.rpc.listRuns(create(ListRunsRequestSchema, { sessionId: session.text, cursor }));
      } catch (thrown) {
        const error = ConnectError.from(thrown);
        throw neverReachedAura(error)
          ? ReadError.transport(transportError(error))
          : ReadError.listingRefused(codeName(error.code));
      }
      for (const run of page.runs) {
        let id: RunId;
        try {
          id = RunId.parse(run.runId);
        } catch {
          throw ReadError.transport(TransportError.unexpectedResponse("a listed run's id is blank"));
        }
        runs.push({ startedAt: run.startedAtUnixMs, id });
      }
      if (page.nextCursor === undefined) {
        break;
      }
      cursor = page.nextCursor;
    }
    if (runs.length === 0) {
      throw ReadError.sessionNotFound();
    }
    runs.sort((left, right) =>
      left.startedAt !== right.startedAt
        ? left.startedAt < right.startedAt
          ? -1
          : 1
        : left.id.text < right.id.text
          ? -1
          : left.id.text > right.id.text
            ? 1
            : 0,
    );
    return runs.map((run) => run.id);
  }
}

/** A reply that could not be read, as a history's error. */
function readErrorFromReply(error: unknown): unknown {
  if (!(error instanceof ReplyError)) {
    return error;
  }
  switch (error.case) {
    case "LostEvents":
      return ReadError.lostEvents();
    case "Unreachable":
      return ReadError.unreachable();
    case "Stream":
      return ReadError.stream(error.cause as RunStreamError);
  }
}

/** AURA's refusal of a cancel, by its code (B15.5), keeping none of its words (B19.4). */
function cancelRefusal(error: ConnectError): CancelError {
  if (neverReachedAura(error)) {
    return CancelError.transport(transportError(error));
  }
  switch (error.code) {
    case Code.NotFound:
      return CancelError.runNotFound();
    case Code.Unavailable:
      return CancelError.unavailable();
    default:
      return CancelError.internal(codeName(error.code));
  }
}

/** A read of a run's events, to be set up then opened. */
export class FollowRun {
  #after: Position | undefined;
  #filter: EventTypeFilter = EVERY_EVENT;

  readonly #aura: Aura;

  /** @internal */
  constructor(
    aura: Aura,
    readonly run: RunId,
  ) {
    this.#aura = aura;
  }

  /** Opens the read after this position (B8.1). */
  after(position: Position): this {
    this.#after = position;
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

  events(): RunEvents {
    return new RunEvents(this.#aura.rpc, this.#aura.clock, this.run, this.#after, this.#filter);
  }

  /**
   * The run's whole reply, once it ends (B13). It reads the run from its
   * start, whatever position or event types the read was given (B13.6).
   */
  async reply(): Promise<Reply> {
    const { transcript, ending } = await readWholeRun(
      new RunEvents(this.#aura.rpc, this.#aura.clock, this.run, undefined, EVERY_EVENT),
      this.#aura.clock,
      this.#aura.unreachableLimitMs,
    );
    return transcript.intoReply(ending);
  }
}
