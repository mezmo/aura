// The key of each round's start (B38.3), as crates/aura-sdk/src/rounds.rs
// checks the Rust SDK's.

import { expect, test } from "vitest";
import { IdempotencyKey } from "../src/index.js";
import { keyOfRound } from "../src/rounds.js";

test("the first round keeps the key and later rounds add their number", () => {
  const key = IdempotencyKey.parse("msg-1");
  expect(keyOfRound(key, 1)).toBe(key);
  expect(keyOfRound(key, 2)?.text).toBe("msg-1:2");
  expect(keyOfRound(key, 10)?.text).toBe("msg-1:10");
});

test("a round key too long is none", () => {
  const longest = IdempotencyKey.parse("k".repeat(255));
  expect(keyOfRound(longest, 1)).toBe(longest);
  expect(keyOfRound(longest, 2)).toBeUndefined();
});
