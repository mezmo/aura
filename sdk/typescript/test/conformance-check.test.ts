// The conformance runner's own checks: a case's expectations are read
// strictly, so a malformed one fails instead of passing loosely.

import { describe, expect, test } from "vitest";
import type { ExpectedCall, Json } from "./conformance/case.js";
import { checkCalls, checkResults } from "./conformance/check.js";
import type { RecordedCall } from "./conformance/server.js";

const FIRST_KEY = "key-1";

function startSentWithKey(key: string): RecordedCall {
  return { call: "StartRun", request: {}, headers: [["idempotency-key", key]], httpVersion: "HTTP/1.1", atMs: 0 };
}

function startExpectedWithKey(keyCheck: Json): ExpectedCall {
  return { call: "StartRun", request: {}, headers: { "idempotency-key": keyCheck } };
}

describe("a bound header", () => {
  test("passes when its value is none of the values ruled out", () => {
    expect(() =>
      checkCalls("c", [startExpectedWithKey({ bind: "round 2", not: [FIRST_KEY] })], [startSentWithKey("key-2")]),
    ).not.toThrow();
  });

  test("fails when its value is one the case rules out", () => {
    expect(() =>
      checkCalls("c", [startExpectedWithKey({ bind: "round 2", not: [FIRST_KEY] })], [startSentWithKey(FIRST_KEY)]),
    ).toThrow("a value the case rules out");
  });

  test("fails on a ruled-out list that is null or not texts", () => {
    for (const ruledOut of [null, "key-1", [1]] as Json[]) {
      expect(() =>
        checkCalls("c", [startExpectedWithKey({ bind: "round 2", not: ruledOut })], [startSentWithKey("key-2")]),
      ).toThrow("not a list of texts");
    }
  });

  test("fails on a field the runner does not read", () => {
    expect(() =>
      checkCalls("c", [startExpectedWithKey({ bind: "round 2", only: ["key-2"] })], [startSentWithKey("key-2")]),
    ).toThrow("fields this runner does not read: only");
  });
});

describe("a printed check", () => {
  const printedError = { case: "Transport", printed: ["the call failed", "Transport(the call failed)"] };

  test("passes when every form holds each text and none ruled out", () => {
    expect(() =>
      checkResults("c", { case: "Transport", printed: { contains: ["call failed"], lacks: ["secret"] } }, printedError),
    ).not.toThrow();
  });

  test("fails on a list that is not texts", () => {
    expect(() =>
      checkResults("c", { case: "Transport", printed: { contains: [42], lacks: [] } }, printedError),
    ).toThrow("not a list of texts");
  });

  test("fails on a field the runner does not read", () => {
    expect(() =>
      checkResults("c", { case: "Transport", printed: { contains: [], starts: ["the"] } }, printedError),
    ).toThrow("fields this runner does not read: starts");
  });
});
