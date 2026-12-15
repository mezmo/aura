// The newest run of each group after a restart (B39): a program's runs found
// by their labels, grouped by the values of some label keys.

import { ConnectError } from "@connectrpc/connect";
import { ListingRetryPolicyError, NewestRunsError, RunGroupsError, type TransportError } from "./errors.js";
import type { Clock } from "./clock.js";
import { type LabelKey, Labels, type LabelValue } from "./labels.js";
import { summariesOldestFirst } from "./listing.js";
import { Run, type RunSummary } from "./run.js";
import { codeName, neverReachedAura, type Rpc } from "./transport.js";
import { Tries, type TriesTimes } from "./tries.js";

let triesOfListingPolicy: (policy: ListingRetryPolicy) => Tries;
let partsOfGroups: (groups: RunGroups) => GroupsParts;

/** What a `RunGroups` holds. */
interface GroupsParts {
  /** The program's labels as `x-aura-metadata` carries them. */
  readonly labelsHeader: string;
  readonly groupKeys: readonly LabelKey[];
  readonly startedSince: Date | undefined;
  readonly retryPolicy: ListingRetryPolicy;
}

/**
 * The tries of a listing of runs: the deadline each try is given, the first
 * and the longest wait between tries, and the window, counted from when the
 * first try began, that the tries begin in.
 */
export class ListingRetryPolicy {
  readonly #tries: Tries;

  static {
    triesOfListingPolicy = (policy) => policy.#tries;
  }

  private constructor(tries: Tries) {
    this.#tries = tries;
  }

  /**
   * A policy of the given times, refused as a start's policy is (B39.10,
   * B37.6). A time that is negative or not a number throws a `RangeError`.
   */
  static of(times: TriesTimes): ListingRetryPolicy {
    const tries = Tries.of(times);
    if (typeof tries === "string") {
      throw new ListingRetryPolicyError(tries);
    }
    return new ListingRetryPolicy(tries);
  }

  /** A start's default (B39.9, B37.5). */
  static default(): ListingRetryPolicy {
    return new ListingRetryPolicy(Tries.DEFAULT);
  }

  get times(): TriesTimes {
    return this.#tries.times;
  }
}

/**
 * Which runs `Aura.newestRunOfEachGroup` lists, how it groups them, and how
 * it tries the listing.
 */
export class RunGroups {
  /** The program's labels as `x-aura-metadata` carries them. */
  readonly #labelsHeader: string;
  readonly #groupKeys: readonly LabelKey[];
  #startedSince: Date | undefined;
  #retryPolicy = ListingRetryPolicy.default();

  static {
    partsOfGroups = (groups) => ({
      labelsHeader: groups.#labelsHeader,
      groupKeys: groups.#groupKeys,
      startedSince: groups.#startedSince,
      retryPolicy: groups.#retryPolicy,
    });
  }

  private constructor(labelsHeader: string, groupKeys: readonly LabelKey[]) {
    this.#labelsHeader = labelsHeader;
    this.#groupKeys = groupKeys;
  }

  /**
   * The runs that carry every one of the given labels, grouped by their
   * values of the given keys, each group of every run that holds the same
   * value for each key. No labels, no group key, and a group key given twice
   * are refused (B39.1).
   */
  static of(labels: Labels, groupKeys: Iterable<LabelKey>): RunGroups {
    const labelsHeader = labels.headerValue();
    if (labelsHeader === undefined) {
      throw RunGroupsError.noLabels();
    }
    const distinctKeys: LabelKey[] = [];
    for (const key of groupKeys) {
      if (distinctKeys.some((known) => known.text === key.text)) {
        throw RunGroupsError.duplicateGroupKey(key.text);
      }
      distinctKeys.push(key);
    }
    if (distinctKeys.length === 0) {
      throw RunGroupsError.noGroupKeys();
    }
    return new RunGroups(labelsHeader, distinctKeys);
  }

  /** Only the groups whose first run started at or after the given time (B39.7). */
  startedSince(time: Date): this {
    this.#startedSince = time;
    return this;
  }

  /** Tries the listing as the given policy says, in place of the default (B39.8). */
  retryPolicy(policy: ListingRetryPolicy): this {
    this.#retryPolicy = policy;
    return this;
  }
}

