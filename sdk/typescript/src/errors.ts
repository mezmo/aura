// The errors the SDK hands back. Each check that refuses a value has an
// error type of its own, listing only what that check refuses, so a program
// matches only on what a call can return. Every error has its type's name as
// `name` and the case it is as `case`.

import type { RunId } from "./ids.js";

/** What every SDK error shares: its type's name and its case. */
export abstract class AuraError<Case extends string = string> extends Error {
  abstract readonly case: Case;

  /**
   * How Node's `inspect` shows the error: its stack, then its cause's. Its
   * fields are left out, since the message already says what they hold.
   */
  [Symbol.for("nodejs.util.inspect.custom")](
    _depth: number,
    options: unknown,
    inspect: (value: unknown, options: unknown) => string,
  ): string {
    const own = this.stack ?? `${this.name}: ${this.message}`;
    return this.cause === undefined ? own : `${own}\n[cause]: ${inspect(this.cause, options)}`;
  }
}

function define(error: AuraError, name: string): void {
  Object.defineProperty(error, "name", { value: name, enumerable: false });
}

export type IdKind =
  | "RunId"
  | "EventId"
  | "AgentId"
  | "AgentName"
  | "SessionName"
  | "ToolCallId"
  | "ToolName"
  | "McpToolName"
  | "CheckpointRef"
  | "DecisionId";

const ID_KIND_WORDS: Record<IdKind, string> = {
  RunId: "run id",
  EventId: "event id",
  AgentId: "agent id",
  AgentName: "agent name",
  SessionName: "session name",
  ToolCallId: "tool call id",
  ToolName: "tool name",
  McpToolName: "MCP tool name",
  CheckpointRef: "checkpoint",
  DecisionId: "decision id",
};

/** An id or a name that is blank. */
export class IdError extends AuraError<"IdError"> {
  readonly case = "IdError";
  constructor(readonly kind: IdKind) {
    super(`the ${ID_KIND_WORDS[kind]} is blank`);
    define(this, "IdError");
  }
}

/** Not a session id: `cs_` or `cl_`, then 32 lowercase hex digits. */
export class SessionIdError extends AuraError<"SessionIdError"> {
  readonly case = "SessionIdError";
  constructor() {
    super("not a session id: `cs_` or `cl_`, then 32 lowercase hex digits");
    define(this, "SessionIdError");
  }
}

/** A chat lane's session id, which cannot name a session to start on. */
export class LaneSessionError extends AuraError<"LaneSessionError"> {
  readonly case = "LaneSessionError";
  constructor() {
    super("a chat lane's session id cannot name a session to start on");
    define(this, "LaneSessionError");
  }
}

export type TextKind = "Prompt" | "CancelReason" | "DenialReason";

const TEXT_KIND_WORDS: Record<TextKind, string> = {
  Prompt: "prompt",
  CancelReason: "cancel reason",
  DenialReason: "denial reason",
};

/** Text a program sends that is blank. */
export class TextError extends AuraError<"TextError"> {
  readonly case = "TextError";
  constructor(readonly kind: TextKind) {
    super(`the ${TEXT_KIND_WORDS[kind]} is blank`);
    define(this, "TextError");
  }
}

/** Instructions AURA would refuse. */
export class InstructionsError extends AuraError<"Blank" | "TooLong"> {
  readonly case: "Blank" | "TooLong";
  private constructor(
    which: "Blank" | "TooLong",
    message: string,
    readonly bytes?: number,
  ) {
    super(message);
    this.case = which;
    define(this, "InstructionsError");
  }
  static blank(): InstructionsError {
    return new InstructionsError("Blank", "the instructions are blank");
  }
  static tooLong(bytes: number): InstructionsError {
    return new InstructionsError(
      "TooLong",
      `the instructions are ${bytes} bytes, more than the 32768 AURA takes`,
      bytes,
    );
  }
}

/** A message author AURA would refuse. */
export class MessageAuthorError extends AuraError<"Blank" | "TooLong" | "ControlCharacter"> {
  readonly case: "Blank" | "TooLong" | "ControlCharacter";
  private constructor(
    which: "Blank" | "TooLong" | "ControlCharacter",
    message: string,
    readonly chars?: number,
  ) {
    super(message);
    this.case = which;
    define(this, "MessageAuthorError");
  }
  static blank(): MessageAuthorError {
    return new MessageAuthorError("Blank", "the message's author is blank");
  }
  static tooLong(chars: number): MessageAuthorError {
    return new MessageAuthorError(
      "TooLong",
      `the message's author is ${chars} characters, more than the 64 AURA takes`,
      chars,
    );
  }
  static controlCharacter(): MessageAuthorError {
    return new MessageAuthorError(
      "ControlCharacter",
      "the message's author holds a control character or a line break",
    );
  }
}

