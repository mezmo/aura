// The test server: the contract's calls, each answering what the case
// scripts for it, in order, and recording every call it is sent.

import { createServer, type IncomingMessage } from "node:http";
import { createSecureServer } from "node:http2";
import type { AddressInfo, Socket } from "node:net";
import { isDeepStrictEqual } from "node:util";
import { fromJson, toJson, type DescMessage, type MessageShape } from "@bufbuild/protobuf";
import {
  Code,
  ConnectError,
  createContextKey,
  createContextValues,
  type HandlerContext,
} from "@connectrpc/connect";
import { connectNodeAdapter } from "@connectrpc/connect-node";
import {
  AnswerApprovalResponseSchema,
  CancelRunResponseSchema,
  ErrorDetailSchema,
  FollowRunResponseSchema,
  FollowSessionResponseSchema,
  ListRunsResponseSchema,
  RuntimeService,
  StartRunResponseSchema,
  WatchRunsResponseSchema,
  WatchRuntimeResponseSchema,
  WatchSessionsResponseSchema,
} from "../../src/gen/aura/runtime/v1/runtime_pb.js";
import type { Clock } from "../../src/index.js";
import { framesFile, type Json, type JsonObject } from "./case.js";
import type { ServerTls } from "./tls.js";

/** The clock the server keeps time by, which may want to hear of activity. */
export interface ServerClock extends Clock {
  noteActivity?(): void;
}

/** One call the server was sent. */
export interface RecordedCall {
  readonly call: string;
  readonly request: Json;
  /** Each header line as it came, its name in lower case, in order. */
  readonly headers: readonly [string, string][];
  /** `HTTP/1.1` or `HTTP/2.0`. */
  readonly httpVersion: string;
  /** Since the case started. */
  readonly atMs: number;
}

const CODES: Record<string, Code> = {
  canceled: Code.Canceled,
  unknown: Code.Unknown,
  invalid_argument: Code.InvalidArgument,
  deadline_exceeded: Code.DeadlineExceeded,
  not_found: Code.NotFound,
  already_exists: Code.AlreadyExists,
  permission_denied: Code.PermissionDenied,
  resource_exhausted: Code.ResourceExhausted,
  failed_precondition: Code.FailedPrecondition,
  aborted: Code.Aborted,
  out_of_range: Code.OutOfRange,
  unimplemented: Code.Unimplemented,
  internal: Code.Internal,
  unavailable: Code.Unavailable,
  data_loss: Code.DataLoss,
  unauthenticated: Code.Unauthenticated,
};

function refusal(value: Json): ConnectError {
  const spec = value as JsonObject;
  const code = CODES[spec["code"] as string];
  if (code === undefined) {
    throw new Error(`not a Connect code: ${JSON.stringify(spec["code"])}`);
  }
  const message = typeof spec["message"] === "string" ? spec["message"] : "refused by the conformance case";
  const details =
    typeof spec["type"] === "string" ? [{ desc: ErrorDetailSchema, value: { type: spec["type"] } }] : [];
  return new ConnectError(message, code, undefined, details);
}

/**
 * Reads a message the case scripts. The generated types drop a field they do
 * not know, so a message that does not write back the same holds one.
 */
function message<Desc extends DescMessage>(schema: Desc, value: Json): MessageShape<Desc> {
  const read = fromJson(schema, value as never);
  const written = toJson(schema, read);
  if (!isDeepStrictEqual(written, value)) {
    throw new Error(
      `a scripted ${schema.typeName} does not read back the same:\n${JSON.stringify(value)}\n${JSON.stringify(written)}`,
    );
  }
  return read;
}

type Unary<M> =
  | { readonly kind: "response"; readonly message: M }
  | { readonly kind: "refusal"; readonly error: ConnectError }
  | { readonly kind: "dropConnection" }
  | { readonly kind: "hold" };

function unary<Desc extends DescMessage>(schema: Desc, answer: JsonObject): Unary<MessageShape<Desc>> {
  if (answer["response"] !== undefined) {
    return { kind: "response", message: message(schema, answer["response"]) };
  }
  if (typeof answer["response_from"] === "string") {
    const first = framesFile(answer["response_from"])[0];
    return { kind: "response", message: message(schema, first ?? null) };
  }
  if (answer["error"] !== undefined) {
    return { kind: "refusal", error: refusal(answer["error"]) };
  }
  if (answer["drop_connection"] === true) {
    return { kind: "dropConnection" };
  }
  if (answer["hold"] === true) {
    return { kind: "hold" };
  }
  throw new Error(`not an answer to a call with one answer: ${JSON.stringify(answer)}`);
}

type Step<M> = { readonly kind: "send"; readonly message: M } | { readonly kind: "wait"; readonly ms: number };

type Streamed<M> =
  | {
      readonly kind: "opened";
      readonly headers: [string, string][];
      readonly steps: Step<M>[];
      readonly end: { kind: "ok" } | { kind: "hold" } | { kind: "refusal"; error: ConnectError };
    }
  | { readonly kind: "refusedAtOpen"; readonly error: ConnectError }
  | { readonly kind: "heldAtOpen" };

