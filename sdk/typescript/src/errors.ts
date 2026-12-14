// The errors the SDK hands back. Each check that refuses a value has an
// error type of its own, listing only what that check refuses, so a program
// matches only on what a call can return. Every error has its type's name as
// `name` and the case it is as `case`.

/** What every SDK error shares: its type's name and its case. */
export abstract class AuraError<Case extends string = string> extends Error {
  abstract readonly case: Case;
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
  | "Transport";

const START_ERROR_WORDS: Record<Exclude<StartErrorCase, "Internal" | "Transport">, string> = {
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
  ) {
    super(message, options);
    this.case = which;
    define(this, "StartError");
  }
  static refused(
    refusal: Exclude<StartErrorCase, "Internal" | "Transport">,
  ): StartError {
    return new StartError(refusal, START_ERROR_WORDS[refusal]);
  }
  static internal(code: string): StartError {
    return new StartError("Internal", `AURA failed with the code ${code}`, code);
  }
  static transport(cause: TransportError): StartError {
    return new StartError("Transport", cause.message, undefined, { cause });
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
