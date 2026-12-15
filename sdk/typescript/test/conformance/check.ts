// Comparing what the SDK did with what the case expects, as the Rust
// runner's check.rs does.

import { isDeepStrictEqual } from "node:util";
import type { ExpectedCall, Json, JsonObject } from "./case.js";
import type { RecordedCall } from "./server.js";

function isObject(value: Json | undefined): value is JsonObject {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/**
 * Whether something was printed, and every printed form holds each
 * `contains` text and no `lacks` text.
 */
function printedAsExpected(expected: JsonObject, printed: Json[]): boolean {
  const unknownFields = Object.keys(expected).filter((field) => field !== "contains" && field !== "lacks");
  if (unknownFields.length > 0) {
    throw new Error(`a printed check has fields this runner does not read: ${unknownFields.join(", ")}`);
  }
  const texts = (key: string): string[] => {
    const listed = expected[key];
    if (listed === undefined) {
      return [];
    }
    if (!Array.isArray(listed) || !listed.every((text) => typeof text === "string")) {
      throw new Error(`a printed check's \`${key}\` is not a list of texts`);
    }
    return listed as string[];
  };
  const forms = printed.filter((form): form is string => typeof form === "string");
  return (
    forms.length > 0 &&
    forms.every((form) => texts("contains").every((text) => form.includes(text)) && !texts("lacks").some((text) => form.includes(text)))
  );
}

/**
 * Whether the actual value matches the expected one, at any depth. `printed`
 * is checked only where the case gives it, and left out of the keys compared.
 */
function valueMatches(expected: Json, actual: Json | undefined): boolean {
  if (isObject(expected) && isObject(actual)) {
    const expectedPrinted = expected["printed"];
    const actualPrinted = actual["printed"];
    let printedMatches = true;
    if (isObject(expectedPrinted) && Array.isArray(actualPrinted)) {
      printedMatches = printedAsExpected(expectedPrinted, actualPrinted);
    } else if (expectedPrinted !== undefined) {
      printedMatches = isDeepStrictEqual(actualPrinted, expectedPrinted);
    }
    const keys = (object: JsonObject) => Object.keys(object).filter((key) => key !== "printed").sort();
    return (
      printedMatches &&
      isDeepStrictEqual(keys(expected), keys(actual)) &&
      keys(expected).every((key) => valueMatches(expected[key] ?? null, actual[key]))
    );
  }
  if (Array.isArray(expected) && Array.isArray(actual)) {
    return expected.length === actual.length && expected.every((item, index) => valueMatches(item, actual[index]));
  }
  return isDeepStrictEqual(expected, actual);
}

function resultMatches(expected: Json, actual: Json): boolean {
  const okValue = isObject(expected) ? expected["ok"] : undefined;
  if (isObject(okValue) && okValue["contains"] !== undefined && isObject(actual) && Array.isArray(actual["printed"])) {
    return printedAsExpected(okValue, actual["printed"]);
  }
  return valueMatches(expected, actual);
}

export function checkResults(caseName: string, expected: Json, actual: Json): void {
  const matches =
    Array.isArray(expected) && Array.isArray(actual) && expected.length === actual.length
      ? expected.every((item, index) => resultMatches(item, actual[index] ?? null))
      : resultMatches(expected, actual);
  if (!matches) {
    throw new Error(
      `case ${caseName}: the result differs\nexpected:\n${JSON.stringify(expected, null, 1)}\nactual:\n${JSON.stringify(actual, null, 1)}`,
    );
  }
}

function headerValues(call: RecordedCall, name: string): string[] {
  return call.headers.filter(([header]) => header === name).map(([, value]) => value);
}

function isIdempotencyKey(text: string): boolean {
  return /^[\x21-\x7e]{1,255}$/.test(text);
}

const LATENESS_ALLOWED_MS = 250;

export function checkCalls(caseName: string, expected: ExpectedCall[], actual: readonly RecordedCall[]): void {
  const fail = (what: string): never => {
    throw new Error(`case ${caseName}: ${what}`);
  };
  if (expected.length !== actual.length) {
    fail(
      `expected ${expected.length} calls, the SDK made these:\n${actual.map((call) => `${call.call} ${JSON.stringify(call.request)}`).join("\n")}`,
    );
  }
  const valuesByBinding = new Map<string, string>();
  expected.forEach((want, number) => {
    const got = actual[number] as RecordedCall;
    if (want.call !== got.call) {
      fail(`call ${number} is ${got.call}, not ${want.call}`);
    }
    if (!isDeepStrictEqual(want.request, got.request)) {
      fail(`the request of call ${number} (${got.call}):\nexpected ${JSON.stringify(want.request)}\nactual   ${JSON.stringify(got.request)}`);
    }
    for (const [name, value] of Object.entries(want.headers ?? {})) {
      const sent = headerValues(got, name);
      if (isObject(value) && typeof value["bind"] === "string") {
        const binding = value["bind"];
        const unknownFields = Object.keys(value).filter((field) => field !== "bind" && field !== "not");
        if (unknownFields.length > 0) {
          fail(`header ${name} on call ${number} has fields this runner does not read: ${unknownFields.join(", ")}`);
        }
        const unwanted = value["not"] === undefined ? [] : value["not"];
        if (!Array.isArray(unwanted) || !unwanted.every((text) => typeof text === "string")) {
          fail(`header ${name} on call ${number} has a \`not\` that is not a list of texts`);
        }
        const [only, ...more] = sent;
        if (only === undefined || more.length > 0) {
          fail(`header ${name} on call ${number} comes ${sent.length} times, not once`);
        }
        if (!isIdempotencyKey(only as string)) {
          fail(`header ${name} on call ${number} is not a key: ${only}`);
        }
        if ((unwanted as string[]).includes(only as string)) {
          fail(`header ${name} on call ${number} is a value the case rules out: ${only}`);
        }
        const bound = valuesByBinding.get(binding);
        if (bound === undefined) {
          for (const [other, otherValue] of valuesByBinding) {
            if (otherValue === only) {
              fail(`header ${name} on call ${number} is the value bound to \`${other}\``);
            }
          }
          valuesByBinding.set(binding, only as string);
        } else if (bound !== only) {
          fail(`header ${name} on call ${number} differs from the value bound to \`${binding}\``);
        }
        continue;
      }
      const wanted: string[] =
        value === null ? [] : typeof value === "string" ? [value] : (value as Json[]).map((item) => item as string);
      // `fetch` merges repeated request headers into one comma-joined line,
      // which RFC 9110 5.3 makes the same field, so the lines compare joined.
      const sameJoined = wanted.length > 0 && wanted.join(", ") === sent.join(", ");
      if (!isDeepStrictEqual(wanted, sent) && !sameJoined) {
        fail(`header ${name} on call ${number} (${got.call}): expected ${JSON.stringify(wanted)}, sent ${JSON.stringify(sent)}`);
      }
    }
    if (want.http_version !== undefined && want.http_version !== got.httpVersion) {
      fail(`the HTTP version of call ${number} is ${got.httpVersion}, not ${want.http_version}`);
    }
    if (want.at_ms !== undefined && !(got.atMs >= want.at_ms && got.atMs < want.at_ms + LATENESS_ALLOWED_MS)) {
      fail(`call ${number} reached the server at ${Math.round(got.atMs)}ms, not at ${want.at_ms}ms`);
    }
  });
}
