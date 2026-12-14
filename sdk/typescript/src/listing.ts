// Listing runs: by their labels, to find a program's runs again after it
// restarts (B24), and by agent (B26).

import { ConnectError } from "@connectrpc/connect";
import { create } from "@bufbuild/protobuf";
import { ListRunsRequestSchema } from "./gen/aura/runtime/v1/runtime_pb.js";
import { ListRunsError, RunListingError, TransportError } from "./errors.js";
import type { AgentName } from "./ids.js";
import type { Labels } from "./labels.js";
import { Run, type RunSummary, runSummaryFromProto } from "./run.js";
import { codeName, neverReachedAura, type Rpc, refusalWord, transportError } from "./transport.js";

/** Which runs `Aura.runs` lists: every run AURA holds, or one agent's (B26). */
export class RunListing {
  #agent: AgentName | undefined;

  /** Lists only this agent's runs, by its alias, or its name when it has none (B26.2). */
  agent(agent: AgentName): this {
    this.#agent = agent;
    return this;
  }

  get selectedAgent(): AgentName | undefined {
    return this.#agent;
  }
}

/** The fields of a `ListRuns` request a listing sets, besides its cursor. */
interface ListingFilter {
  readonly agent?: string;
  readonly metadata?: string[];
}

/**
 * Every page of a listing, one `ListRuns` and one more for each
 * `next_cursor`, its runs oldest first: by when they started, then by id
 * (B24.8, B26.4). A refusal goes through the given reading of it.
 */
async function listOldestFirst<E>(
  rpc: Rpc,
  filter: ListingFilter,
  refusal: (error: ConnectError) => E,
  unreadable: (error: TransportError) => E,
): Promise<Run[]> {
  const listed: { startedAt: bigint; summary: RunSummary }[] = [];
  let cursor: string | undefined;
  for (;;) {
    let page;
    try {
      page = await rpc.listRuns(create(ListRunsRequestSchema, { ...filter, cursor }));
    } catch (thrown) {
      throw refusal(ConnectError.from(thrown));
    }
    for (const run of page.runs) {
      try {
        listed.push({ startedAt: run.startedAtUnixMs, summary: runSummaryFromProto(run) });
      } catch (error) {
        throw unreadable(error as TransportError);
      }
    }
    if (page.nextCursor === undefined) {
      break;
    }
    cursor = page.nextCursor;
  }
  listed.sort((left, right) => {
    if (left.startedAt !== right.startedAt) {
      return left.startedAt < right.startedAt ? -1 : 1;
    }
    const leftId = left.summary.id.text;
    const rightId = right.summary.id.text;
    return leftId < rightId ? -1 : leftId > rightId ? 1 : 0;
  });
  return listed.map(({ summary }) => new Run(summary, rpc));
}

/**
 * Every run whose labels hold every pair given (B24.4 to B24.9). Runs still
 * going are listed too, and so are those the program has already answered,
 * which it leaves out by its own record.
 */
export async function runsWithLabels(rpc: Rpc, labels: Labels): Promise<Run[]> {
  const metadata = labels.headerValue();
  if (metadata === undefined) {
    throw ListRunsError.noLabels();
  }
  return listOldestFirst(
    rpc,
    { metadata: [metadata] },
    (error) =>
      neverReachedAura(error)
        ? ListRunsError.transport(transportError(error))
        : ListRunsError.refused(codeName(error.code)),
    ListRunsError.transport,
  );
}

/** The runs the listing selects (B26). */
export async function runs(rpc: Rpc, listing: RunListing): Promise<Run[]> {
  const agent = listing.selectedAgent;
  return listOldestFirst(
    rpc,
    agent === undefined ? {} : { agent: agent.text },
    (error) => {
      if (neverReachedAura(error)) {
        return RunListingError.transport(transportError(error));
      }
      if (refusalWord(error) === "agent_not_found") {
        return RunListingError.unknownAgent();
      }
      return RunListingError.refused(codeName(error.code));
    },
    RunListingError.transport,
  );
}
