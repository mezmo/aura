// A run as AURA summarises it (B17), and what a start hands back (B7.5).

import { create } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import {
  AllowCallSchema,
  type AnswerApprovalRequest,
  AnswerApprovalRequestSchema,
  CancelOutcome as CancelOutcomeMessage,
  type CancelRunResponse,
  DenyCallSchema,
  type Run as RunMessage,
  RunStatus as RunStatusMessage,
} from "./gen/aura/runtime/v1/runtime_pb.js";
import { ApprovalAnswerError, LabelsError, TextError, TransportError } from "./errors.js";
import { type Usage, usageFromProto } from "./events.js";
import { AgentName, type DecisionId, isBlank, RunId, SessionId } from "./ids.js";
import { LabelKey, Labels, LabelValue } from "./labels.js";
import { codeName, neverReachedAura, type Rpc, transportError } from "./transport.js";

/** A run's status, by its wire name. */
export type RunStatus =
  | "queued"
  | "preparing"
  | "running"
  | "stopping"
  | "finished"
  | "cancelled"
  | "failed"
  | "parked";

const STATUS_NAMES: Partial<Record<RunStatusMessage, RunStatus>> = {
  [RunStatusMessage.QUEUED]: "queued",
  [RunStatusMessage.PREPARING]: "preparing",
  [RunStatusMessage.RUNNING]: "running",
  [RunStatusMessage.STOPPING]: "stopping",
  [RunStatusMessage.FINISHED]: "finished",
  [RunStatusMessage.CANCELLED]: "cancelled",
  [RunStatusMessage.FAILED]: "failed",
  [RunStatusMessage.PARKED]: "parked",
};

export function isEnded(status: RunStatus): boolean {
  return status === "finished" || status === "cancelled" || status === "failed" || status === "parked";
}

/** What AURA says of a run. */
export interface RunSummary {
  readonly id: RunId;
  readonly session: SessionId;
  readonly agent: AgentName;
  readonly status: RunStatus;
  readonly labels: Labels;
  readonly usage: Usage;
  /** When the run started. */
  readonly startedAt: Date;
}

/** The latest time a `Date` holds, in milliseconds either side of 1970. */
const LATEST_DATE_MS = 8_640_000_000_000_000;

/** A run's start time from its milliseconds since 1970, or none when a `Date` cannot hold it. */
function timeFromUnixMillis(millis: bigint): Date | undefined {
  const asNumber = Number(millis);
  return Math.abs(asNumber) > LATEST_DATE_MS ? undefined : new Date(asNumber);
}

function unexpected<T>(read: () => T, diagnostic: string): T {
  try {
    return read();
  } catch {
    throw TransportError.unexpectedResponse(diagnostic);
  }
}

/**
 * Reads a run summary. One that does not hold what the contract says it
 * holds is an unexpected response, not a guess (B17.1).
 */
export function runSummaryFromProto(run: RunMessage): RunSummary {
  const status = STATUS_NAMES[run.status];
  if (status === undefined) {
    throw TransportError.unexpectedResponse("a run summary's status is not a run status");
  }
  return {
    id: unexpected(() => RunId.parse(run.runId), "a run summary's run id is not a run id"),
    session: unexpected(() => SessionId.parse(run.sessionId), "a run summary's session id is not a session id"),
    agent: unexpected(() => AgentName.parse(run.agent), "a run summary's agent is not an agent name"),
    status,
    labels: labelsFromMetadata(run.metadata),
    usage: usageFromProto(run.usage),
    startedAt: unexpected(() => {
      const startedAt = timeFromUnixMillis(run.startedAtUnixMs);
      if (startedAt === undefined) {
        throw new RangeError("past a Date");
      }
      return startedAt;
    }, "a run summary's start time is not a time"),
  };
}

/** A run's labels, read from its `metadata` by the rules of B5 (B17.2), by key. */
export function labelsFromMetadata(metadata: { [key: string]: string }): Labels {
  const labels = new Labels();
  const keys = Object.keys(metadata).sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));
  for (const key of keys) {
    const labelKey = unexpected(() => LabelKey.parse(key), "a run summary's label key is not a label key");
    const labelValue = unexpected(
      () => LabelValue.parse(metadata[key] ?? ""),
      "a run summary's label value is not a label value",
    );
    try {
      labels.insert(labelKey, labelValue);
    } catch (error) {
      throw TransportError.unexpectedResponse(
        error instanceof LabelsError && error.case === "TooMany"
          ? "a run summary holds more labels than a run takes"
          : "a run summary's labels give a key twice",
      );
    }
  }
  return labels;
}

/** A run the program holds. */
export class Run {
  readonly #rpc: Rpc;

  /** @internal */
  constructor(
    readonly summary: RunSummary,
    rpc: Rpc,
  ) {
    this.#rpc = rpc;
  }