/** A run timeout outside 1 to 86400 seconds. */
export class TimeoutError extends AuraError<"TimeoutError"> {
  readonly case = "TimeoutError";
  constructor(readonly seconds: number) {
    super(`a run timeout of ${seconds}s is outside 1 to 86400 seconds`);
    define(this, "TimeoutError");
  }
}

/** An event's sequence number that is not a whole number from 1 to 2^64 - 1. */
export class SequenceError extends AuraError<"SequenceError"> {
  readonly case = "SequenceError";
  constructor() {
    super("an event's sequence number is outside 1 to 18446744073709551615");
    define(this, "SequenceError");
  }
}

/** An event type name that is not lower snake case ASCII. */
export class EventTypeNameError extends AuraError<"EventTypeNameError"> {
  readonly case = "EventTypeNameError";
  constructor() {
    super("an event type name is not lower snake case ASCII");
    define(this, "EventTypeNameError");
  }
}

/** Text that is not an idempotency key. */
export class IdempotencyKeyError extends AuraError<"IdempotencyKeyError"> {
  readonly case = "IdempotencyKeyError";
  constructor() {
    super("an idempotency key is 1 to 255 visible ASCII characters, with no spaces");
    define(this, "IdempotencyKeyError");
  }
}

/** Text that is not an absolute `http` or `https` URL. */
export class UrlError extends AuraError<"NotAbsolute" | "NotHttp"> {
  readonly case: "NotAbsolute" | "NotHttp";
  private constructor(which: "NotAbsolute" | "NotHttp") {
    super(which === "NotAbsolute" ? "not an absolute URL" : "not an http or https URL");
    this.case = which;
    define(this, "UrlError");
  }
  static notAbsolute(): UrlError {
    return new UrlError("NotAbsolute");
  }
  static notHttp(): UrlError {
    return new UrlError("NotHttp");
  }
}

/** A webhook URL the webhook header cannot carry. */
export class WebhookUrlError extends AuraError<"Url" | "NotHeaderSafe"> {
  readonly case: "Url" | "NotHeaderSafe";
  private constructor(
    which: "Url" | "NotHeaderSafe",
    message: string,
    options?: { cause: UrlError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "WebhookUrlError");
  }
  static url(cause: UrlError): WebhookUrlError {
    return new WebhookUrlError("Url", cause.message, { cause });
  }
  static notHeaderSafe(): WebhookUrlError {
    return new WebhookUrlError(
      "NotHeaderSafe",
      "the URL holds `;`, `,`, a space or a character outside visible ASCII, which the webhook header cannot carry",
    );
  }
}

/** Not a valid header name. */
export class HeaderNameError extends AuraError<"HeaderNameError"> {
  readonly case = "HeaderNameError";
  constructor() {
    super("not a valid header name");
    define(this, "HeaderNameError");
  }
}

/** Not text a header can carry. */
export class HeaderValueError extends AuraError<"HeaderValueError"> {
  readonly case = "HeaderValueError";
  constructor() {
    super("not text a header can carry");
    define(this, "HeaderValueError");
  }
}

/** An extra header the SDK refuses. */
export class ExtraHeaderError extends AuraError<"Name" | "Value" | "Reserved"> {
  readonly case: "Name" | "Value" | "Reserved";
  private constructor(
    which: "Name" | "Value" | "Reserved",
    message: string,
    /** The header's name in lower case, for `Reserved`. */
    readonly headerName?: string,
    options?: { cause: HeaderNameError | HeaderValueError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ExtraHeaderError");
  }
  static badName(cause: HeaderNameError): ExtraHeaderError {
    return new ExtraHeaderError("Name", cause.message, undefined, { cause });
  }
  static badValue(cause: HeaderValueError): ExtraHeaderError {
    return new ExtraHeaderError("Value", cause.message, undefined, { cause });
  }
  static reserved(headerName: string): ExtraHeaderError {
    return new ExtraHeaderError(
      "Reserved",
      `\`${headerName}\` is a header the SDK sets itself`,
      headerName,
    );
  }
}

/** An MCP server name AURA would refuse. */
export class McpServerNameError extends AuraError<"Empty" | "Character" | "TooLong"> {
  readonly case: "Empty" | "Character" | "TooLong";
  private constructor(
    which: "Empty" | "Character" | "TooLong",
    message: string,
    readonly char?: string,
    readonly chars?: number,
  ) {
    super(message);
    this.case = which;
    define(this, "McpServerNameError");
  }
  static empty(): McpServerNameError {
    return new McpServerNameError("Empty", "the MCP server name is empty");
  }
  static character(char: string): McpServerNameError {
    return new McpServerNameError(
      "Character",
      `the MCP server name holds \`${char}\`; only ASCII letters, digits, \`_\` and \`-\` are allowed`,
      char,
    );
  }
  static tooLong(chars: number): McpServerNameError {
    return new McpServerNameError(
      "TooLong",
      `the MCP server name is ${chars} characters, more than the 64 AURA takes`,
      undefined,
      chars,
    );
  }
}

/** An MCP server URL AURA would refuse. */
export class McpServerUrlError extends AuraError<"Url" | "Credentials"> {
  readonly case: "Url" | "Credentials";
  private constructor(
    which: "Url" | "Credentials",
    message: string,
    options?: { cause: UrlError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "McpServerUrlError");
  }
  static url(cause: UrlError): McpServerUrlError {
    return new McpServerUrlError("Url", cause.message, { cause });
  }
  static credentials(): McpServerUrlError {
    return new McpServerUrlError(
      "Credentials",
      "the MCP server URL holds a user or password; send credentials in its headers",
    );
  }
}

/** MCP servers one start cannot name together. */
export class McpServersError extends AuraError<"DuplicateName" | "TooMany"> {
  readonly case: "DuplicateName" | "TooMany";
  private constructor(
    which: "DuplicateName" | "TooMany",
    message: string,
    readonly serverName?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "McpServersError");
  }
  static duplicateName(serverName: string): McpServersError {
    return new McpServersError(
      "DuplicateName",
      `the MCP server name \`${serverName}\` is given twice`,
      serverName,
    );
  }
  static tooMany(): McpServersError {
    return new McpServersError("TooMany", "a start names at most 8 MCP servers");
  }
}

