// A session's event as the runtime API's events route sends it, written as
// the contract's `SessionEvent` (B6.4).
//
// The route sends the JSON of `aura_events::run::SessionEvent`. This module
// reads that JSON as serde reads it and writes the contract's message as
// `aura-runtime-proto`'s `event_message.rs` does, with its `agent_kind.rs`
// and `lifecycle_kind.rs` below it in the same order and under the same
// names, so the two read side by side.
//
// Serde reads the whole event before the Rust mapping writes it. Here both
// happen in one pass: a value this client reads as unknown, or one the
// contract's message cannot hold, is noted on `KindNotWritten` and the
// reading goes on, so a later value that is not the event's shape still
// refuses the whole body.
//
// The client is generated from the contract's newest version, so every kind
// the mapping writes is one it knows, and the Rust mapping's version checks
// have nothing to do here.

import { create, type JsonObject, type JsonValue, type MessageInitShape } from "@bufbuild/protobuf";
import {
  type AgentEvent,
  type AgentEventSchema,
  ApprovalCancelled_Reason,
  HistorySource,
  type LifecycleEvent,
  type LifecycleEventSchema,
  LivenessPolicy,
  ObserverDetached_Cause,
  Observer_Kind,
  type SessionEvent,
  SessionEventSchema,
  WorkerPhase_Phase,
} from "./gen/aura/runtime/v1/runtime_pb.js";

/** Why a body is not one event as the events route writes it. */
export class EventJsonRefusal {
  constructor(readonly reason: "notJson" | "notAnEvent") {}
}

/** One event read from its JSON. */
export interface EventJson {
  readonly sessionId: string;
  /** The run's id, a UUID in its hyphenated form. */
  readonly runId: string | undefined;
  readonly seq: bigint;
  /** The event as the contract's message. */
  readonly message: SessionEvent | undefined;
}

/** Why an event's kind is not written as the contract's message for it. */
class KindNotWritten {
  /** The event holds a value this client reads as unknown. */
  unreadable = false;
  /** The contract's message cannot hold one of the event's values, such as tool arguments that are not a JSON object. */
  notRepresentable = false;
}

type AgentKind = NonNullable<Exclude<MessageInitShape<typeof AgentEventSchema>, AgentEvent>["kind"]>;
type LifecycleKind = NonNullable<Exclude<MessageInitShape<typeof LifecycleEventSchema>, LifecycleEvent>["kind"]>;
type SessionPayload = NonNullable<Exclude<MessageInitShape<typeof SessionEventSchema>, SessionEvent>["payload"]>;

// ---------------------------------------------------------------------------
// event_message.rs
// ---------------------------------------------------------------------------

/**
 * Reads the given body, the JSON of one session event, and writes it as the
 * contract's message.
 *
 * - An agent or lifecycle event is that kind's message, with its wire type
 *   name.
 * - A kind whose values its message cannot hold is the `unknown` arm of its
 *   level, with its type name and the JSON of its payload.
 * - An event holding a value this client reads as unknown has no message.
 *
 * Throws `EventJsonRefusal` for a body that is not JSON, or not an event as
 * the route writes it.
 */
export function readEventJson(body: string): EventJson {
  let json: Json;
  try {
    json = parseJson(body);
  } catch {
    throw new EventJsonRefusal("notJson");
  }
  const fields = objectFields(json);
  const notWritten = new KindNotWritten();
  const sessionId = required(fields, "session_id", sessionIdText);
  const runId = optional(fields, "run_id", uuidText);
  const id = required(fields, "id", uuidText);
  const seq = required(fields, "seq", sequenceNumber);
  const at = required(fields, "at", unsigned);
  const payload = required(fields, "payload", (value) => sessionEventPayload(objectFields(value), notWritten));
  const message = notWritten.unreadable
    ? undefined
    : create(SessionEventSchema, { sessionId, runId, id, seq, atUnixMs: signed(at), payload });
  return { sessionId, runId, seq, message };
}

/**
 * An entry of the given session's journal that this client cannot read, at
 * the given number. Its id, run and time are read from the entry's JSON
 * where it has them, and its payload is the envelope's `unknown`, with the
 * payload's type name when the entry names one and the entry's text as JSON.
 */
export function undecodableEntry(sessionId: string, seq: bigint, raw: string): SessionEvent {
  let entry: Json = null;
  try {
    entry = parseJson(raw);
  } catch {
    // Not JSON: the entry names nothing.
  }
  const valueAtPath = (...path: string[]): Json | undefined =>
    path.reduce<Json | undefined>(
      (value, key) => (isObject(value) && Object.hasOwn(value, key) ? value[key] : undefined),
      entry,
    );
  const textAtPath = (...path: string[]): string | undefined => {
    const value = valueAtPath(...path);
    return typeof value === "string" ? value : undefined;
  };
  const typeName = textAtPath("payload", "event", "type") ?? textAtPath("payload", "event", "payload", "type") ?? "";
  return create(SessionEventSchema, {
    sessionId,
    runId: textAtPath("run_id"),
    id: textAtPath("id") ?? "",
    seq,
    atUnixMs: signed(wholeNumberInRange(valueAtPath("at"), 0n, U64_MAX) ?? 0n),
    payload: { case: "unknown", value: { type: typeName, json: raw } },
  });
}