  get id(): RunId {
    return this.summary.id;
  }

  /** Answers an approval this run waits on, as `Aura.answerApproval` does (B33.2). */
  answerApproval(decision: DecisionId, answer: ApprovalAnswer): Promise<void> {
    return answerApproval(this.#rpc, this.id, decision, answer);
  }
}

/** Why a call waiting on an approval is denied, in words the model reads with the denial: not blank (B33.3). */
export class DenialReason {
  private constructor(readonly text: string) {}

  static parse(text: string): DenialReason {
    if (isBlank(text)) {
      throw new TextError("DenialReason");
    }
    return new DenialReason(text);
  }

  toString(): string {
    return this.text;
  }
}

/** A person's answer to an approval a run waits on: run the call, or do not. */
export type ApprovalAnswer =
  | { readonly kind: "allow" }
  | { readonly kind: "deny"; readonly reason: DenialReason | undefined };

export const ApprovalAnswer = {
  allow(): ApprovalAnswer {
    return { kind: "allow" };
  },
  deny(reason?: DenialReason): ApprovalAnswer {
    return { kind: "deny", reason };
  },
};

/** The request that answers the given approval of the given run (B33.2). */
function answerApprovalRequest(run: RunId, decision: DecisionId, answer: ApprovalAnswer): AnswerApprovalRequest {
  return create(AnswerApprovalRequestSchema, {
    runId: run.text,
    decisionId: decision.text,
    answer:
      answer.kind === "allow"
        ? { case: "allow", value: create(AllowCallSchema) }
        : { case: "deny", value: create(DenyCallSchema, { reason: answer.reason?.text }) },
  });
}

/**
 * @internal Answers an approval the given run waits on (B33.2). An allowed
 * call runs. A denied one does not: the model reads the denial, with its
 * reason, as the call's error, and the run goes on.
 */
export async function answerApproval(
  rpc: Rpc,
  run: RunId,
  decision: DecisionId,
  answer: ApprovalAnswer,
): Promise<void> {
  try {
    await rpc.answerApproval(answerApprovalRequest(run, decision, answer));
  } catch (thrown) {
    throw approvalAnswerRefusal(ConnectError.from(thrown));
  }
}

/** An answer AURA refused, by its code, keeping none of AURA's words (B33.4, B19.4). */
function approvalAnswerRefusal(error: ConnectError): ApprovalAnswerError {
  if (neverReachedAura(error)) {
    return ApprovalAnswerError.transport(transportError(error));
  }
  switch (error.code) {
    case Code.NotFound:
      return ApprovalAnswerError.notFound();
    case Code.InvalidArgument:
      return ApprovalAnswerError.invalidRequest();
    case Code.Unavailable:
      return ApprovalAnswerError.unavailable();
    default:
      return ApprovalAnswerError.internal(codeName(error.code));
  }
}

/** What a start did (B7.5, B28.4). */
export type StartOutcome =
  | { readonly kind: "started"; readonly run: Run }
  | { readonly kind: "foundByKey"; readonly run: Run };

/** Why a program cancels a run, in words for people: not blank (B4.5, B15.1). */
export class CancelReason {
  private constructor(readonly text: string) {}

  static parse(text: string): CancelReason {
    if (isBlank(text)) {
      throw new TextError("CancelReason");
    }
    return new CancelReason(text);
  }

  toString(): string {
    return this.text;
  }
}

/** What a cancel did (B15.2). */
export type CancelOutcome =
  /** The cancel stopped the run, with a summary that is stopping or already ended. */
  | { readonly kind: "stopping"; readonly summary: RunSummary }
  /** The run had ended before the cancel. */
  | { readonly kind: "alreadyEnded"; readonly summary: RunSummary };

/**
 * What the cancel did, read from the response's `outcome`, never the run's
 * status (B15.2). A stop's summary is stopping or ended, since the run may
 * end between the stop and the read (B15.3). Any other pair, and an
 * `outcome` of zero, is an unexpected response (B15.4).
 */
export function cancelOutcomeFromProto(response: CancelRunResponse): CancelOutcome {
  if (response.run === undefined) {
    throw TransportError.unexpectedResponse("a cancel's answer holds no run");
  }
  const summary = runSummaryFromProto(response.run);
  const status = summary.status;
  if (response.outcome === CancelOutcomeMessage.STOPPING && (status === "stopping" || isEnded(status))) {
    return { kind: "stopping", summary };
  }
  if (response.outcome === CancelOutcomeMessage.ALREADY_ENDED && isEnded(status)) {
    return { kind: "alreadyEnded", summary };
  }
  throw TransportError.unexpectedResponse("a cancel's answer gives an outcome that does not fit the run's status");
}
