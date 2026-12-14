// What the SDK hands back, in the forms sdk/conformance/README.md gives.

import { inspect } from "node:util";
import { toJson } from "@bufbuild/protobuf";
import {
  AuraError,
  type CancelCause,
  type Delivery,
  type Ending,
  type Labels,
  type Position,
  type ResumePoint,
  type RunEvent,
  type RunSummary,
  type StartOutcome,
  TransportError,
  type Usage,
} from "../../src/index.js";
import { SessionEventSchema } from "../../src/gen/aura/runtime/v1/runtime_pb.js";
import type { Json, JsonObject } from "./case.js";

export function ok(value: Json): Json {
  return { ok: value };
}

export function usage(spent: Usage): Json {
  return {
    prompt: Number(spent.promptTokens),
    completion: Number(spent.completionTokens),
    total: Number(spent.totalTokens),
  };
}

export function labels(set: Labels): Json {
  return [...set.entries()].map(([key, value]) => [key.text, value.text]);
}

function labelsByKey(set: Labels): Json {
  return Object.fromEntries([...set.entries()].map(([key, value]) => [key.text, value.text]));
}

export function summary(run: RunSummary): Json {
  return {
    id: run.id.text,
    session: run.session.text,
    agent: run.agent.text,
    status: run.status,
    labels: labelsByKey(run.labels),
    usage: usage(run.usage),
  };
}

export function startOutcome(outcome: StartOutcome): Json {
  return outcome.kind === "started"
    ? { started: summary(outcome.run.summary) }
    : { found_by_key: summary(outcome.run.summary) };
}

export function position(at: Position): Json {
  return { id: at.event.text, seq: Number(at.sequence) };
}

export function resumePoint(point: ResumePoint): Json {
  return { run: point.run.text, after: point.after === undefined ? null : position(point.after) };
}

function cause(why: CancelCause): Json {
  return typeof why === "string" ? why : { unknown: why.unknown };
}

export function ending(how: Ending): Json {
  switch (how.kind) {
    case "finished":
      return { finished: { usage: usage(how.usage) } };
    case "cancelled":
      return { cancelled: { cause: cause(how.cause), reason: how.reason ?? null, usage: usage(how.usage) } };
    case "failed":
      return { failed: { message: how.message, usage: usage(how.usage) } };
    case "parked":
      return { parked: { checkpoint: how.checkpoint.text, usage: usage(how.usage) } };
  }
}

export function runEvent(event: RunEvent): Json {
  switch (event.kind) {
    case "queued":
      return "queued";
    case "gap":
      return "gap";
    case "text":
      return { text: { agent: event.agent.text, text: event.text } };
    case "reasoning":
      return { reasoning: { agent: event.agent.text, text: event.text } };
    case "toolStarted":
      return { tool_started: { agent: event.agent.text, call: event.call.text, tool: event.tool.text } };
    case "toolFinished": {
      const outcome: Json =
        event.outcome.kind === "succeeded"
          ? { succeeded: { result: event.outcome.result } }
          : event.outcome.kind === "failed"
            ? { failed: { error: event.outcome.error } }
            : { unknown: event.outcome.word };
      return {
        tool_finished: {
          agent: event.agent.text,
          call: event.call.text,
          tool: event.tool.text,
          outcome,
          duration_ms: Number(event.durationMs),
        },
      };
    }
    case "approvalPending":
      return {
        approval_pending: {
          agent: event.agent.text,
          decision: event.decision.text,
          tool: event.tool.text,
          mcp_server: event.mcpServer ?? null,
          arguments: event.arguments as Json,
          expires_at: event.expiresAt,
        },
      };
    case "ended":
      return { ended: ending(event.ending) };
    case "other":
      return { other: { type: event.eventType.text, event: toJson(SessionEventSchema, event.event) as Json } };
    case "unknown":
      return { unknown: { type: event.eventType, json: event.json } };
  }
}

export function delivery(delivered: Delivery): Json {
  return { run: delivered.run.text, position: position(delivered.position), event: runEvent(delivered.event) };
}

/** Every way an error prints, its causes' included. */
function printed(error: Error): Json {
  const forms: Json[] = [];
  let next: unknown = error;
  while (next instanceof Error) {
    forms.push(String(next), inspect(next, { depth: 6 }));
    next = next.cause;
  }
  return forms;
}

/**
 * An error as the case names it: its type, its case, what it reports, its
 * cause when the cause is a refusal of its own, and every way it prints.
 */
export function error(thrown: unknown): Json {
  if (!(thrown instanceof AuraError)) {
    throw thrown;
  }
  return { error: errorBody(thrown) };
}

function errorBody(thrown: AuraError): JsonObject {
  const body: JsonObject = { error: thrown.name, case: thrown.case };
  const fields = thrown as unknown as { [key: string]: unknown };
  for (const [field, key] of [
    ["kind", "kind"],
    ["char", "char"],
    ["chars", "chars"],
    ["bytes", "bytes"],
    ["seconds", "seconds"],
    ["headerName", "name"],
    ["serverName", "name"],
    ["toolName", "name"],
    ["key", "key"],
  ] as const) {
    const value = fields[field];
    if (typeof value === "string" || typeof value === "number") {
      body[key] = value;
    }
  }
  if (thrown.cause instanceof AuraError && !(thrown.cause instanceof TransportError)) {
    body["cause"] = errorBody(thrown.cause);
  }
  body["printed"] = printed(thrown);
  return body;
}