/** The payload, adjacently tagged: `kind` names the half, and the event sits under `event`. */
function sessionEventPayload(payload: JsonFields, notWritten: KindNotWritten): SessionPayload {
  const kind = required(payload, "kind", text);
  switch (kind) {
    case "agent":
      return required(payload, "event", (event) => agentPayload(objectFields(event), notWritten));
    case "lifecycle":
      return required(payload, "event", (event) => lifecyclePayload(objectFields(event), notWritten));
    default:
      return notAnEvent();
  }
}

/** The agent half of an event. */
function agentPayload(event: JsonFields, notWritten: KindNotWritten): SessionPayload {
  const agent = required(event, "agent", emittingAgent);
  const payload = required(event, "payload", objectFields);
  const typeName = required(payload, "type", text);
  const kindWriter = AGENT_KINDS.get(typeName);
  if (kindWriter === undefined) {
    notWritten.unreadable = true;
    return { case: "unknown", value: {} };
  }
  let kind = kindWriter(payload, notWritten);
  if (notWritten.notRepresentable) {
    kind = { case: "unknown", value: { type: typeName, json: jsonText(payload) } };
  }
  return { case: "agent", value: { ...agent, type: typeName, kind } };
}

/** The lifecycle half of an event. */
function lifecyclePayload(event: JsonFields, notWritten: KindNotWritten): SessionPayload {
  const typeName = required(event, "type", text);
  const kindWriter = LIFECYCLE_KINDS.get(typeName);
  if (kindWriter === undefined) {
    notWritten.unreadable = true;
    return { case: "unknown", value: {} };
  }
  let kind = kindWriter(event, notWritten);
  if (notWritten.notRepresentable) {
    kind = { case: "unknown", value: { type: typeName, json: jsonText(event) } };
  }
  return { case: "lifecycle", value: { type: typeName, kind } };
}

/** A JSON object as a `Struct`. Any other JSON value is not one. */
function jsonObject(value: Json, notWritten: KindNotWritten): JsonObject {
  if (!isObject(value)) {
    notWritten.notRepresentable = true;
    return {};
  }
  return structValue(value) as JsonObject;
}

/** The contract's word for a liveness policy. */
function livenessPolicy(value: Json, notWritten: KindNotWritten): LivenessPolicy {
  switch (text(value)) {
    case "cancel":
      return LivenessPolicy.CANCEL;
    case "continue":
      return LivenessPolicy.CONTINUE;
    case "park":
      return LivenessPolicy.PARK;
    default:
      return unknownValue(notWritten, LivenessPolicy.UNSPECIFIED);
  }
}

/** Token counts, flattened onto the event that carries them. */
function usage(fields: JsonFields) {
  return {
    promptTokens: required(fields, "prompt_tokens", unsigned),
    completionTokens: required(fields, "completion_tokens", unsigned),
    totalTokens: required(fields, "total_tokens", unsigned),
  };
}

/** A count as the contract's 32-bit field holds it, `u32::MAX` past it. */
function count(value: bigint): number {
  return value > U32_MAX ? Number(U32_MAX) : Number(value);
}

/** A time in Unix milliseconds as the contract's signed field holds it, `i64::MAX` past it. */
function signed(millis: bigint): bigint {
  return millis > I64_MAX ? I64_MAX : millis;
}

// ---------------------------------------------------------------------------
// event_message/agent_kind.rs
// ---------------------------------------------------------------------------

type AgentKindWriter = (payload: JsonFields, notWritten: KindNotWritten) => AgentKind;