/**
 * A conversation AURA would refuse to start a run on whose history comes from
 * its session, which takes the prompt alone (B34.2).
 */
export class HistoryFromSessionError extends AuraError<"EarlierMessages" | "ClientToolResults"> {
  readonly case: "EarlierMessages" | "ClientToolResults";
  private constructor(which: "EarlierMessages" | "ClientToolResults", message: string) {
    super(message);
    this.case = which;
    define(this, "HistoryFromSessionError");
  }
  static earlierMessages(): HistoryFromSessionError {
    return new HistoryFromSessionError(
      "EarlierMessages",
      "the conversation holds messages before its prompt, and the session holds the history",
    );
  }
  static clientToolResults(): HistoryFromSessionError {
    return new HistoryFromSessionError(
      "ClientToolResults",
      "the conversation holds client tool results, which a start from the session cannot send",
    );
  }
}

/** Client tools one start cannot offer together (B32.2). */
export class ClientToolsError extends AuraError<"DuplicateName"> {
  readonly case = "DuplicateName";
  private constructor(
    message: string,
    readonly toolName: string,
  ) {
    super(message);
    define(this, "ClientToolsError");
  }
  static duplicateName(toolName: string): ClientToolsError {
    return new ClientToolsError(`the client tool \`${toolName}\` is given twice`, toolName);
  }
}

/** A label key AURA would refuse. */
export class LabelKeyError extends AuraError<"Empty" | "Character" | "SpaceAtEnd"> {
  readonly case: "Empty" | "Character" | "SpaceAtEnd";
  private constructor(
    which: "Empty" | "Character" | "SpaceAtEnd",
    message: string,
    readonly char?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "LabelKeyError");
  }
  static empty(): LabelKeyError {
    return new LabelKeyError("Empty", "a label key is empty");
  }
  static character(char: string): LabelKeyError {
    return new LabelKeyError("Character", `a label key holds \`${char}\`, which a key cannot hold`, char);
  }
  static spaceAtEnd(): LabelKeyError {
    return new LabelKeyError("SpaceAtEnd", "a label key has a space at one end");
  }
}

/** A label value AURA would refuse. */
export class LabelValueError extends AuraError<"Character" | "SpaceAtEnd"> {
  readonly case: "Character" | "SpaceAtEnd";
  private constructor(
    which: "Character" | "SpaceAtEnd",
    message: string,
    readonly char?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "LabelValueError");
  }
  static character(char: string): LabelValueError {
    return new LabelValueError(
      "Character",
      `a label value holds \`${char}\`, which a value cannot hold`,
      char,
    );
  }
  static spaceAtEnd(): LabelValueError {
    return new LabelValueError("SpaceAtEnd", "a label value has a space at one end");
  }
}

/** Labels one run cannot carry together. */
export class LabelsError extends AuraError<"TooMany" | "DuplicateKey"> {
  readonly case: "TooMany" | "DuplicateKey";
  private constructor(
    which: "TooMany" | "DuplicateKey",
    message: string,
    readonly key?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "LabelsError");
  }
  static tooMany(): LabelsError {
    return new LabelsError("TooMany", "a run takes at most 16 labels");
  }
  static duplicateKey(key: string): LabelsError {
    return new LabelsError("DuplicateKey", `the label key \`${key}\` is given twice`, key);
  }
}