/**
 * The newest run of each group the given groups name, with how many runs
 * each group has, and the runs that are in no group (B39.2 to B39.11).
 *
 * The runs are listed as `Aura.runsWithLabels` lists them, and the whole
 * listing is tried again from its first page as the groups' policy says
 * while AURA does not answer. AURA's refusal ends it after that try, and a
 * listed run that does not read as a run summary ends it without another
 * try.
 */
export async function newestRunOfEachGroup(rpc: Rpc, clock: Clock, groups: RunGroups): Promise<NewestRuns> {
  const { labelsHeader, groupKeys, startedSince, retryPolicy } = partsOfGroups(groups);
  const outcome = await triesOfListingPolicy(retryPolicy).untilAnswered(clock, async (signal) => {
    try {
      return {
        listed: await summariesOldestFirst<ConnectError | NewestRunsError>(
          rpc,
          { metadata: [labelsHeader] },
          (error: ConnectError) => error,
          (error: TransportError) => NewestRunsError.transport(error),
          signal,
        ),
      };
    } catch (thrown) {
      if (thrown instanceof NewestRunsError) {
        return { failure: thrown };
      }
      const error = ConnectError.from(thrown);
      return neverReachedAura(error) ? undefined : { failure: NewestRunsError.refused(codeName(error.code)) };
    }
  });
  if (outcome.kind === "unanswered") {
    throw NewestRunsError.unanswered(outcome.tries);
  }
  if ("failure" in outcome.answer) {
    throw outcome.answer.failure;
  }
  const newest = newestOfEachGroup(outcome.answer.listed, groupKeys, startedSince);
  return {
    groups: newest.groups.map((group) => ({ group: group.group, round: group.round, run: new Run(group.newest, rpc) })),
    runsWithoutGroup: newest.runsWithoutGroup.map((summary) => new Run(summary, rpc)),
  };
}

/** What `Aura.newestRunOfEachGroup` found. */
export interface NewestRuns {
  /** The newest run of each group, in the order the groups' first runs started. */
  readonly groups: readonly NewestRunOfGroup[];
  /** The listed runs that lack a group key, oldest first. */
  readonly runsWithoutGroup: readonly Run[];
}

/** A group's newest run. */
export interface NewestRunOfGroup {
  /** The group keys and the group's value of each, in the order of the keys. */
  readonly group: Labels;
  /** How many of the group's runs AURA holds, counted from 1. */
  readonly round: number;
  readonly run: Run;
}

interface NewestSummaryOfGroup {
  readonly group: Labels;
  readonly firstStartedAt: Date;
  round: number;
  newest: RunSummary;
}

/**
 * Groups the listed runs, given oldest first, by their values of the group
 * keys, keeps the newest run of each and counts its runs, and leaves out a
 * group whose first run started before the given time, and a run in no
 * group that did (B39.2 to B39.7).
 *
 * A group is dropped whole, after its runs are counted, so a round is never
 * counted from part of a group.
 */
function newestOfEachGroup(
  listed: readonly RunSummary[],
  groupKeys: readonly LabelKey[],
  startedSince: Date | undefined,
): { groups: NewestSummaryOfGroup[]; runsWithoutGroup: RunSummary[] } {
  const startedInTime = (startedAt: Date): boolean =>
    startedSince === undefined || startedAt.getTime() >= startedSince.getTime();
  const groups: NewestSummaryOfGroup[] = [];
  const groupByValues = new Map<string, NewestSummaryOfGroup>();
  const runsWithoutGroup: RunSummary[] = [];
  for (const summary of listed) {
    const values = groupKeys.map((key) => summary.labels.get(key));
    if (!values.every((value): value is LabelValue => value !== undefined)) {
      if (startedInTime(summary.startedAt)) {
        runsWithoutGroup.push(summary);
      }
      continue;
    }
    // A label value holds no comma (B5.5), so the values joined by commas name one group alone.
    const valuesText = values.map((value) => value.text).join(",");
    const known = groupByValues.get(valuesText);
    if (known !== undefined) {
      known.round += 1;
      known.newest = summary;
      continue;
    }
    const group = new Labels();
    groupKeys.forEach((key, place) => group.insert(key, values[place] as LabelValue));
    const found: NewestSummaryOfGroup = { group, firstStartedAt: summary.startedAt, round: 1, newest: summary };
    groupByValues.set(valuesText, found);
    groups.push(found);
  }
  return {
    groups: groups.filter((group) => startedInTime(group.firstStartedAt)),
    runsWithoutGroup,
  };
}