/** The contract's message of each agent event, by its wire type name. */
const AGENT_KINDS = new Map<string, AgentKindWriter>([
  [
    "session_info",
    (payload) => ({
      case: "sessionInfo",
      value: {
        model: required(payload, "model", text),
        modelContextLimit: optional(payload, "model_context_limit", unsigned),
      },
    }),
  ],
  [
    "mcp_status",
    (payload) => ({ case: "mcpStatus", value: { servers: required(payload, "servers", arrayItems(mcpServerStatus)) } }),
  ],
  [
    "skills_rehydrated",
    (payload) => ({ case: "skillsRehydrated", value: { skills: required(payload, "skills", arrayItems(text)) } }),
  ],
  ["text_delta", (payload) => ({ case: "textDelta", value: { content: required(payload, "content", text) } })],
  [
    "reasoning",
    (payload) => ({
      case: "reasoning",
      value: { content: required(payload, "content", text), taskId: optional(payload, "task_id", usizeCount) },
    }),
  ],
  [
    "tool_requested",
    (payload, notWritten) => ({
      case: "toolRequested",
      value: {
        toolCallId: required(payload, "tool_call_id", text),
        toolName: required(payload, "tool_name", text),
        arguments: required(payload, "arguments", (value) => jsonObject(value, notWritten)),
        unparsedArguments: optional(payload, "unparsed_arguments", text),
      },
    }),
  ],
  [
    "tool_start",
    (payload, notWritten) => ({
      case: "toolStart",
      value: {
        toolCallId: required(payload, "tool_call_id", text),
        toolName: required(payload, "tool_name", text),
        progressToken: optional(payload, "progress_token", progressTokenMessage),
        arguments: optional(payload, "arguments", (value) => jsonObject(value, notWritten)),
        taskId: optional(payload, "task_id", usizeCount),
      },
    }),
  ],
  [
    "tool_complete",
    (payload, notWritten) => {
      const toolCallId = required(payload, "tool_call_id", text);
      const toolName = required(payload, "tool_name", text);
      const durationMs = required(payload, "duration_ms", unsigned);
      const outcome = outcomeFields(payload, notWritten);
      const taskId = optional(payload, "task_id", usizeCount);
      return { case: "toolComplete", value: { toolCallId, toolName, durationMs, ...outcome, taskId } };
    },
  ],
  [
    "tool_progress",
    (payload) => {
      const progressToken = required(payload, "progress_token", progressTokenMessage);
      const progress = required(payload, "progress", objectFields);
      return {
        case: "toolProgress",
        value: {
          progressToken,
          current: required(progress, "current", float),
          total: optional(progress, "total", float),
          message: optional(payload, "message", text),
        },
      };
    },
  ],
  [
    "worker_phase",
    (payload, notWritten) => ({
      case: "workerPhase",
      value: {
        phase: required(payload, "phase", (value) => workerPhase(value, notWritten)),
        taskId: optional(payload, "task_id", usizeCount),
      },
    }),
  ],
  [
    "tool_usage",
    (payload) => ({
      case: "toolUsage",
      value: { toolCallIds: required(payload, "tool_call_ids", arrayItems(text)), usage: usage(payload) },
    }),
  ],
  [
    "usage",
    (payload) => ({
      case: "usage",
      value: {
        usage: usage(payload),
        cacheReadInputTokens: optional(payload, "cache_read_input_tokens", unsigned),
        cacheCreationInputTokens: optional(payload, "cache_creation_input_tokens", unsigned),
      },
    }),
  ],
  ["usage_recorded", (payload) => ({ case: "usageRecorded", value: { usage: usage(payload) } })],
  [
    "completed",
    (payload) => ({ case: "completed", value: { content: required(payload, "content", text), usage: usage(payload) } }),
  ],
  [
    "context_usage",
    (payload) => ({
      case: "contextUsage",
      value: {
        contextTokens: required(payload, "context_tokens", unsigned),
        responseTokens: required(payload, "response_tokens", unsigned),
        contextWindow: optional(payload, "context_window", unsigned),
      },
    }),
  ],
  [
    "scratchpad_usage",
    (payload) => ({
      case: "scratchpadUsage",
      value: {
        tokensIntercepted: required(payload, "tokens_intercepted", unsigned),
        tokensExtracted: required(payload, "tokens_extracted", unsigned),
      },
    }),
  ],
  [
    "approval_requested",
    (payload, notWritten) => ({
      case: "approvalRequested",
      value: {
        decisionId: required(payload, "decision_id", text),
        toolName: required(payload, "tool_name", text),
        toolNamespace: optional(payload, "tool_namespace", text),
        origin: required(payload, "origin", (value) => approvalOrigin(value, notWritten)),
        scope: required(payload, "scope", (value) => approvalScope(value, notWritten)),
      },
    }),
  ],
  [
    "approval_pending",
    (payload, notWritten) => ({
      case: "approvalPending",
      value: {
        decisionId: required(payload, "decision_id", text),
        toolName: required(payload, "tool_name", text),
        toolNamespace: optional(payload, "tool_namespace", text),
        arguments: required(payload, "arguments", (value) => jsonObject(value, notWritten)),
        origin: required(payload, "origin", (value) => approvalOrigin(value, notWritten)),
        scope: required(payload, "scope", (value) => approvalScope(value, notWritten)),
        expiresAt: required(payload, "expires_at", text),
      },
    }),
  ],
  [
    "approval_completed",
    (payload, notWritten) => ({
      case: "approvalCompleted",
      value: {
        decisionId: required(payload, "decision_id", text),
        outcome: required(payload, "outcome", (value) => approvalOutcome(value, notWritten)),
        durationMs: required(payload, "duration_ms", unsigned),
        scope: required(payload, "scope", (value) => approvalScope(value, notWritten)),
      },
    }),
  ],
  [
    "plan_created",
    (payload, notWritten) => ({
      case: "planCreated",
      value: {
        goal: required(payload, "goal", text),
        tasks: required(payload, "tasks", arrayItems(text)),
        routingMode: required(payload, "routing_mode", (value) => routingModeWord(value, notWritten)),
        routingRationale: required(payload, "routing_rationale", text),
        planningResponse: required(payload, "planning_response", text),
      },
    }),
  ],
  [
    "direct_answer",
    (payload) => ({
      case: "directAnswer",
      value: {
        response: required(payload, "response", text),
        routingRationale: required(payload, "routing_rationale", text),
      },
    }),
  ],
  [
    "clarification_needed",
    (payload) => {
      const question = required(payload, "question", text);
      const options = optional(payload, "options", arrayItems(text));
      return {
        case: "clarificationNeeded",
        value: {
          question,
          options: options === undefined ? undefined : { options },
          routingRationale: required(payload, "routing_rationale", text),
        },
      };
    },
  ],
  [
    "task_started",
    (payload) => ({
      case: "taskStarted",
      value: {
        taskId: required(payload, "task_id", usizeCount),
        description: required(payload, "description", text),
        orchestratorId: required(payload, "orchestrator_id", text),
      },
    }),
  ],
  [
    "task_completed",
    (payload, notWritten) => {
      const taskId = required(payload, "task_id", usizeCount);
      const durationMs = required(payload, "duration_ms", unsigned);
      const orchestratorId = required(payload, "orchestrator_id", text);
      const outcome = outcomeFields(payload, notWritten);
      return { case: "taskCompleted", value: { taskId, durationMs, orchestratorId, ...outcome } };
    },
  ],
  [
    "task_blocked",
    (payload) => ({
      case: "taskBlocked",
      value: {
        taskId: required(payload, "task_id", usizeCount),
        toolCallId: required(payload, "tool_call_id", text),
        decisionId: required(payload, "decision_id", text),
        toolName: required(payload, "tool_name", text),
        orchestratorId: required(payload, "orchestrator_id", text),
      },
    }),
  ],
  [
    "run_parked",
    (payload) => ({
      case: "runParked",
      value: {
        runId: required(payload, "run_id", text),
        decisionIds: required(payload, "decision_ids", arrayItems(text)),
        expiresAt: required(payload, "expires_at", text),
        iteration: required(payload, "iteration", usizeCount),
      },
    }),
  ],
  [
    "iteration_complete",
    (payload) => ({
      case: "iterationComplete",
      value: {
        iteration: required(payload, "iteration", usizeCount),
        willReplan: required(payload, "will_replan", flag),
        reasoning: required(payload, "reasoning", text),
        gaps: required(payload, "gaps", arrayItems(text)),
        timings: required(payload, "timings", iterationTimings),
      },
    }),
  ],
  [
    "replan_started",
    (payload) => ({
      case: "replanStarted",
      value: { iteration: required(payload, "iteration", usizeCount), trigger: required(payload, "trigger", text) },
    }),
  ],
  [
    "synthesizing",
    (payload) => ({ case: "synthesizing", value: { iteration: required(payload, "iteration", usizeCount) } }),
  ],
]);