/** A client that could not be built. The text is for a log only. */
export class ClientBuildError extends AuraError<"Tls" | "ClientBuild"> {
  readonly case: "Tls" | "ClientBuild";
  private constructor(
    which: "Tls" | "ClientBuild",
    message: string,
  ) {
    super(message);
    this.case = which;
    define(this, "ClientBuildError");
  }
  static tls(reason: string): ClientBuildError {
    return new ClientBuildError("Tls", `TLS could not be set up: ${reason}`);
  }
  static clientBuild(reason: string): ClientBuildError {
    return new ClientBuildError("ClientBuild", `the HTTP client could not be built: ${reason}`);
  }
}

/** A client that could not be built from the environment. */
export class ConfigError extends AuraError<"MissingUrl" | "Url" | "Token" | "Build"> {
  readonly case: "MissingUrl" | "Url" | "Token" | "Build";
  private constructor(
    which: "MissingUrl" | "Url" | "Token" | "Build",
    message: string,
    options?: { cause: UrlError | HeaderValueError | ClientBuildError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ConfigError");
  }
  static missingUrl(): ConfigError {
    return new ConfigError("MissingUrl", "AURA_URL is not set");
  }
  static url(cause: UrlError): ConfigError {
    return new ConfigError("Url", `the AURA URL is refused: ${cause.message}`, { cause });
  }
  static token(cause: HeaderValueError): ConfigError {
    return new ConfigError("Token", `the bearer token is refused: ${cause.message}`, { cause });
  }
  static build(cause: ClientBuildError): ConfigError {
    return new ConfigError("Build", cause.message, { cause });
  }
}

/**
 * A call that never reached AURA, or an answer this client cannot read. It
 * keeps none of the words of whatever answered the call.
 */
export class TransportError extends AuraError<"TransportError"> {
  readonly case = "TransportError";
  private constructor(message: string) {
    super(message);
    define(this, "TransportError");
  }
  /** A call that never reached AURA, with the platform's own words for why. */
  static unreached(why: string): TransportError {
    return new TransportError(`AURA could not be reached: ${why}`);
  }
  static unexpectedResponse(diagnostic: string): TransportError {
    return new TransportError(`AURA sent a response this client cannot read: ${diagnostic}`);
  }
  /** A keyed start no try of which got AURA's answer (B37.4). */
  static startUnanswered(tries: number): TransportError {
    return new TransportError(`AURA did not answer the start in ${tries} tries`);
  }
}

export type StartErrorCase =
  | "SessionBusy"
  | "SessionClaimed"
  | "AgentMismatch"
  | "UnknownAgent"
  | "ClientToolsNotTaken"
  | "InvalidRequest"
  | "Unavailable"
  | "Internal"
  | "Transport"
  | "Unanswered";

const START_ERROR_WORDS: Record<Exclude<StartErrorCase, "Internal" | "Transport" | "Unanswered">, string> = {
  SessionBusy: "the session is already running a run",
  SessionClaimed: "another client holds the session's claim",
  AgentMismatch: "the session's newest run used another agent",
  UnknownAgent: "AURA has no agent by that name",
  ClientToolsNotTaken: "the agent takes no client tools",
  InvalidRequest: "AURA refused the request",
  Unavailable: "AURA cannot start runs right now",
};

/** A start AURA refused, or that never reached it. */
export class StartError extends AuraError<StartErrorCase> {
  readonly case: StartErrorCase;
  private constructor(
    which: StartErrorCase,
    message: string,
    /** The name of AURA's code, for `Internal`. */
    readonly code?: string,
    options?: { cause: TransportError },
    /** How many tries were made, for `Unanswered`. */
    readonly tries?: number,
  ) {
    super(message, options);
    this.case = which;
    define(this, "StartError");
  }
  static refused(
    refusal: Exclude<StartErrorCase, "Internal" | "Transport" | "Unanswered">,
  ): StartError {
    return new StartError(refusal, START_ERROR_WORDS[refusal]);
  }
  static internal(code: string): StartError {
    return new StartError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): StartError {
    return new StartError("Transport", cause.message, undefined, { cause });
  }
  /**
   * No try of a keyed start got AURA's answer, so AURA may or may not hold a
   * run for its key (B37.4).
   */
  static unanswered(tries: number): StartError {
    return new StartError(
      "Unanswered",
      `AURA did not answer the start in ${tries} tries, and may or may not hold its run`,
      undefined,
      undefined,
      tries,
    );
  }
}

/** A run's events that cannot be read on. */
export class RunStreamError extends AuraError<"RunNotFound" | "Refused" | "Internal" | "Transport"> {
  readonly case: "RunNotFound" | "Refused" | "Internal" | "Transport";
  private constructor(
    which: "RunNotFound" | "Refused" | "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "RunStreamError");
  }
  static runNotFound(): RunStreamError {
    return new RunStreamError("RunNotFound", "AURA has no such run");
  }
  static refused(): RunStreamError {
    return new RunStreamError("Refused", "AURA refused the stream");
  }
  static internal(code: string): RunStreamError {
    return new RunStreamError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): RunStreamError {
    return new RunStreamError("Transport", cause.message, undefined, { cause });
  }
}

/** A webhook's POST body that is not one event of a run. The text is for a log. */
export class DeliveryError extends AuraError<"DeliveryError"> {
  readonly case = "DeliveryError";
  constructor(diagnostic: string) {
    super(diagnostic);
    define(this, "DeliveryError");
  }
}

/** Text that is not a claim token: a UUID in its hyphenated form (B20.1). */
export class ClaimTokenError extends AuraError<"ClaimTokenError"> {
  readonly case = "ClaimTokenError";
  constructor() {
    super("a claim token is a UUID in its hyphenated form, 8-4-4-4-12 hex digits");
    define(this, "ClaimTokenError");
  }
}

/** A session's events that cannot be read on (B20.8). */
export class SessionStreamError extends AuraError<
  "SessionNotFound" | "SessionClaimed" | "Refused" | "Internal" | "Transport"
> {
  readonly case: "SessionNotFound" | "SessionClaimed" | "Refused" | "Internal" | "Transport";
  private constructor(
    which: "SessionNotFound" | "SessionClaimed" | "Refused" | "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "SessionStreamError");
  }
  static sessionNotFound(): SessionStreamError {
    return new SessionStreamError("SessionNotFound", "AURA has no such session");
  }
  static sessionClaimed(): SessionStreamError {
    return new SessionStreamError("SessionClaimed", "another token holds the session's claim");
  }
  static refused(): SessionStreamError {
    return new SessionStreamError("Refused", "AURA refused the stream");
  }
  static internal(code: string): SessionStreamError {
    return new SessionStreamError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): SessionStreamError {
    return new SessionStreamError("Transport", cause.message, undefined, { cause });
  }
}

/** The session watch, stopped for good (B9.3, B14.4). */
export class SessionWatchError extends AuraError<"Internal" | "Transport"> {
  readonly case: "Internal" | "Transport";
  private constructor(
    which: "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "SessionWatchError");
  }
  static internal(code: string): SessionWatchError {
    return new SessionWatchError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): SessionWatchError {
    return new SessionWatchError("Transport", cause.message, undefined, { cause });
  }
}

/** The run watch, stopped for good (B9.3). */
export class RunWatchError extends AuraError<"Refused" | "Internal" | "Transport"> {
  readonly case: "Refused" | "Internal" | "Transport";
  private constructor(
    which: "Refused" | "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "RunWatchError");
  }
  static refused(): RunWatchError {
    return new RunWatchError("Refused", "AURA refused the watch");
  }
  static internal(code: string): RunWatchError {
    return new RunWatchError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): RunWatchError {
    return new RunWatchError("Transport", cause.message, undefined, { cause });
  }
}

/** A cancel AURA refused, or that never reached it (B15.5). */
export class CancelError extends AuraError<"RunNotFound" | "Unavailable" | "Internal" | "Transport"> {
  readonly case: "RunNotFound" | "Unavailable" | "Internal" | "Transport";
  private constructor(
    which: "RunNotFound" | "Unavailable" | "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "CancelError");
  }
  static runNotFound(): CancelError {
    return new CancelError("RunNotFound", "AURA has no such run");
  }
  static unavailable(): CancelError {
    return new CancelError("Unavailable", "AURA has not recorded the stop yet");
  }
  static internal(code: string): CancelError {
    return new CancelError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): CancelError {
    return new CancelError("Transport", cause.message, undefined, { cause });
  }
}

/** An answer to an approval AURA refused, or that never reached it (B33.4). */
export class ApprovalAnswerError extends AuraError<
  "NotFound" | "InvalidRequest" | "Unavailable" | "Internal" | "Transport"
> {
  readonly case: "NotFound" | "InvalidRequest" | "Unavailable" | "Internal" | "Transport";
  private constructor(
    which: "NotFound" | "InvalidRequest" | "Unavailable" | "Internal" | "Transport",
    message: string,
    /** The name of AURA's code, for `Internal`. */
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ApprovalAnswerError");
  }
  static notFound(): ApprovalAnswerError {
    return new ApprovalAnswerError(
      "NotFound",
      "AURA has no such run, or the run waits on no approval with that decision id",
    );
  }
  static invalidRequest(): ApprovalAnswerError {
    return new ApprovalAnswerError("InvalidRequest", "AURA refused the request");
  }
  static unavailable(): ApprovalAnswerError {
    return new ApprovalAnswerError("Unavailable", "AURA cannot answer approvals right now");
  }
  static internal(code: string): ApprovalAnswerError {
    return new ApprovalAnswerError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): ApprovalAnswerError {
    return new ApprovalAnswerError("Transport", cause.message, undefined, { cause });
  }
}

/** A run's reply that could not be read (B13.7). */
export class ReplyError extends AuraError<"LostEvents" | "Unreachable" | "Stream"> {
  readonly case: "LostEvents" | "Unreachable" | "Stream";
  private constructor(
    which: "LostEvents" | "Unreachable" | "Stream",
    message: string,
    options?: { cause: RunStreamError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ReplyError");
  }
  static lostEvents(): ReplyError {
    return new ReplyError("LostEvents", "events the reply needs are gone from AURA");
  }
  static unreachable(): ReplyError {
    return new ReplyError("Unreachable", "AURA was not reached for the client's unreachable limit");
  }
  static stream(cause: RunStreamError): ReplyError {
    return new ReplyError("Stream", cause.message, { cause });
  }
}

/** A session's conversation that could not be rebuilt (B16.6 to B16.9). */
export class ReadError extends AuraError<
  "SessionNotFound" | "LostEvents" | "Unreachable" | "ListingRefused" | "Transport" | "Stream"
> {
  readonly case: "SessionNotFound" | "LostEvents" | "Unreachable" | "ListingRefused" | "Transport" | "Stream";
  private constructor(
    which: "SessionNotFound" | "LostEvents" | "Unreachable" | "ListingRefused" | "Transport" | "Stream",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError | RunStreamError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ReadError");
  }
  static sessionNotFound(): ReadError {
    return new ReadError("SessionNotFound", "AURA has no such session");
  }
  static lostEvents(): ReadError {
    return new ReadError("LostEvents", "events the history needs are gone from AURA");
  }
  static unreachable(): ReadError {
    return new ReadError("Unreachable", "AURA was not reached for the client's unreachable limit");
  }
  static listingRefused(code: string): ReadError {
    return new ReadError("ListingRefused", `AURA refused to list the session's runs with the code ${code}`, code);
  }
  static transport(cause: TransportError): ReadError {
    return new ReadError("Transport", cause.message, undefined, { cause });
  }
  static stream(cause: RunStreamError): ReadError {
    return new ReadError("Stream", cause.message, undefined, { cause });
  }
}

/** Why AURA refused to start a run: a `StartError` that reached AURA (B21.3). */
export type StartRefusalCase = Exclude<StartErrorCase, "Transport" | "Unanswered">;

/** AURA's refusal of a start, as `Aura.startAndReply` gives it (B21.3). */
export class StartRefusal extends AuraError<StartRefusalCase> {
  readonly case: StartRefusalCase;
  private constructor(
    which: StartRefusalCase,
    message: string,
    /** The name of AURA's code, for `Internal`. */
    readonly code?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "StartRefusal");
  }
  /** The refusal of the same case as the given start error, or its transport error. */
  static fromStartError(error: StartError): StartRefusal | TransportError {
    switch (error.case) {
      case "Transport":
        return error.cause as TransportError;
      case "Unanswered":
        return TransportError.startUnanswered(error.tries as number);
      case "Internal":
        return new StartRefusal("Internal", error.message, error.code);
      default:
        return new StartRefusal(error.case, START_ERROR_WORDS[error.case]);
    }
  }
}

/** Why runs could not be listed by their labels (B24.5, B24.9). */
export class ListRunsError extends AuraError<"NoLabels" | "Refused" | "Transport"> {
  readonly case: "NoLabels" | "Refused" | "Transport";
  private constructor(
    which: "NoLabels" | "Refused" | "Transport",
    message: string,
    /** The name of AURA's code, for `Refused`. */
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ListRunsError");
  }
  static noLabels(): ListRunsError {
    return new ListRunsError("NoLabels", "a listing needs at least one label");
  }
  static refused(code: string): ListRunsError {
    return new ListRunsError("Refused", `AURA refused to list the runs with the code ${code}`, code);
  }
  static transport(cause: TransportError): ListRunsError {
    return new ListRunsError("Transport", cause.message, undefined, { cause });
  }
}

/** Why runs could not be listed (B26.3, B26.5). */
export class RunListingError extends AuraError<"UnknownAgent" | "Refused" | "Transport"> {
  readonly case: "UnknownAgent" | "Refused" | "Transport";
  private constructor(
    which: "UnknownAgent" | "Refused" | "Transport",
    message: string,
    /** The name of AURA's code, for `Refused`. */
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "RunListingError");
  }
  static unknownAgent(): RunListingError {
    return new RunListingError("UnknownAgent", "AURA has no agent by that name");
  }
  static refused(code: string): RunListingError {
    return new RunListingError("Refused", `AURA refused to list the runs with the code ${code}`, code);
  }
  static transport(cause: TransportError): RunListingError {
    return new RunListingError("Transport", cause.message, undefined, { cause });
  }
}

