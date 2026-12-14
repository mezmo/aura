// Ids and names: text values checked once, when the program makes them (B4).

import { IdError, type IdKind, LaneSessionError, SequenceError, SessionIdError } from "./errors.js";
import { uuid5Digits, uuidBytes } from "./uuid5.js";

/** The namespace AURA hashes a session name under (B24.2). */
const SESSION_NAME_NAMESPACE = uuidBytes("8832e28e-2d5c-4439-928d-43075c0a00b2");

/** Whether text is empty or only whitespace. */
export function isBlank(text: string): boolean {
  return text.trim() === "";
}

/** A text value of its own kind, made only through its checks. */
abstract class TextValue {
  protected constructor(readonly text: string) {}
  toString(): string {
    return this.text;
  }
  toJSON(): string {
    return this.text;
  }
  equals(other: TextValue): boolean {
    return other.constructor === this.constructor && other.text === this.text;
  }
}

function notBlank(text: string, kind: IdKind): string {
  if (isBlank(text)) {
    throw new IdError(kind);
  }
  return text;
}

/** A run's id. Not blank (B4.2). */
export class RunId extends TextValue {
  static parse(text: string): RunId {
    return new RunId(notBlank(text, "RunId"));
  }
}

/** An event's id on a session's stream. Not blank (B4.2). */
export class EventId extends TextValue {
  static parse(text: string): EventId {
    return new EventId(notBlank(text, "EventId"));
  }
}

/** The id of an agent that sends events in a run. Not blank (B4.2). */
export class AgentId extends TextValue {
  static parse(text: string): AgentId {
    return new AgentId(notBlank(text, "AgentId"));
  }
}

/** A loaded agent's name: its alias, or its name when it has none. Not blank (B4.2). */
export class AgentName extends TextValue {
  static parse(text: string): AgentName {
    return new AgentName(notBlank(text, "AgentName"));
  }
}

/** A tool call's id. Not blank (B4.2). */
export class ToolCallId extends TextValue {
  static parse(text: string): ToolCallId {
    return new ToolCallId(notBlank(text, "ToolCallId"));
  }
}

/** A tool's name. Not blank (B4.2). */
export class ToolName extends TextValue {
  static parse(text: string): ToolName {
    return new ToolName(notBlank(text, "ToolName"));
  }
}

/** Where a parked run can be resumed from. Not blank (B4.2). */
export class CheckpointRef extends TextValue {
  static parse(text: string): CheckpointRef {
    return new CheckpointRef(notBlank(text, "CheckpointRef"));
  }
}

/** The id of an approval a run waits on. Not blank (B33.3). */
export class DecisionId extends TextValue {
  static parse(text: string): DecisionId {
    return new DecisionId(notBlank(text, "DecisionId"));
  }
}

/**
 * A session's id: `cs_` for a session started fresh or by name, `cl_` for a
 * chat lane's, then 32 lowercase hex digits (B4.3).
 */
export class SessionId extends TextValue {
  static parse(text: string): SessionId {
    if (!/^c[sl]_[0-9a-f]{32}$/.test(text)) {
      throw new SessionIdError();
    }
    return new SessionId(text);
  }

  /**
   * The id AURA makes from a session name (B24.1 to B24.3), with its ASCII
   * letters in lower case: a `cs_` id as it is, 32 hex digits with `cs_`, a
   * hyphenated UUID's 32 hex digits with `cs_`, and any other name, a lane's
   * `cl_` id included, hashed into a version 5 UUID.
   */
  static fromName(name: SessionName): SessionId {
    const lowered = name.text.replace(/[A-Z]+/g, (letters) => letters.toLowerCase());
    if (/^cs_[0-9a-f]{32}$/.test(lowered)) {
      return new SessionId(lowered);
    }
    if (/^[0-9a-f]{32}$/.test(lowered)) {
      return new SessionId(`cs_${lowered}`);
    }
    if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(lowered)) {
      return new SessionId(`cs_${lowered.replace(/-/g, "")}`);
    }
    return new SessionId(`cs_${uuid5Digits(SESSION_NAME_NAMESPACE, new TextEncoder().encode(lowered))}`);
  }
}

/** A name a start gives its session. Not blank (B4.2). */
export class SessionName extends TextValue {
  static parse(text: string): SessionName {
    return new SessionName(notBlank(text, "SessionName"));
  }

  /**
   * The name that starts on the given session: its id, when it is a `cs_`
   * id, which AURA keeps as it is. A lane's `cl_` id is refused (B4.4).
   */
  static fromSessionId(id: SessionId): SessionName {
    if (!id.text.startsWith("cs_")) {
      throw new LaneSessionError();
    }
    return new SessionName(id.text);
  }
}

const LARGEST_SEQUENCE = 2n ** 64n - 1n;

/** An event's place on its session's stream, counted from 1: a number AURA keeps as a `u64`. */
export class Sequence {
  readonly #value: bigint;

  private constructor(value: bigint) {
    this.#value = value;
  }

  /** Refuses a number below 1, above 2^64 - 1, or not whole (B4.1). */
  static of(value: bigint | number): Sequence {
    if (typeof value === "number" && !Number.isSafeInteger(value)) {
      throw new SequenceError();
    }
    const whole = BigInt(value);
    if (whole < 1n || whole > LARGEST_SEQUENCE) {
      throw new SequenceError();
    }
    return new Sequence(whole);
  }

  get value(): bigint {
    return this.#value;
  }

  equals(other: Sequence): boolean {
    return other.#value === this.#value;
  }
  toString(): string {
    return this.#value.toString();
  }
  toJSON(): string {
    return this.toString();
  }
}

/** An event's place on its session's stream (B8.1): its id and number, together. */
export interface Position {
  readonly event: EventId;
  readonly sequence: Sequence;
}
