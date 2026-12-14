// A reader's stream from AURA: opened, read, found silent, and opened again
// after a wait (B9, B10). Every stream the SDK reads goes through one.

import type { Clock } from "./clock.js";

/** A stream with nothing for this long is dropped (B10.1). */
export const SILENCE_LIMIT_MS = 45_000;
const FIRST_REOPEN_WAIT_MS = 1_000;
const LONGEST_REOPEN_WAIT_MS = 30_000;

/** The wait before each reopen: 1s, doubling after each failed try, up to 30s (B9.2). */
export class ReopenWait {
  #next = FIRST_REOPEN_WAIT_MS;
  next(): number {
    const wait = this.#next;
    this.#next = Math.min(wait * 2, LONGEST_REOPEN_WAIT_MS);
    return wait;
  }
  reset(): void {
    this.#next = FIRST_REOPEN_WAIT_MS;
  }
}

/** What the stream gave. */
export type StreamOutcome<M> =
  | { readonly kind: "message"; readonly message: M }
  /** The stream ended cleanly. */
  | { readonly kind: "endedByAura" }
  /** The stream failed or went silent, with the call's failure, if any. */
  | { readonly kind: "stopped"; readonly failure: unknown }
  /** The reader has ended. */
  | { readonly kind: "ended" };

const SILENT: unique symbol = Symbol("silent");

/** Opens the stream, with a signal that stops the call. */
export type OpenStream<M> = (signal: AbortSignal) => AsyncIterable<M>;

/**
 * One reader's stream. The stream is silent once 45s pass with no message
 * since it opened or since its last message, whenever the reader reads: the
 * open counts, since a call that never answers is as silent as a stream that
 * stops sending, and the time a reader spends between reads counts too.
 * After a stop the reader calls `reopen` or `end`.
 */
export class Connection<M> {
  readonly #clock: Clock;
  readonly #open: OpenStream<M>;
  readonly #reopenWait = new ReopenWait();
  #messages: AsyncIterator<M> | undefined;
  /** On the clock, when the open stream is silent unless a message comes first. */
  #silentAt = 0;
  #abort: AbortController | undefined;
  #waitBeforeOpen: number | undefined;
  #ended = false;
  /** Stops a wait before a reopen once the reader ends. */
  readonly #endSignal = new AbortController();

  constructor(clock: Clock, open: OpenStream<M>) {
    this.#clock = clock;
    this.#open = open;
  }

  get ended(): boolean {
    return this.#ended;
  }

  async next(): Promise<StreamOutcome<M>> {
    if (this.#ended) {
      return { kind: "ended" };
    }
    if (this.#messages === undefined) {
      if (this.#waitBeforeOpen !== undefined) {
        const wait = this.#waitBeforeOpen;
        this.#waitBeforeOpen = undefined;
        await this.#clock.sleep(wait, this.#endSignal.signal);
        if (this.#ended) {
          return { kind: "ended" };
        }
      }
      this.#abort = new AbortController();
      this.#silentAt = this.#clock.now() + SILENCE_LIMIT_MS;
      this.#messages = this.#open(this.#abort.signal)[Symbol.asyncIterator]();
    }
    const messages = this.#messages;
    const untilSilent = this.#silentAt - this.#clock.now();
    if (untilSilent <= 0) {
      this.#drop();
      return { kind: "stopped", failure: undefined };
    }
    const silence = new AbortController();
    let read: IteratorResult<M> | typeof SILENT;
    try {
      read = await Promise.race([
        messages.next(),
        this.#clock.sleep(untilSilent, silence.signal).then((): typeof SILENT => SILENT),
      ]);
    } catch (failure) {
      this.#drop();
      return { kind: "stopped", failure };
    } finally {
      silence.abort();
    }
    if (read === SILENT) {
      this.#drop();
      return { kind: "stopped", failure: undefined };
    }
    if (read.done) {
      this.#drop();
      return { kind: "endedByAura" };
    }
    this.#silentAt = this.#clock.now() + SILENCE_LIMIT_MS;
    return { kind: "message", message: read.value };
  }

  /** Opens the stream again after the wait, which doubles with each try (B9.2). */
  reopen(): void {
    this.#drop();
    this.#waitBeforeOpen = this.#reopenWait.next();
  }

  /** An item was given to the program: the next wait before a reopen is 1s again. */
  itemGiven(): void {
    this.#reopenWait.reset();
  }

  /** Ends the reader: the stream is not opened again. */
  end(): void {
    this.#ended = true;
    this.#endSignal.abort();
    this.#drop();
  }

  #drop(): void {
    this.#abort?.abort();
    this.#abort = undefined;
    this.#messages = undefined;
  }
}