/** Why a retry policy cannot be followed (B37.6, B39.10). */
type RetryPolicyRefusal = "ZeroDeadline" | "ZeroFirstWait" | "LongestWaitShorterThanFirst";

const RETRY_POLICY_WORDS: Record<RetryPolicyRefusal, string> = {
  ZeroDeadline: "a try's deadline is zero, so no try could be answered",
  ZeroFirstWait: "the first wait between tries is zero, so every wait would be zero",
  LongestWaitShorterThanFirst: "the longest wait between tries is shorter than the first",
};

/** A retry policy for a keyed start that cannot be followed (B37.6). */
export class StartRetryPolicyError extends AuraError<RetryPolicyRefusal> {
  readonly case: RetryPolicyRefusal;
  constructor(which: RetryPolicyRefusal) {
    super(RETRY_POLICY_WORDS[which]);
    this.case = which;
    define(this, "StartRetryPolicyError");
  }
}

/** A retry policy for a listing that cannot be followed (B39.10). */
export class ListingRetryPolicyError extends AuraError<RetryPolicyRefusal> {
  readonly case: RetryPolicyRefusal;
  constructor(which: RetryPolicyRefusal) {
    super(RETRY_POLICY_WORDS[which]);
    this.case = which;
    define(this, "ListingRetryPolicyError");
  }
}