function streamed<Desc extends DescMessage>(schema: Desc, answer: JsonObject): Streamed<MessageShape<Desc>> {
  if (answer["refuse"] !== undefined) {
    return { kind: "refusedAtOpen", error: refusal(answer["refuse"]) };
  }
  if (answer["open"] !== undefined) {
    if (answer["open"] !== "hold" || Object.keys(answer).length !== 1) {
      throw new Error(`an answer that holds its open is {"open": "hold"} alone: ${JSON.stringify(answer)}`);
    }
    return { kind: "heldAtOpen" };
  }
  const frames = answer["frames"];
  if (!Array.isArray(frames)) {
    throw new Error(`a streamed answer needs frames: ${JSON.stringify(answer)}`);
  }
  const steps: Step<MessageShape<Desc>>[] = [];
  for (const item of frames as JsonObject[]) {
    if (typeof item["from"] === "string") {
      const file = framesFile(item["from"]);
      const first = typeof item["first"] === "number" ? item["first"] : 0;
      const last = typeof item["last"] === "number" ? item["last"] : file.length - 1;
      for (const frame of file.slice(first, last + 1)) {
        steps.push({ kind: "send", message: message(schema, frame) });
      }
    } else if (typeof item["wait_ms"] === "number") {
      steps.push({ kind: "wait", ms: item["wait_ms"] });
    } else {
      steps.push({ kind: "send", message: message(schema, item) });
    }
  }
  const endSpec = answer["end"];
  const end =
    endSpec === undefined || endSpec === "ok"
      ? ({ kind: "ok" } as const)
      : endSpec === "hold"
        ? ({ kind: "hold" } as const)
        : ({ kind: "refusal", error: refusal((endSpec as JsonObject)["error"] ?? null) } as const);
  const headers = Object.entries((answer["headers"] as JsonObject | undefined) ?? {}).map(
    ([name, value]): [string, string] => [name, value as string],
  );
  return { kind: "opened", headers, steps, end };
}

const CALLS = [
  "StartRun",
  "FollowRun",
  "FollowSession",
  "CancelRun",
  "WatchSessions",
  "WatchRuns",
  "WatchRuntime",
  "ListRuns",
  "AnswerApproval",
] as const;

const rawRequestKey = createContextKey<IncomingMessage | undefined>(undefined);

function never(signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => signal.addEventListener("abort", () => resolve()));
}

/** The test server, serving on a local port until it is closed. */
export class TestServer {
  readonly calls: RecordedCall[] = [];
  #server: ReturnType<typeof createServer> | ReturnType<typeof createSecureServer> | undefined;
  readonly #sockets = new Set<Socket>();
  url = "";

  private constructor(
    private readonly script: { [call: string]: JsonObject[] },
    private readonly clock: ServerClock,
    private readonly startedAt: number,
  ) {
    for (const call of Object.keys(script)) {
      if (!(CALLS as readonly string[]).includes(call)) {
        throw new Error(`the server has no call ${call}`);
      }
    }
  }

  /** Reads every answer the case scripts before it serves. */
  static async start(
    script: { [call: string]: JsonObject[] },
    unansweredConnections: number,
    clock: ServerClock,
    tls?: ServerTls,
  ): Promise<TestServer> {
    const server = new TestServer(script, clock, clock.now());
    await server.#listen(unansweredConnections, tls);
    return server;
  }

