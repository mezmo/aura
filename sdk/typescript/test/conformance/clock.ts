// The paused clock a case with `"clock": "paused"` runs on: time stands
// still and moves on only once the program and the test server have been
// quiet for a moment of real time, straight to the next wait that is due.

import type { Clock } from "../../src/index.js";

interface Timer {
  readonly at: number;
  readonly order: number;
  readonly resolve: () => void;
}

/** Real time with no activity before the clock moves on. */
const QUIET_MS = 15;

export class PausedClock implements Clock {
  #now = 0;
  #order = 0;
  #timers: Timer[] = [];
  #lastActivity = performance.now();
  #running = true;

  constructor() {
    void this.#drive();
  }

  now(): number {
    return this.#now;
  }

  sleep(ms: number, signal?: AbortSignal): Promise<void> {
    return new Promise((resolve) => {
      if (signal?.aborted) {
        resolve();
        return;
      }
      const timer: Timer = { at: this.#now + ms, order: this.#order++, resolve };
      this.#timers.push(timer);
      signal?.addEventListener(
        "abort",
        () => {
          this.#timers = this.#timers.filter((other) => other !== timer);
          resolve();
        },
        { once: true },
      );
    });
  }

  /** Something happened on the loopback connection: hold the clock a moment. */
  noteActivity(): void {
    this.#lastActivity = performance.now();
  }

  stop(): void {
    this.#running = false;
  }

  async #drive(): Promise<void> {
    while (this.#running) {
      await new Promise((resolve) => setTimeout(resolve, QUIET_MS));
      if (performance.now() - this.#lastActivity < QUIET_MS || this.#timers.length === 0) {
        continue;
      }
      const next = this.#timers.reduce((soonest, timer) =>
        timer.at < soonest.at || (timer.at === soonest.at && timer.order < soonest.order) ? timer : soonest,
      );
      this.#now = Math.max(this.#now, next.at);
      const due = this.#timers
        .filter((timer) => timer.at <= this.#now)
        .sort((left, right) => left.at - right.at || left.order - right.order);
      this.#timers = this.#timers.filter((timer) => timer.at > this.#now);
      for (const timer of due) {
        timer.resolve();
      }
      this.noteActivity();
    }
  }
}