/** Tools one toolbox cannot hold together (B36.2). */
export class ToolboxError extends AuraError<"DuplicateName"> {
  readonly case = "DuplicateName";
  private constructor(
    message: string,
    readonly toolName: string,
  ) {
    super(message);
    define(this, "ToolboxError");
  }
  static duplicateName(toolName: string): ToolboxError {
    return new ToolboxError(`the toolbox holds a tool named \`${toolName}\` already`, toolName);
  }
}

/**
 * A run's values that the headers of a tool call do not carry (B36.6). It
 * names the header and never repeats its value.
 */
export class ToolContextError extends AuraError<"MissingHeader" | "UnreadableHeader"> {
  readonly case: "MissingHeader" | "UnreadableHeader";
  private constructor(
    which: "MissingHeader" | "UnreadableHeader",
    message: string,
    readonly headerName: string,
  ) {
    super(message);
    this.case = which;
    define(this, "ToolContextError");
  }
  /** The call carries no header of the given name, in lower case. */
  static missingHeader(headerName: string): ToolContextError {
    const name = headerName.toLowerCase();
    return new ToolContextError("MissingHeader", `the call carries no \`${name}\` header`, name);
  }
  /** The call's header of the given name, in lower case, is not a value the tools read. */
  static unreadableHeader(headerName: string): ToolContextError {
    const name = headerName.toLowerCase();
    return new ToolContextError(
      "UnreadableHeader",
      `the call's \`${name}\` header is not a value the tools read`,
      name,
    );
  }
}