/**
 * The fields a tool's or a task's outcome fills, flattened onto its event
 * and tagged by `outcome`. A success gives its result, and its format only
 * when it is not text, as the HTTP stream leaves text out. A failure gives
 * its error.
 */
function outcomeFields(
  fields: JsonFields,
  notWritten: KindNotWritten,
): { outcome: string; result?: string; format?: string; error?: string } {
  switch (required(fields, "outcome", text)) {
    case "success": {
      const result = required(fields, "result", text);
      switch (orDefault(fields, "format", text, "text")) {
        case "text":
          return { outcome: "success", result };
        case "json":
          return { outcome: "success", result, format: "json" };
        default:
          return unknownValue(notWritten, { outcome: "success", result });
      }
    }
    case "failure":
      return { outcome: "failure", error: required(fields, "error", text) };
    default:
      return unknownValue(notWritten, { outcome: "" });
  }
}

function mcpServerStatus(value: Json) {
  const server = objectFields(value);
  return {
    serverName: required(server, "server_name", text),
    transport: required(server, "transport", text),
    status: required(server, "status", text),
    toolsCount: required(server, "tools_count", usizeCount),
    reason: optional(server, "reason", text),
  };
}

/** An MCP progress token, a number or text, as its JSON shows it. */
function progressTokenMessage(value: Json) {
  if (typeof value === "string") {
    return { value: { case: "text" as const, value } };
  }
  const number = wholeNumberInRange(value, I64_MIN, I64_MAX);
  if (number === undefined) {
    return notAnEvent();
  }
  return { value: { case: "number" as const, value: number } };
}

function workerPhase(value: Json, notWritten: KindNotWritten): WorkerPhase_Phase {
  switch (text(value)) {
    case "planning":
      return WorkerPhase_Phase.PLANNING;
    case "executing":
      return WorkerPhase_Phase.EXECUTING;
    case "analyzing":
      return WorkerPhase_Phase.ANALYZING;
    default:
      return unknownValue(notWritten, WorkerPhase_Phase.UNSPECIFIED);
  }
}

function routingModeWord(value: Json, notWritten: KindNotWritten): string {
  const word = text(value);
  switch (word) {
    case "direct_answer":
    case "routed":
    case "orchestrated":
      return word;
    default:
      return unknownValue(notWritten, "");
  }
}

