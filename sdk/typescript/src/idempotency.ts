// The key that makes a start safe to send again (B28), and how a keyed start
// is tried until AURA answers it (B37).

import { IdempotencyKeyError, StartRetryPolicyError } from "./errors.js";
import { Tries, type TriesTimes } from "./tries.js";

/** 1 to 255 visible ASCII characters, with no spaces (B28.2). */
export class IdempotencyKey {
  private constructor(readonly text: string) {}

  static parse(text: string): IdempotencyKey {
    if (!/^[\x21-\x7e]{1,255}$/.test(text)) {
      throw new IdempotencyKeyError();
    }
    return new IdempotencyKey(text);
  }

  /** A key for one start alone: a random version 4 UUID (B28.1). */
  static random(): IdempotencyKey {
    return new IdempotencyKey(crypto.randomUUID());
  }

  toString(): string {
    return this.text;
  }
}

export type { TriesTimes as RetryPolicyTimes } from "./tries.js";

let triesOfStartPolicy: (policy: StartRetryPolicy) => Tries;

/**
 * The tries of a keyed start: the deadline each try is given, the first and
 * the longest wait between tries, and the window, counted from when the
 * first try began, that the tries begin in.
 */
export class StartRetryPolicy {
  readonly #tries: Tries;

  static {
    triesOfStartPolicy = (policy) => policy.#tries;
  }

  private constructor(tries: Tries) {
    this.#tries = tries;
  }

  /**
   * A policy of the given times, refused as B37.6 says. A time that is
   * negative or not a number throws a `RangeError`.
   */
  static of(times: TriesTimes): StartRetryPolicy {
    const tries = Tries.of(times);
    if (typeof tries === "string") {
      throw new StartRetryPolicyError(tries);
    }
    return new StartRetryPolicy(tries);
  }

  /** 30s for each try, waits of 2s, 4s, 8s and then 15s, and no try begun past 60s (B37.5). */
  static default(): StartRetryPolicy {
    return new StartRetryPolicy(Tries.DEFAULT);
  }

  get times(): TriesTimes {
    return this.#tries.times;
  }
}

/** The tries the given policy makes. */
export function startPolicyTries(policy: StartRetryPolicy): Tries {
  return triesOfStartPolicy(policy);
}
