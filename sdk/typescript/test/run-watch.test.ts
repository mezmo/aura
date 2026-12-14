// The run watch gives nothing once the program has ended it, not even the
// item it held back behind a `Missed` (B9.6).

import { create } from "@bufbuild/protobuf";
import { describe, expect, test } from "vitest";
import {
  HeartbeatSchema,
  ResyncSchema,
  type WatchRunsResponse,
  WatchRunsResponseSchema,
} from "../src/gen/aura/runtime/v1/runtime_pb.js";
import { EventType, EventTypes, WatchRuns } from "../src/index.js";
import type { Rpc } from "../src/transport.js";
import { ManualClock, settle } from "./manual-clock.js";

function heartbeat(): WatchRunsResponse {
  return create(WatchRunsResponseSchema, { item: { case: "heartbeat", value: create(HeartbeatSchema, {}) } });
}

function resync(missedEvents: bigint): WatchRunsResponse {
  return create(WatchRunsResponseSchema, { item: { case: "resync", value: create(ResyncSchema, { missedEvents }) } });
}

describe("run watch", () => {
  test("return() drops the item held behind a Missed", async () => {
    const clock = new ManualClock();
    // The first stream sends a heartbeat and ends; the second sends a resync,
    // which the watch gives after the Missed it owes for the stop.
    const streams: WatchRunsResponse[][] = [[heartbeat()], [resync(3n)]];
    const rpc = {
      watchRuns: async function* (_request: unknown, _options: { signal: AbortSignal }) {
        yield* streams.shift() ?? [];
      },
    } as unknown as Rpc;
    const watch = new WatchRuns({ rpc, clock }).include(new EventTypes(EventType.parse("started"))).events();

    const first = watch.next();
    await settle();
    clock.advance(1_000);
    expect(await first).toEqual({ done: false, value: { kind: "missed", missedEvents: undefined } });

    await watch.return();
    expect(await watch.next()).toEqual({ done: true, value: undefined });
  });
});