function iterationTimings(value: Json) {
  const timings = objectFields(value);
  return {
    planningMs: orDefault(timings, "planning_ms", unsigned, 0n),
    executionMs: orDefault(timings, "execution_ms", unsigned, 0n),
    taskComputeMs: orDefault(timings, "task_compute_ms", unsigned, 0n),
    toolMs: orDefault(timings, "tool_ms", unsigned, 0n),
  };
}

function approvalOrigin(value: Json, notWritten: KindNotWritten) {
  const origin = objectFields(value);
  switch (required(origin, "kind", text)) {
    case "config_gate":
      return {
        kind: {
          case: "configGate" as const,
          value: {
            matchedPattern: required(origin, "matched_pattern", text),
            agentName: orDefault(origin, "agent_name", text, ""),
          },
        },
      };
    case "agent_requested":
      return {
        kind: {
          case: "agentRequested" as const,
          value: { reason: required(origin, "reason", text), agentName: orDefault(origin, "agent_name", text, "") },
        },
      };
    default:
      return unknownValue(notWritten, {});
  }
}

function approvalScope(value: Json, notWritten: KindNotWritten) {
  const scope = objectFields(value);
  switch (required(scope, "kind", text)) {
    case "single":
      return { kind: { case: "single" as const, value: { sessionId: optional(scope, "session_id", text) } } };
    case "worker":
      return {
        kind: {
          case: "worker" as const,
          value: {
            runId: required(scope, "run_id", text),
            taskId: required(scope, "task_id", usizeCount),
            worker: optional(scope, "worker", text),
            sessionId: optional(scope, "session_id", text),
          },
        },
      };
    case "coordinator":
      return { kind: { case: "coordinator" as const, value: { runId: required(scope, "run_id", text) } } };
    default:
      return unknownValue(notWritten, {});
  }
}

function approvalOutcome(value: Json, notWritten: KindNotWritten) {
  const outcome = objectFields(value);
  switch (required(outcome, "kind", text)) {
    case "approved":
      return { kind: { case: "approved" as const, value: {} } };
    case "denied":
      return { kind: { case: "denied" as const, value: { reason: optional(outcome, "reason", text) } } };
    case "timed_out":
      return { kind: { case: "timedOut" as const, value: { waitedMs: required(outcome, "waited_ms", unsigned) } } };
    case "cancelled":
      return {
        kind: {
          case: "cancelled" as const,
          value: { reason: required(outcome, "reason", (reason) => cancelReason(reason, notWritten)) },
        },
      };
    case "errored":
      return { kind: { case: "errored" as const, value: { message: required(outcome, "message", text) } } };
    default:
      return unknownValue(notWritten, {});
  }
}

function cancelReason(value: Json, notWritten: KindNotWritten): ApprovalCancelled_Reason {
  switch (text(value)) {
    case "client_disconnected":
      return ApprovalCancelled_Reason.CLIENT_DISCONNECTED;
    case "shutdown":
      return ApprovalCancelled_Reason.SHUTDOWN;
    case "sender_dropped":
      return ApprovalCancelled_Reason.SENDER_DROPPED;
    default:
      return unknownValue(notWritten, ApprovalCancelled_Reason.UNSPECIFIED);
  }
}

// ---------------------------------------------------------------------------
// event_message/lifecycle_kind.rs
// ---------------------------------------------------------------------------

type LifecycleKindWriter = (event: JsonFields, notWritten: KindNotWritten) => LifecycleKind;

/**
 * The contract's message of each lifecycle event, by its wire type name.
 *
 * An `accepted` carries the run's prompt and its author, the history its
 * start gave, as `historyObject` writes each message, the run's
 * instructions, its own MCP servers without their headers, the client tools
 * its start offered, the webhooks its start named, and where its history
 * comes from (`writtenHistorySource`). A history message, or a client tool's
 * parameters, that is not a JSON object cannot be held, and the kind goes out
 * as unknown. The idempotency key an `accepted` keeps is never written.
 */
