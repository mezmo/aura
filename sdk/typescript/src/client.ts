// The client: how it is built (B1, B2), the headers on every call (B3), and
// its calls.

import { Code, ConnectError, createClient, type Interceptor, type Transport } from "@connectrpc/connect";
import { createConnectTransport, createGrpcWebTransport } from "@connectrpc/connect-web";
import { RuntimeService } from "./gen/aura/runtime/v1/runtime_pb.js";
import { CONTRACT_VERSION } from "./gen/contract_version.js";
import {
  ClientBuildError,
  ConfigError,
  HeaderValueError,
  StartError,
  TransportError,
  UrlError,
} from "./errors.js";
import { type EventTypes, type ResumePoint, RunEvents } from "./events.js";
import { BearerToken, type ExtraHeader } from "./headers.js";
import type { Position, RunId } from "./ids.js";
import { Run, runSummaryFromProto, type StartOutcome } from "./run.js";
import type { StartRun } from "./start.js";
import { codeName, neverReachedAura, type Rpc, refusalWord, transportError } from "./transport.js";
import { type HttpUrl, parseHttpUrl, redactedUrl } from "./url.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/** The waits before a start is sent again: 500ms, then 1s (B28.3). */
const WAITS_BEFORE_START_RETRIES_MS = [500, 1_000];

const DEFAULT_UNREACHABLE_LIMIT_MS = 60_000;

/** Where AURA serves the contract. It prints without its userinfo or query (B19.3). */
export class BaseUrl {
  private constructor(readonly url: HttpUrl) {}

  /** An absolute `http` or `https` URL (B2.1). */
  static parse(text: string): BaseUrl {
    return new BaseUrl(parseHttpUrl(text));
  }

  toString(): string {
    return redactedUrl(this.url);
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
}

/** How a client is made. */
export class AuraBuilder {
  #bearerToken: BearerToken | undefined;
  readonly #extraHeaders: ExtraHeader[] = [];
  #protocol: Protocol = "connect";
  #unreachableLimitMs = DEFAULT_UNREACHABLE_LIMIT_MS;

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
    };
    return new Aura(createClient(RuntimeService, transportFor(settings)), settings);
  }
}

/** The headers every call carries (B3.1 to B3.3). */
function headersOnEveryCall(settings: Settings): Interceptor {
  return (next) => (request) => {
    request.header.set("x-aura-contract-version", String(CONTRACT_VERSION));
    if (settings.bearerToken !== undefined) {
      request.header.set("authorization", settings.bearerToken.headerValue());
    }
    for (const header of settings.extraHeaders) {
      request.header.append(header.name, header.value());
    }
    return next(request);
  };
}

function transportFor(settings: Settings): Transport {
  const options = {
    baseUrl: settings.baseUrl.url.text,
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

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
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

/** A client of AURA's runtime contract. */
export class Aura {
  /** @internal */
  constructor(
    readonly rpc: Rpc,
    private readonly settings: Settings,
  ) {}

  static builder(baseUrl: BaseUrl): AuraBuilder {
    return new AuraBuilder(baseUrl);
  }

  /**
   * A client from `AURA_URL` and, if set, `AURA_TOKEN` (B1). The environment
   * is the program's to give, since `process.env` is Node's alone.
   */
  static fromEnv(env: Readonly<Record<string, string | undefined>>): Aura {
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
    const builder = Aura.builder(baseUrl);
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
    return this.settings.unreachableLimitMs;
  }

  /**
   * Starts a run and answers once AURA has accepted it (B7.5). A start that
   * never reached AURA is sent again with the same key, three tries in all
   * (B28.3).
   */
  async startRun(start: StartRun): Promise<StartOutcome> {
    const { request, headers, keyOrigin } = start.intoRequest();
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
        await sleep(wait);
      }
    }
    if (response.run === undefined) {
      throw StartError.transport(TransportError.unexpectedResponse("a start's answer holds no run"));
    }
    let summary;
    try {
      summary = runSummaryFromProto(response.run);
    } catch (error) {
      throw StartError.transport(error as TransportError);
    }
    const run = new Run(summary);
    return response.foundByKey && keyOrigin === "givenByProgram"
      ? { kind: "foundByKey", run }
      : { kind: "started", run };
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
}

/** A read of a run's events, to be set up then opened. */
export class FollowRun {
  #after: Position | undefined;
  #include: EventTypes | undefined;

  constructor(
    private readonly aura: Aura,
    readonly run: RunId,
  ) {}

  /** Opens the read after this position (B8.1). */
  after(position: Position): this {
    this.#after = position;
    return this;
  }

  /** Reads only these event types (B11.3). */
  include(types: EventTypes): this {
    this.#include = types;
    return this;
  }

  events(): RunEvents {
    return new RunEvents(this.aura.rpc, this.run, this.#after, this.#include);
  }
}
