// What the SDK hands back, in the forms sdk/conformance/README.md gives.

import { inspect } from "node:util";
import { toJson } from "@bufbuild/protobuf";
import {
  AuraError,
  type CancelCause,
  type CancelOutcome,
  type ClientToolCall,
  type ClientToolResult,
  type ClientTools,
  type History,
  type LastReply,
  type NewestRuns,
  RunId,
  type RunOfRound,
  type RuntimeActivity,
  type RuntimeEvent,
  type Reply,
  type ReplyOutcome,
  type RunActivity,
  type SessionActivity,
  type SessionEvent,
  type SessionsView,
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

/** Each tool of the set, in its order, with its description and schema. */
export function clientTools(tools: ClientTools): Json {
  return tools.values().map((tool) => ({
    name: tool.name.text,
    description: tool.description,
    parameters: tool.parameters as Json,
  }));
}

function clientToolCall(call: ClientToolCall): Json {
  return { id: call.id.text, tool: call.tool.text, arguments: call.arguments };
}

function clientToolResults(results: readonly ClientToolResult[]): Json {
  return results.map((answered) => ({ call: clientToolCall(answered.call), result: answered.result }));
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
  return { id: at.event.text, seq: Number(at.sequence.value) };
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

/**
 * Every way an error prints, its causes' included. The stack's frames are
 * left out of the inspected form: they name this program's files and lines,
 * nothing AURA sent, and a line number can hold any digits a case lacks.
 */
function printed(error: Error): Json {
  const forms: Json[] = [];
  let next: unknown = error;
  while (next instanceof Error) {
    forms.push(String(next), inspect(next, { depth: 6 }).replace(/^\s+at .*$\n?/gm, ""));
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
    ["tries", "tries"],
    ["round", "round"],
    ["run", "run"],
    ["mostRuns", "most_runs"],
  ] as const) {
    const value = fields[field];
    if (typeof value === "string" || typeof value === "number") {
      body[key] = value;
    } else if (value instanceof RunId) {
      body[key] = value.text;
    }
  }
  if (thrown.cause instanceof AuraError && !(thrown.cause instanceof TransportError)) {
    body["cause"] = errorBody(thrown.cause);
  }
  body["printed"] = printed(thrown);
  return body;
}

export function reply(answer: Reply): Json {
  switch (answer.kind) {
    case "answered":
      return { answered: { text: answer.text, usage: usage(answer.usage) } };
    case "cancelled":
      return {
        cancelled: {
          cause: cause(answer.cause),
          reason: answer.reason ?? null,
          partial: answer.partial,
          usage: usage(answer.usage),
        },
      };
    case "failed":
      return { failed: { message: answer.message, usage: usage(answer.usage) } };
    case "parked":
      return { parked: { partial: answer.partial, usage: usage(answer.usage) } };
    case "clientToolCalls":
      return {
        client_tool_calls: { calls: answer.calls.map(clientToolCall), usage: usage(answer.usage) },
      };
  }
}

export function replyOutcome(outcome: ReplyOutcome): Json {
  switch (outcome.kind) {
    case "replied":
      return { replied: { run: summary(outcome.run.summary), reply: reply(outcome.reply) } };
    case "refused":
      return { refused: errorBody(outcome.refusal) };
    case "startUnanswered":
      return { start_unanswered: { printed: printed(outcome.error) } };
    case "replyUnread":
      return { reply_unread: { run: summary(outcome.run.summary), error: errorBody(outcome.error) } };
  }
}

export function cancelOutcome(outcome: CancelOutcome): Json {
  return outcome.kind === "stopping"
    ? { stopping: summary(outcome.summary) }
    : { already_ended: summary(outcome.summary) };
}

function activity(of: SessionActivity): Json {
  switch (of.kind) {
    case "ended":
      return "ended";
    case "parked":
      return "parked";
    case "active":
      switch (of.run.kind) {
        case "preparing":
          return { preparing: { run: of.run.id.text } };
        case "running":
          return { running: { run: of.run.id.text, waits_on_approval: of.run.waitsOnApproval } };
        case "stopping":
          return { stopping: { run: of.run.id.text } };
      }
  }
}

export function sessions(view: SessionsView): Json {
  return view.sessions().map((session) => ({
    id: session.id.text,
    agent: session.agent.text,
    activity: activity(session.activity),
    labels: labelsByKey(session.labels),
  }));
}

export function sessionEvent(item: SessionEvent): Json {
  return { run: item.run?.text ?? null, event: runEvent(item.event) };
}

export function runActivity(item: RunActivity): Json {
  return item.kind === "event"
    ? { event: { run: item.run.text, session: item.session.text, event: runEvent(item.event) } }
    : { missed: item.missedEvents === undefined ? null : Number(item.missedEvents) };
}

export function history(made: History): Json {
  return made.messages().map((message): Json => {
    switch (message.role) {
      case "assistant":
        return { assistant: message.text };
      case "clientToolResults":
        return { client_tool_results: clientToolResults(message.results) };
      case "user":
        return message.author === undefined
          ? { user: message.text }
          : { user: message.text, author: message.author.text };
    }
  });
}

/** Every way a value prints: as text and as Node's inspect shows it. */
export function printedForms(value: unknown): Json {
  return { printed: [String(value), inspect(value, { depth: 6 })] };
}

export function runtimeActivity(item: RuntimeActivity): Json {
  return item.kind === "event"
    ? { event: runtimeEvent(item.event) }
    : { missed: item.missedEvents === undefined ? null : Number(item.missedEvents) };
}

/** A word the client knows as itself, and a newer one as `{"unknown": word}`. */
function word(value: string | { readonly unknown: string }): Json {
  return typeof value === "string" ? value : { unknown: value.unknown };
}

function runtimeEvent(event: RuntimeEvent): Json {
  switch (event.kind) {
    case "sessionJournalStalled": {
      const stalled = event.stalled;
      return {
        session_journal_stalled: {
          session: stalled.session.text,
          run: stalled.run?.text ?? null,
          event: stalled.event.text,
          event_type: stalled.eventType?.text ?? null,
          attempt: stalled.attempt,
          refusal_class: word(stalled.refusalClass),
        },
      };
    }
    case "startRefused": {
      const refused = event.refused;
      return {
        start_refused: {
          ingress: word(refused.ingress),
          session: refused.session?.text ?? null,
          agent: refused.agent?.text ?? null,
          reason: word(refused.reason),
          status: refused.status,
        },
      };
    }
    case "unknown":
      return { unknown: { type: event.eventType, json: event.json } };
  }
}

export function runOfRound(run: RunOfRound): Json {
  return { round: run.round, outcome: startOutcome(run.outcome) };
}

export function newestRuns(newest: NewestRuns): Json {
  return {
    groups: newest.groups.map((group) => ({
      group: labels(group.group),
      round: group.round,
      run: summary(group.run.summary),
    })),
    runs_without_group: newest.runsWithoutGroup.map((run) => summary(run.summary)),
  };
}

export function lastReply(last: LastReply): Json {
  return {
    run: last.run.text,
    reply: reply(last.reply),
    rounds: last.rounds,
    client_tool_results: last.clientToolResults.map(clientToolResults),
  };
}