const LIFECYCLE_KINDS = new Map<string, LifecycleKindWriter>([
  [
    "accepted",
    (event, notWritten) => {
      const accepted = {
        agent: required(event, "agent", text),
        liveness: required(event, "liveness", (value) => liveness(value, notWritten)),
        lane: optional(event, "lane", chatLane),
        metadata: orDefault(event, "metadata", textMap, {}),
        prompt: orDefault(event, "prompt", text, ""),
        promptAuthor: optional(event, "prompt_author", messageAuthor),
        history: orDefault(event, "history", arrayItems((message) => historyObject(message, notWritten)), []),
        instructions: optional(event, "instructions", runInstructions),
        mcpServers: orDefault(event, "mcp_servers", arrayItems(mcpServerOfRun), []),
        clientTools: orDefault(event, "client_tools", arrayItems((tool) => clientTool(tool, notWritten)), []),
        webhooks: orDefault(event, "webhooks", arrayItems(webhook), []),
        historySource: orDefault(
          event,
          "history_source",
          (value) => writtenHistorySource(value, notWritten),
          HistorySource.UNSPECIFIED,
        ),
      };
      optional(event, "idempotency_key", idempotencyKey);
      return { case: "accepted", value: accepted };
    },
  ],
  ["queued", () => ({ case: "queued", value: {} })],
  [
    "started",
    (event, notWritten) => ({
      case: "started",
      value: {
        agent: required(event, "agent", text),
        prompt: required(event, "prompt", text),
        timeoutMs: optional(event, "timeout_ms", unsigned),
        liveness: optional(event, "liveness", (value) => liveness(value, notWritten)) ?? {
          policy: LivenessPolicy.CANCEL,
          graceMs: 0n,
        },
      },
    }),
  ],
  [
    "observer_attached",
    (event, notWritten) => {
      const attached = required(event, "observer", (value) => observer(value, notWritten));
      optional(event, "claim_token_hash", claimTokenHash);
      return { case: "observerAttached", value: { observer: attached } };
    },
  ],
  [
    "observer_detached",
    (event, notWritten) => ({
      case: "observerDetached",
      value: {
        observer: required(event, "observer", (value) => observer(value, notWritten)),
        because: required(event, "because", (value) => detachCause(value, notWritten)),
      },
    }),
  ],
  ["claims_exhausted", () => ({ case: "claimsExhausted", value: {} })],
  ["observers_reset", () => ({ case: "observersReset", value: {} })],
  [
    "liveness_decided",
    (event, notWritten) => ({
      case: "livenessDecided",
      value: { policy: required(event, "policy", (value) => livenessPolicy(value, notWritten)) },
    }),
  ],
  [
    "stop_requested",
    (event, notWritten) => {
      const cause = causeFields(event, notWritten);
      return {
        case: "stopRequested",
        value: { cause: cause.word, reason: optional(event, "reason", text), deadlineAfterMs: cause.deadlineAfterMs },
      };
    },
  ],
  [
    "parked",
    (event) => ({
      case: "parked",
      value: {
        checkpoint: required(event, "checkpoint", nonBlankText),
        decisionIds: orDefault(event, "decision_ids", arrayItems(text), []),
        usage: usage(event),
      },
    }),
  ],
  ["finished", (event) => ({ case: "finished", value: { usage: usage(event) } })],
  [
    "cancelled",
    (event, notWritten) => {
      const cause = causeFields(event, notWritten);
      return {
        case: "cancelled",
        value: {
          cause: cause.word,
          reason: optional(event, "reason", text),
          usage: usage(event),
          deadlineAfterMs: cause.deadlineAfterMs,
        },
      };
    },
  ],
  [
    "failed",
    (event) => ({ case: "failed", value: { error: required(event, "error", text), usage: usage(event) } }),
  ],
]);

/**
 * A history message as the journal keeps it: `{"author", "message"}` for one
 * that names its author, and the message's JSON alone otherwise. A model
 * client's message always has a `role` key, so an object with `message` and
 * no `role` is an authored message, holding those two keys and no other.
 */
function historyObject(value: Json, notWritten: KindNotWritten): JsonObject {
  if (isObject(value) && Object.hasOwn(value, "message") && !Object.hasOwn(value, "role")) {
    if (Object.keys(value).some((key) => key !== "author" && key !== "message")) {
      return notAnEvent();
    }
    const author = required(value, "author", messageAuthor);
    const message = required(value, "message", (json) => json);
    return { author, message: structValue(message) };
  }
  return jsonObject(value, notWritten);
}

/**
 * Where a run's history comes from, as an `accepted` writes it: unset for a
 * history the start supplied, as the HTTP events routes leave the field out,
 * and `SESSION` for one the session's journal holds.
 */
function writtenHistorySource(value: Json, notWritten: KindNotWritten): HistorySource {
  switch (text(value)) {
    case "supplied":
      return HistorySource.UNSPECIFIED;
    case "session":
      return HistorySource.SESSION;
    default:
      return unknownValue(notWritten, HistorySource.UNSPECIFIED);
  }
}

/** A URL a start asked AURA to post its run's events to, and the known event types to post there, in byte order. */
function webhook(value: Json) {
  const hook = objectFields(value);
  const url = required(hook, "url", text);
  const names = required(hook, "events", arrayItems(eventTypeName));
  return { url, events: [...new Set(names)].sort() };
}

/** An MCP server a start connected for its run, as the run's `accepted` records it, which holds no headers. */
function mcpServerOfRun(value: Json) {
  const server = objectFields(value);
  return {
    name: required(server, "name", mcpServerName),
    url: required(server, "url", text),
    tools: orDefault(server, "tools", arrayItems(text), []),
  };
}

/** A tool a start's client offered its run, as the run's `accepted` records it. */
function clientTool(value: Json, notWritten: KindNotWritten) {
  const tool = objectFields(value);
  return {
    name: required(tool, "name", text),
    description: required(tool, "description", text),
    parameters: required(tool, "parameters", (parameters) => jsonObject(parameters, notWritten)),
  };
}

