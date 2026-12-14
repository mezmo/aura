// Where the SDK takes its time from. Every wait the SDK makes, before a
// reopen, a start sent again or a stream found silent, goes through the
// client's clock, so a program or a test can give it one of its own.

/** The time the SDK reads and waits on. */
export interface Clock {
  /** Milliseconds since some fixed moment. */
  now(): number;
  /** Resolves once the given milliseconds pass, or at once when the signal aborts. */
  sleep(ms: number, signal?: AbortSignal): Promise<void>;
}

/** The platform's time, from `setTimeout` and `performance.now`. */
export const realClock: Clock = {
  now: () => performance.now(),
  sleep: (ms, signal) =>
    new Promise((resolve) => {
      if (signal?.aborted) {
        resolve();
        return;
      }
      const timer = setTimeout(() => {
        signal?.removeEventListener("abort", stop);
        resolve();
      }, ms);
      const stop = () => {
        clearTimeout(timer);
        resolve();
      };
      signal?.addEventListener("abort", stop, { once: true });
    }),
};