  #answers<T>(call: string, read: (answer: JsonObject) => T): T[] {
    return (this.script[call] ?? []).map(read);
  }

  #record(call: string, context: HandlerContext, request: Json): IncomingMessage | undefined {
    const raw = context.values.get(rawRequestKey);
    const headers: [string, string][] = [];
    const lines = raw?.rawHeaders ?? [];
    for (let index = 0; index + 1 < lines.length; index += 2) {
      headers.push([(lines[index] ?? "").toLowerCase(), lines[index + 1] ?? ""]);
    }
    this.calls.push({
      call,
      request,
      headers,
      httpVersion: `HTTP/${raw?.httpVersion ?? "?"}`,
      atMs: this.clock.now() - this.startedAt,
    });
    this.clock.noteActivity?.();
    return raw;
  }

  async #listen(unansweredConnections: number, tls: ServerTls | undefined): Promise<void> {
    const startRun = this.#answers("StartRun", (a) => unary(StartRunResponseSchema, a));
    const cancelRun = this.#answers("CancelRun", (a) => unary(CancelRunResponseSchema, a));
    const listRuns = this.#answers("ListRuns", (a) => unary(ListRunsResponseSchema, a));
    const answerApproval = this.#answers("AnswerApproval", (a) => unary(AnswerApprovalResponseSchema, a));
    const followRun = this.#answers("FollowRun", (a) => streamed(FollowRunResponseSchema, a));
    const followSession = this.#answers("FollowSession", (a) => streamed(FollowSessionResponseSchema, a));
    const watchSessions = this.#answers("WatchSessions", (a) => streamed(WatchSessionsResponseSchema, a));
    const watchRuns = this.#answers("WatchRuns", (a) => streamed(WatchRunsResponseSchema, a));
    const watchRuntime = this.#answers("WatchRuntime", (a) => streamed(WatchRuntimeResponseSchema, a));

    const notScripted = (call: string) =>
      new ConnectError(`the case scripts no more answers to ${call}`, Code.Internal);

    const answerOnce = async <M>(
      queue: Unary<M>[],
      call: string,
      raw: IncomingMessage | undefined,
      context: HandlerContext,
    ): Promise<M> => {
      const answer = queue.shift();
      if (answer === undefined) {
        throw notScripted(call);
      }
      switch (answer.kind) {
        case "response":
          return answer.message;
        case "refusal":
          throw answer.error;
        case "dropConnection":
          raw?.socket.destroy();
          throw new ConnectError("the case drops this call's connection", Code.Aborted);
        case "hold":
          // Recorded and never answered, until the client gives the call up.
          await never(context.signal);
          throw new ConnectError("the case never answers this call", Code.Canceled);
      }
    };

    const clock = this.clock;
    async function* answerStream<M>(queue: Streamed<M>[], call: string, context: HandlerContext): AsyncGenerator<M> {
      const answer = queue.shift();
      if (answer === undefined) {
        throw notScripted(call);
      }
      switch (answer.kind) {
        case "refusedAtOpen":
          throw answer.error;
        case "heldAtOpen":
          await never(context.signal);
          return;
        case "opened":
          break;
      }
      for (const [name, value] of answer.headers) {
        context.responseHeader.set(name, value);
      }
      for (const step of answer.steps) {
        if (step.kind === "send") {
          clock.noteActivity?.();
          yield step.message;
        } else {
          await clock.sleep(step.ms, context.signal);
        }
      }
      switch (answer.end.kind) {
        case "ok":
          return;
        case "hold":
          await never(context.signal);
          return;
        case "refusal":
          throw answer.end.error;
      }
    }

    const record = (call: string, context: HandlerContext, request: Json) => this.#record(call, context, request);

    const handler = connectNodeAdapter({
      contextValues: (req) => createContextValues().set(rawRequestKey, req as IncomingMessage),
      routes: (router) =>
        router.service(RuntimeService, {
          startRun(request, context) {
            const raw = record("StartRun", context, toJson(schemaOf("StartRun"), request));
            return answerOnce(startRun, "StartRun", raw, context);
          },
          cancelRun(request, context) {
            const raw = record("CancelRun", context, toJson(schemaOf("CancelRun"), request));
            return answerOnce(cancelRun, "CancelRun", raw, context);
          },
          listRuns(request, context) {
            const raw = record("ListRuns", context, toJson(schemaOf("ListRuns"), request));
            return answerOnce(listRuns, "ListRuns", raw, context);
          },
          answerApproval(request, context) {
            const raw = record("AnswerApproval", context, toJson(schemaOf("AnswerApproval"), request));
            return answerOnce(answerApproval, "AnswerApproval", raw, context);
          },
          followRun(request, context) {
            record("FollowRun", context, toJson(schemaOf("FollowRun"), request));
            return answerStream(followRun, "FollowRun", context);
          },
          followSession(request, context) {
            record("FollowSession", context, toJson(schemaOf("FollowSession"), request));
            return answerStream(followSession, "FollowSession", context);
          },
          watchSessions(request, context) {
            record("WatchSessions", context, toJson(schemaOf("WatchSessions"), request));
            return answerStream(watchSessions, "WatchSessions", context);
          },
          watchRuns(request, context) {
            record("WatchRuns", context, toJson(schemaOf("WatchRuns"), request));
            return answerStream(watchRuns, "WatchRuns", context);
          },
          watchRuntime(request, context) {
            record("WatchRuntime", context, toJson(schemaOf("WatchRuntime"), request));
            return answerStream(watchRuntime, "WatchRuntime", context);
          },
        }),
    });

    let stillToClose = unansweredConnections;
    const server =
      tls === undefined
        ? createServer(handler)
        : createSecureServer({ key: tls.key, cert: tls.cert, allowHTTP1: true, ALPNProtocols: tls.alpn }, handler);
    server.on("connection", (socket: Socket) => {
      if (stillToClose > 0) {
        stillToClose -= 1;
        socket.destroy();
        return;
      }
      this.#sockets.add(socket);
      socket.on("close", () => this.#sockets.delete(socket));
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    this.#server = server;
    const { port } = server.address() as AddressInfo;
    this.url = `${tls === undefined ? "http" : "https"}://127.0.0.1:${port}`;
  }

  async close(): Promise<void> {
    const server = this.#server;
    if (server === undefined) {
      return;
    }
    for (const socket of this.#sockets) {
      socket.destroy();
    }
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

/** The request message of a call, by the call's name. */
function schemaOf(call: (typeof CALLS)[number]): DescMessage {
  const method = RuntimeService.method[lowerFirst(call) as keyof typeof RuntimeService.method];
  return method.input;
}

function lowerFirst(text: string): string {
  return text.charAt(0).toLowerCase() + text.slice(1);
}