/** The fields a stop's cause fills, flattened onto its event and tagged by `cause`: its word, and how long a deadline let the run take. */
function causeFields(
  fields: JsonFields,
  notWritten: KindNotWritten,
): { word: string; deadlineAfterMs: bigint | undefined } {
  const word = required(fields, "cause", text);
  switch (word) {
    case "deadline":
      return { word, deadlineAfterMs: required(fields, "after_ms", unsigned) };
    case "external":
    case "unclaimed":
    case "shutdown":
      return { word, deadlineAfterMs: undefined };
    default:
      return unknownValue(notWritten, { word: "", deadlineAfterMs: undefined });
  }
}

function liveness(value: Json, notWritten: KindNotWritten) {
  const fields = objectFields(value);
  return {
    policy: required(fields, "policy", (policy) => livenessPolicy(policy, notWritten)),
    graceMs: required(fields, "grace_ms", unsigned),
  };
}

function chatLane(value: Json) {
  const lane = objectFields(value);
  return {
    chat: required(lane, "chat", sessionIdText),
    number: required(lane, "number", (number) => {
      const whole = wholeNumberInRange(number, 0n, 255n);
      return whole === undefined ? notAnEvent() : Number(whole);
    }),
  };
}

function observer(value: Json, notWritten: KindNotWritten) {
  const fields = objectFields(value);
  return {
    id: required(fields, "id", nonBlankText),
    kind: required(fields, "kind", (kind) => observerKind(kind, notWritten)),
    presence: required(fields, "presence", flag),
  };
}

function observerKind(value: Json, notWritten: KindNotWritten): Observer_Kind {
  switch (text(value)) {
    case "collecting":
      return Observer_Kind.COLLECTING;
    case "claiming":
      return Observer_Kind.CLAIMING;
    default:
      return unknownValue(notWritten, Observer_Kind.UNSPECIFIED);
  }
}

function detachCause(value: Json, notWritten: KindNotWritten): ObserverDetached_Cause {
  switch (text(value)) {
    case "released":
      return ObserverDetached_Cause.RELEASED;
    case "expired":
      return ObserverDetached_Cause.EXPIRED;
    case "displaced":
      return ObserverDetached_Cause.DISPLACED;
    default:
      return unknownValue(notWritten, ObserverDetached_Cause.UNSPECIFIED);
  }
}

// ---------------------------------------------------------------------------
// The JSON, as serde reads aura_events' types from it
// ---------------------------------------------------------------------------

type Json = null | boolean | number | bigint | string | Json[] | JsonFields;
type JsonFields = { readonly [key: string]: Json };

const U32_MAX = 0xffff_ffffn;
const U64_MAX = (1n << 64n) - 1n;
const I64_MIN = -(1n << 63n);
const I64_MAX = (1n << 63n) - 1n;

/**
 * Parses JSON, reading a whole number past what a `number` holds exactly as
 * a `bigint` where the runtime gives the number's text to the reviver.
 */
function parseJson(body: string): Json {
  return JSON.parse(body, (_key, value: unknown, context?: { source?: string }) =>
    typeof value === "number" &&
    !Number.isSafeInteger(value) &&
    context?.source !== undefined &&
    /^-?\d+$/.test(context.source)
      ? BigInt(context.source)
      : value,
  ) as Json;
}

function notAnEvent(): never {
  throw new EventJsonRefusal("notAnEvent");
}

/** A value this client reads as unknown: notes it and stands the given value in its place. */
function unknownValue<T>(notWritten: KindNotWritten, placeholder: T): T {
  notWritten.unreadable = true;
  return placeholder;
}

function isObject(value: Json | undefined): value is JsonFields {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function objectFields(value: Json): JsonFields {
  return isObject(value) ? value : notAnEvent();
}

function fieldValue(fields: JsonFields, key: string): Json | undefined {
  return Object.hasOwn(fields, key) ? fields[key] : undefined;
}

/** A field the type requires. */
function required<T>(fields: JsonFields, key: string, read: (value: Json) => T): T {
  const value = fieldValue(fields, key);
  return value === undefined ? notAnEvent() : read(value);
}

/** An `Option` field: missing or `null` is none. */
function optional<T>(fields: JsonFields, key: string, read: (value: Json) => T): T | undefined {
  const value = fieldValue(fields, key);
  return value === undefined || value === null ? undefined : read(value);
}

/** A `#[serde(default)]` field: missing is the given default, and `null` is not. */
function orDefault<T>(fields: JsonFields, key: string, read: (value: Json) => T, fallback: T): T {
  const value = fieldValue(fields, key);
  return value === undefined ? fallback : read(value);
}

function arrayItems<T>(read: (value: Json) => T): (value: Json) => T[] {
  return (value) => (Array.isArray(value) ? value.map(read) : notAnEvent());
}

function text(value: Json): string {
  return typeof value === "string" ? value : notAnEvent();
}

function flag(value: Json): boolean {
  return typeof value === "boolean" ? value : notAnEvent();
}

function float(value: Json): number {
  if (typeof value === "bigint") {
    return Number(value);
  }
  return typeof value === "number" ? value : notAnEvent();
}

/** A whole number in the given range, or none. */
function wholeNumberInRange(value: Json | undefined, least: bigint, most: bigint): bigint | undefined {
  const whole =
    typeof value === "bigint" ? value : typeof value === "number" && Number.isSafeInteger(value) ? BigInt(value) : undefined;
  return whole !== undefined && whole >= least && whole <= most ? whole : undefined;
}

function unsigned(value: Json): bigint {
  return wholeNumberInRange(value, 0n, U64_MAX) ?? notAnEvent();
}

/** A `usize` count as the contract's 32-bit field holds it. */
function usizeCount(value: Json): number {
  return count(unsigned(value));
}

function textMap(value: Json): Record<string, string> {
  return Object.fromEntries(Object.entries(objectFields(value)).map(([key, entry]) => [key, text(entry)]));
}

/** A JSON value as a `Struct` holds it, its whole numbers as doubles. */
function structValue(value: Json): JsonValue {
  if (typeof value === "bigint") {
    return Number(value);
  }
  if (Array.isArray(value)) {
    return value.map(structValue);
  }
  if (isObject(value)) {
    return Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, structValue(entry)]));
  }
  return value;
}