/** A secret that cannot be a host's bearer token (B36.8). */
export class HostTokenError extends AuraError<"Empty" | "NotVisibleAscii"> {
  readonly case: "Empty" | "NotVisibleAscii";
  private constructor(which: "Empty" | "NotVisibleAscii", message: string) {
    super(message);
    this.case = which;
    define(this, "HostTokenError");
  }
  static empty(): HostTokenError {
    return new HostTokenError("Empty", "a host token is empty");
  }
  static notVisibleAscii(): HostTokenError {
    return new HostTokenError("NotVisibleAscii", "a host token holds a character that is not visible ASCII");
  }
}

/** Names of tools that cannot be offered on a host (B36.15). */
export class HostedToolsError extends AuraError<"NotServed"> {
  readonly case = "NotServed";
  private constructor(
    message: string,
    readonly toolName: string,
  ) {
    super(message);
    define(this, "HostedToolsError");
  }
  static notServed(toolName: string): HostedToolsError {
    return new HostedToolsError(`the host serves no tool named \`${toolName}\``, toolName);
  }
}

/** A start the toolbox's tools cannot be offered to (B36.10). */
export class ToolOfferError extends AuraError<"Header" | "McpServers"> {
  readonly case: "Header" | "McpServers";
  private constructor(
    which: "Header" | "McpServers",
    message: string,
    options: { cause: HeaderNameError | HeaderValueError | McpServersError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "ToolOfferError");
  }
  static header(cause: HeaderNameError | HeaderValueError): ToolOfferError {
    return new ToolOfferError("Header", `a header of the run's values is refused: ${cause.message}`, { cause });
  }
  static mcpServers(cause: McpServersError): ToolOfferError {
    return new ToolOfferError("McpServers", cause.message, { cause });
  }
}

