// A session's claim token (B20.1), and the tokens a client keeps for the
// sessions it claimed (B20.4).

import { ClaimTokenError, TransportError } from "./errors.js";
import type { SessionId } from "./ids.js";

const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/** The header a claim token travels in, both ways. */
export const CLAIM_TOKEN_HEADER = "x-aura-claim-token";

/**
 * A claim token: a UUID of any version. It prints as `<redacted>` and has
 * no text form but `hyphenated()` (B19.6).
 */
export class ClaimToken {
  readonly #hyphenated: string;

  private constructor(hyphenated: string) {
    this.#hyphenated = hyphenated;
  }

  /** A UUID in its hyphenated form, 8-4-4-4-12 hex digits in either case (B20.1). */
  static parse(text: string): ClaimToken {
    if (!/^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(text)) {
      throw new ClaimTokenError();
    }
    return new ClaimToken(text.toLowerCase());
  }

  /** A new random token, from the platform's `crypto.randomUUID`. */
  static random(): ClaimToken {
    return new ClaimToken(crypto.randomUUID());
  }

  /** The token in its hyphenated form, in lower case. */
  hyphenated(): string {
    return this.#hyphenated;
  }

  equals(other: ClaimToken): boolean {
    return other.#hyphenated === this.#hyphenated;
  }

  toString(): string {
    return "ClaimToken(<redacted>)";
  }
  toJSON(): string {
    return "<redacted>";
  }
  [INSPECT](): string {
    return "ClaimToken(<redacted>)";
  }
}

/** The claim token a client keeps for each session it claimed. */
export class ClaimTokens {
  readonly #bySession = new Map<string, ClaimToken>();

  tokenForSession(session: SessionId): ClaimToken | undefined {
    return this.#bySession.get(session.text);
  }

  keep(session: SessionId, token: ClaimToken): void {
    this.#bySession.set(session.text, token);
  }

  [INSPECT](): string {
    return `ClaimTokens(${[...this.#bySession.keys()].join(", ")})`;
  }
}

/** The token a granted claim's answer names, once, in `x-aura-claim-token` (B20.4). */
export function tokenFromAnswer(headers: Headers): ClaimToken {
  const value = headers.get(CLAIM_TOKEN_HEADER);
  try {
    if (value !== null) {
      return ClaimToken.parse(value);
    }
  } catch {
    // Read below as an unexpected response, which repeats none of it.
  }
  throw TransportError.unexpectedResponse("a granted claim's answer names no claim token in `x-aura-claim-token`");
}