/** A JSON value's text, a `bigint` written as its digits. */
function jsonText(value: Json): string {
  if (typeof value === "bigint") {
    return value.toString();
  }
  if (Array.isArray(value)) {
    return `[${value.map(jsonText).join(",")}]`;
  }
  if (isObject(value)) {
    return `{${Object.entries(value)
      .map(([key, entry]) => `${JSON.stringify(key)}:${jsonText(entry)}`)
      .join(",")}}`;
  }
  return JSON.stringify(value);
}

function nonBlankText(value: Json): string {
  const written = text(value);
  return written.trim() === "" ? notAnEvent() : written;
}

/** `SessionId`: not blank, at most 255 characters. */
function sessionIdText(value: Json): string {
  const id = nonBlankText(value);
  return [...id].length > 255 ? notAnEvent() : id;
}

/** A UUID in any form the `uuid` crate reads, not nil, as its lower case hyphenated form. */
function uuidText(value: Json): string {
  const written = text(value);
  const hyphenated = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
  let digits: string | undefined;
  if (/^[0-9a-f]{32}$/i.test(written)) {
    digits = written;
  } else if (hyphenated.test(written)) {
    digits = written.replaceAll("-", "");
  } else if (written.startsWith("{") && written.endsWith("}") && hyphenated.test(written.slice(1, -1))) {
    digits = written.slice(1, -1).replaceAll("-", "");
  } else if (written.startsWith("urn:uuid:") && hyphenated.test(written.slice(9))) {
    digits = written.slice(9).replaceAll("-", "");
  }
  if (digits === undefined || /^0{32}$/.test(digits)) {
    return notAnEvent();
  }
  const lower = digits.toLowerCase();
  return [lower.slice(0, 8), lower.slice(8, 12), lower.slice(12, 16), lower.slice(16, 20), lower.slice(20)].join("-");
}

/** `SequenceNumber`: a whole number from 1. */
function sequenceNumber(value: Json): bigint {
  const seq = unsigned(value);
  return seq === 0n ? notAnEvent() : seq;
}

/** `McpServerName`: 1 to 64 letters, digits, `_` and `-`. */
function mcpServerName(value: Json): string {
  const name = text(value);
  return /^[A-Za-z0-9_-]{1,64}$/.test(name) ? name : notAnEvent();
}

/** `MessageAuthor`: not blank, at most 64 characters, no control character or line break. */
function messageAuthor(value: Json): string {
  const author = nonBlankText(value);
  return [...author].length > 64 || /[\p{Cc}\u2028\u2029]/u.test(author) ? notAnEvent() : author;
}

/** `RunInstructions`: not blank, at most 32 KiB. */
function runInstructions(value: Json): string {
  const instructions = nonBlankText(value);
  return new TextEncoder().encode(instructions).length > 32 * 1024 ? notAnEvent() : instructions;
}

/** `IdempotencyKey`: 1 to 255 visible ASCII characters. */
function idempotencyKey(value: Json): string {
  const key = text(value);
  return /^[\x21-\x7e]{1,255}$/.test(key) ? key : notAnEvent();
}

/** `ClaimTokenHash`: 64 hex digits. */
function claimTokenHash(value: Json): string {
  const hash = text(value);
  return /^[0-9a-f]{64}$/i.test(hash) ? hash : notAnEvent();
}

/** `EventType`: the type name of an agent or lifecycle event this client knows. */
function eventTypeName(value: Json): string {
  const name = text(value);
  return AGENT_KINDS.has(name) || LIFECYCLE_KINDS.has(name) ? name : notAnEvent();
}

/** `EmittingAgent`, as the contract's agent event names it. */
function emittingAgent(value: Json) {
  const agent = objectFields(value);
  return {
    agentId: orDefault(agent, "agent_id", text, ""),
    agentName: optional(agent, "agent_name", text),
    parentAgentId: optional(agent, "parent_agent_id", text),
  };
}
