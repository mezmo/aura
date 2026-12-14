// B10.1: a stream is silent 45s after it opened or after its last message,
// however long the reader takes between reads.

import { describe, expect, test } from "vitest";
import { Connection, SILENCE_LIMIT_MS } from "../src/connection.js";
import { hasSettled, ManualClock } from "./manual-clock.js";

/** A stream that sends the messages given, then nothing until it is stopped. */
function stream<M>(messages: readonly M[]): (signal: AbortSignal) => AsyncIterable<M> {
  return async function* (signal: AbortSignal) {
    yield* messages;
    await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }));
  };
}

describe("silence", () => {
  test("a reader that holds a message past the limit finds the stream silent at once", async () => {
    const clock = new ManualClock();
    let opens = 0;
    const connection = new Connection(clock, (signal) => {
      opens++;
      return stream(["first"])(signal);
    });

    expect(await connection.next()).toEqual({ kind: "message", message: "first" });

    // The program takes 60s with the message before it reads again.
    clock.advance(60_000);
    const read = connection.next();
    expect(await hasSettled(read)).toBe(true);
    expect(await read).toEqual({ kind: "stopped", failure: undefined });

    connection.reopen();
    const reopened = connection.next();
    clock.advance(1_000);
    expect(await reopened).toEqual({ kind: "message", message: "first" });
    expect(opens).toBe(2);
    connection.end();
  });

  test("a read waits only for what is left of the limit", async () => {
    const clock = new ManualClock();
    const connection = new Connection(clock, stream(["first"]));

    expect(await connection.next()).toEqual({ kind: "message", message: "first" });
    clock.advance(30_000);
    const read = connection.next();
    expect(await hasSettled(read)).toBe(false);
    clock.advance(SILENCE_LIMIT_MS - 30_000 - 1);
    expect(await hasSettled(read)).toBe(false);
    clock.advance(1);
    expect(await read).toEqual({ kind: "stopped", failure: undefined });
  });

  test("each message gives the stream the whole limit again", async () => {
    const clock = new ManualClock();
    const connection = new Connection(clock, stream(["first", "second"]));

    clock.advance(40_000);
    expect(await connection.next()).toEqual({ kind: "message", message: "first" });
    clock.advance(40_000);
    expect(await connection.next()).toEqual({ kind: "message", message: "second" });
    const read = connection.next();
    clock.advance(SILENCE_LIMIT_MS - 1);
    expect(await hasSettled(read)).toBe(false);
    connection.end();
  });
});
