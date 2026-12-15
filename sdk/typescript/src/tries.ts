// Trying a call again until AURA answers it: the deadline each try is given,
// the waits between tries, and the window the tries begin in (B37, B39.8).

import type { Clock } from "./clock.js";

/** The times a set of tries is made of, each in milliseconds. */
export interface TriesTimes {
  /** How long each try is given. */
  readonly deadlinePerTryMs: number;
  /** The wait after the first try that got no answer. */
  readonly firstWaitMs: number;
  /** The longest wait between two tries. */
  readonly longestWaitMs: number;
  /** No try begins once the wait before it would end this long or more after the first try began. */
  readonly windowMs: number;
}

/** Why a set of tries cannot be followed. Each policy that holds tries turns it into its own error. */
export type TriesRefusal = "ZeroDeadline" | "ZeroFirstWait" | "LongestWaitShorterThanFirst";

/**
 * B37.5 and B39.9: 30s for each try, waits doubling from 2s up to 15s, and no
 * try begun once the wait before it would end 60s after the first try began.
 */
const DEFAULT_TIMES: TriesTimes = {
  deadlinePerTryMs: 30_000,
  firstWaitMs: 2_000,
  longestWaitMs: 15_000,
  windowMs: 60_000,
};

/** What a set of tries gave: the answer of the try that got one, or how many tries got none. */
export type TriesOutcome<T> =
  | { readonly kind: "answered"; readonly answer: T }
  | { readonly kind: "unanswered"; readonly tries: number };

/** One try of a call: its answer, or none for a try AURA did not answer. */
export type OneTry<T> = (signal: AbortSignal) => Promise<T | undefined>;

/** The tries of a call. */
export class Tries {
  private constructor(readonly times: TriesTimes) {}

  static readonly DEFAULT = new Tries(DEFAULT_TIMES);

  /**
   * B37.6 and B39.10: a zero deadline is refused, since no try could be
   * answered, a zero first wait, since every wait after it would double to
   * zero and the tries would go on with no pause for the whole window, and a
   * longest wait shorter than the first. A zero window makes one try. A time
   * that is negative or not a number is not a time, and throws a
   * `RangeError`.
   */
  static of(times: TriesTimes): Tries | TriesRefusal {
    for (const ms of [times.deadlinePerTryMs, times.firstWaitMs, times.longestWaitMs, times.windowMs]) {
      if (!Number.isFinite(ms) || ms < 0) {
        throw new RangeError("a retry policy's times are milliseconds, 0 or more");
      }
    }
    if (times.deadlinePerTryMs === 0) {
      return "ZeroDeadline";
    }
    if (times.firstWaitMs === 0) {
      return "ZeroFirstWait";
    }
    if (times.longestWaitMs < times.firstWaitMs) {
      return "LongestWaitShorterThanFirst";
    }
    return new Tries({ ...times });
  }

  /**
   * B37.2, B37.4 and B39.8: makes tries of the call until one is answered,
   * and gives back that answer, or how many tries were made when none was.
   *
   * A try that gives no answer, or that has not given one by the deadline
   * per try, is tried again after the wait, unless that wait would end at or
   * past the window, counted from when the first try began. A try past its
   * deadline has its signal aborted, which stops its call.
   */
  async untilAnswered<T>(clock: Clock, oneTry: OneTry<T>): Promise<TriesOutcome<T>> {
    const firstTryBegan = clock.now();
    let wait = this.times.firstWaitMs;
    let tries = 0;
    for (;;) {
      tries += 1;
      const answer = await this.#tryWithDeadline(clock, oneTry);
      if (answer !== undefined) {
        return { kind: "answered", answer };
      }
      const waitEnds = clock.now() - firstTryBegan + wait;
      if (waitEnds >= this.times.windowMs) {
        return { kind: "unanswered", tries };
      }
      await clock.sleep(wait);
      wait = Math.min(wait * 2, this.times.longestWaitMs);
    }
  }

  /** One try, given up at the deadline per try. */
  async #tryWithDeadline<T>(clock: Clock, oneTry: OneTry<T>): Promise<T | undefined> {
    const tryStopped = new AbortController();
    const deadlinePassed = new AbortController();
    const pastDeadline: unique symbol = Symbol("past the deadline");
    try {
      const answer = await Promise.race([
        oneTry(tryStopped.signal),
        clock.sleep(this.times.deadlinePerTryMs, deadlinePassed.signal).then((): typeof pastDeadline => pastDeadline),
      ]);
      return answer === pastDeadline ? undefined : answer;
    } finally {
      deadlinePassed.abort();
      tryStopped.abort();
    }
  }
}
