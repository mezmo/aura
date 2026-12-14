// Headers a program gives the SDK: its bearer token and extra headers (B3, B4.10).

import { ExtraHeaderError, HeaderNameError, HeaderValueError } from "./errors.js";
import { isBlank } from "./ids.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/**
 * The headers the SDK or its transport sets, which a program cannot add
 * (B3.4).
 */
export const RESERVED_HEADERS: readonly string[] = [
  "authorization",
  "content-type",
  "x-aura-contract-version",
  "x-aura-metadata",
  "x-aura-webhook",
  "x-aura-claim-token",
  "idempotency-key",
  "host",
  "content-length",
  "te",
];

/**
 * Text a header carries as it is on gRPC metadata and every HTTP version:
 * visible ASCII, spaces and tabs (B4.10).
 */
export function secretHeaderValue(text: string): string {
  if (!/^[\t\x20-\x7e]*$/.test(text)) {
    throw new HeaderValueError();
  }
  return text;
}

/** A bearer token, sent as `Authorization: Bearer <token>` on every call. It prints as `<redacted>` (B19.1). */
export class BearerToken {
  readonly #headerValue: string;

  private constructor(headerValue: string) {
    this.#headerValue = headerValue;
  }

  /** Refuses a blank token and text a header cannot carry (B4.10). */
  static parse(token: string): BearerToken {
    if (isBlank(token)) {
      throw new HeaderValueError();
    }
    return new BearerToken(secretHeaderValue(`Bearer ${token}`));
  }

  /** The `Authorization` header's value. */
  headerValue(): string {
    return this.#headerValue;
  }

  toString(): string {
    return "<redacted>";
  }
  toJSON(): string {
    return "<redacted>";
  }
  [INSPECT](): string {
    return "BearerToken(<redacted>)";
  }
}

/** A header's name, as HTTP's `token` rule allows one. */
const HEADER_NAME = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/** A header the program adds to every call. It prints its name only (B19.2). */
export class ExtraHeader {
  readonly #value: string;

  private constructor(
    /** The header's name, in lower case. */
    readonly name: string,
    value: string,
  ) {
    this.#value = value;
  }

  static of(name: string, value: string): ExtraHeader {
    if (!HEADER_NAME.test(name)) {
      throw ExtraHeaderError.badName(new HeaderNameError());
    }
    const lowerName = name.toLowerCase();
    if (RESERVED_HEADERS.includes(lowerName)) {
      throw ExtraHeaderError.reserved(lowerName);
    }
    try {
      return new ExtraHeader(lowerName, secretHeaderValue(value));
    } catch (error) {
      if (error instanceof HeaderValueError) {
        throw ExtraHeaderError.badValue(error);
      }
      throw error;
    }
  }

  /** The header's value, as it is sent. */
  value(): string {
    return this.#value;
  }

  toString(): string {
    return `ExtraHeader(${this.name})`;
  }
  toJSON(): string {
    return this.toString();
  }
  [INSPECT](): string {
    return this.toString();
  }
}