export type RoundsErrorCase = "FirstRoundPastMostRuns" | "Offer" | "Start" | "Reply" | "Program";

/**
 * Why answering a conversation in rounds stopped before a run's reply ended
 * it, with the round it stopped in (B38.9 to B38.12, B38.15).
 */
export class RoundsError extends AuraError<RoundsErrorCase> {
  readonly case: RoundsErrorCase;
  private constructor(
    which: RoundsErrorCase,
    message: string,
    readonly round: number,
    /** The round's run, for `Reply` and `Program`. */
    readonly run?: RunId,
    /** The most runs, for `FirstRoundPastMostRuns`. */
    readonly mostRuns?: number,
    options?: { cause: unknown },
  ) {
    super(message, options);
    this.case = which;
    define(this, "RoundsError");
  }
  static firstRoundPastMostRuns(round: number, mostRuns: number): RoundsError {
    return new RoundsError(
      "FirstRoundPastMostRuns",
      `round ${round}: the first round is past the most runs, ${mostRuns}`,
      round,
      undefined,
      mostRuns,
    );
  }
  static offer(round: number, cause: ToolOfferError): RoundsError {
    return new RoundsError("Offer", `round ${round}: the tools could not be offered to the start`, round, undefined, undefined, {
      cause,
    });
  }
  static start(round: number, cause: StartError): RoundsError {
    return new RoundsError("Start", `round ${round}: the start failed`, round, undefined, undefined, { cause });
  }
  static reply(round: number, run: RunId, cause: ReplyError): RoundsError {
    return new RoundsError(
      "Reply",
      `round ${round}: the reply of run ${run.text} could not be read`,
      round,
      run,
      undefined,
      { cause },
    );
  }
  /** The program's own work on the round's run failed, with the program's error as the cause. */
  static program(round: number, run: RunId, cause: unknown): RoundsError {
    return new RoundsError(
      "Program",
      `round ${round}: the program's work on run ${run.text} failed`,
      round,
      run,
      undefined,
      { cause },
    );
  }
}

/** Groups of runs that cannot be listed (B39.1). */
export class RunGroupsError extends AuraError<"NoLabels" | "NoGroupKeys" | "DuplicateGroupKey"> {
  readonly case: "NoLabels" | "NoGroupKeys" | "DuplicateGroupKey";
  private constructor(
    which: "NoLabels" | "NoGroupKeys" | "DuplicateGroupKey",
    message: string,
    readonly key?: string,
  ) {
    super(message);
    this.case = which;
    define(this, "RunGroupsError");
  }
  static noLabels(): RunGroupsError {
    return new RunGroupsError("NoLabels", "a listing needs at least one label");
  }
  static noGroupKeys(): RunGroupsError {
    return new RunGroupsError("NoGroupKeys", "a group needs at least one label key");
  }
  static duplicateGroupKey(key: string): RunGroupsError {
    return new RunGroupsError("DuplicateGroupKey", `the group key \`${key}\` is given twice`, key);
  }
}

/** Why the newest run of each group could not be found (B39.8, B39.11). */
export class NewestRunsError extends AuraError<"Refused" | "Unanswered" | "Transport"> {
  readonly case: "Refused" | "Unanswered" | "Transport";
  private constructor(
    which: "Refused" | "Unanswered" | "Transport",
    message: string,
    /** The name of AURA's code, for `Refused`. */
    readonly code?: string,
    /** How many tries were made, for `Unanswered`. */
    readonly tries?: number,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "NewestRunsError");
  }
  static refused(code: string): NewestRunsError {
    return new NewestRunsError("Refused", `AURA refused to list the runs with the code ${code}`, code);
  }
  static unanswered(tries: number): NewestRunsError {
    return new NewestRunsError("Unanswered", `AURA did not answer the listing in ${tries} tries`, undefined, tries);
  }
  static transport(cause: TransportError): NewestRunsError {
    return new NewestRunsError("Transport", cause.message, undefined, undefined, { cause });
  }
}

/** The runtime watch, stopped for good (B40.12). */
export class RuntimeWatchError extends AuraError<"Refused" | "Internal" | "Transport"> {
  readonly case: "Refused" | "Internal" | "Transport";
  private constructor(
    which: "Refused" | "Internal" | "Transport",
    message: string,
    readonly code?: string,
    options?: { cause: TransportError },
  ) {
    super(message, options);
    this.case = which;
    define(this, "RuntimeWatchError");
  }
  static refused(): RuntimeWatchError {
    return new RuntimeWatchError("Refused", "AURA refused the watch");
  }
  static internal(code: string): RuntimeWatchError {
    return new RuntimeWatchError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): RuntimeWatchError {
    return new RuntimeWatchError("Transport", cause.message, undefined, { cause });
  }
}
