// The conformance cases in sdk/conformance/cases/, run against the
// TypeScript SDK. A case whose rules are not ported yet is skipped with the
// reason, never passed.

import { afterAll, describe, test } from "vitest";
import { type Case, caseNames, type Json, loadCase } from "./conformance/case.js";
import { checkCalls, checkResults } from "./conformance/check.js";
import { Program } from "./conformance/operations.js";
import { realClock } from "../src/index.js";
import { PausedClock } from "./conformance/clock.js";
import { type ServerClock, TestServer } from "./conformance/server.js";

/** The rules this port carries whole. */
const PORTED_RULES = new Set([
  "B1", "B2", "B3", "B4", "B5", "B6", "B7", "B8", "B9", "B10",
  "B11", "B12", "B13", "B14", "B15", "B16", "B17", "B18", "B19", "B20",
]);

/** Claims of other rules this port carries, as a case names them. */
const PORTED_CLAIMS = new Set<string>([]);

/** Why a case is skipped, or nothing for a case that runs. */
function skipReason(conformanceCase: Case): string | undefined {
  const notPorted = conformanceCase.rules.filter((claim) => {
    const id = claim.split("@")[0] ?? claim;
    const rule = id.split(".")[0] ?? id;
    return !PORTED_RULES.has(rule) && !PORTED_CLAIMS.has(id);
  });
  if (notPorted.length > 0) {
    return `not ported yet (${notPorted.join(", ")})`;
  }
  if (conformanceCase.tls !== undefined) {
    return "not ported yet (TLS)";
  }
  if (conformanceCase.client?.builder?.["protocol"] === "grpc") {
    return "gRPC needs HTTP/2 trailers, which fetch does not give";
  }
  return undefined;
}

/** The paused clock of the case running, which hears of each fetch the SDK makes. */
let pausedClock: PausedClock | undefined;
const platformFetch = globalThis.fetch;
globalThis.fetch = (async (...args: Parameters<typeof fetch>) => {
  pausedClock?.noteActivity();
  try {
    return await platformFetch(...args);
  } finally {
    pausedClock?.noteActivity();
  }
}) as typeof fetch;

async function runCase(conformanceCase: Case): Promise<void> {
  const paused = conformanceCase.clock === "paused" ? new PausedClock() : undefined;
  pausedClock = paused;
  const clock: ServerClock = paused ?? realClock;
  const server = await TestServer.start(
    conformanceCase.server ?? {},
    conformanceCase.unanswered_connections ?? 0,
    clock,
  );
  try {
    const program = new Program(conformanceCase.client, server.url, clock);
    let actual: Json;
    if (Array.isArray(conformanceCase.do)) {
      const results: Json[] = [];
      for (const op of conformanceCase.do) {
        results.push(await program.run(op));
      }
      actual = results;
    } else {
      actual = await program.run(conformanceCase.do);
    }
    checkResults(conformanceCase.name, conformanceCase.expect.result, actual);
    if (conformanceCase.expect.calls !== undefined) {
      checkCalls(conformanceCase.name, conformanceCase.expect.calls, server.calls);
    }
  } finally {
    paused?.stop();
    pausedClock = undefined;
    await server.close();
  }
}

const tally = { passed: [] as string[], skipped: [] as string[], failed: [] as string[] };

describe("conformance", () => {
  for (const name of caseNames()) {
    const conformanceCase = loadCase(name);
    const reason = skipReason(conformanceCase);
    if (reason !== undefined) {
      tally.skipped.push(`${name}: ${reason}`);
      test.skip(`${name} [skipped: ${reason}]`, () => {});
      continue;
    }
    test(name, async () => {
      try {
        await runCase(conformanceCase);
        tally.passed.push(name);
      } catch (error) {
        tally.failed.push(name);
        throw error;
      }
    });
  }
});

afterAll(() => {
  const skippedByReason = new Map<string, number>();
  for (const skipped of tally.skipped) {
    const reason = skipped.slice(skipped.indexOf(": ") + 2).replace(/ \(.*\)$/, "");
    skippedByReason.set(reason, (skippedByReason.get(reason) ?? 0) + 1);
  }
  const lines = [
    `conformance: ${tally.passed.length} passed, ${tally.skipped.length} skipped, ${tally.failed.length} failed`,
    ...[...skippedByReason].map(([reason, count]) => `  skipped ${count}: ${reason}`),
    ...tally.failed.map((name) => `  failed: ${name}`),
  ];
  console.log(lines.join("\n"));
});
