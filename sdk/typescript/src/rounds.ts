// Answering a conversation in rounds: a run that calls the program's own
// tools ends with the calls, and the next run, given their results, asks the
// same prompt, until a run ends any other way or the most runs are spent
// (B38).

import type { ClientToolResult } from "./client-tools.js";
import type { Aura } from "./client.js";
import { ReplyError, RoundsError, StartError, ToolOfferError } from "./errors.js";
import { IdempotencyKey, type StartRetryPolicy } from "./idempotency.js";
import type { RunId } from "./ids.js";
import type { Reply } from "./reply.js";
import type { StartOutcome } from "./run.js";
import { type Conversation, historyComesFromSession, idempotencyKeyOf, type StartRun, startOnConversation } from "./start.js";
import type { ToolsVia } from "./tools.js";

/** One round's run, as its start gave it: started by this start, or found by the round's key. */
export interface RunOfRound {
  /** The round's number. */
  readonly round: number;
  /** What the round's start did. */
  readonly outcome: StartOutcome;
}

/** The reply a conversation answered in rounds ended with, and how it got there (B38.8). */
export interface LastReply {
  /** The run of the last round. */
  readonly run: RunId;
  /** The last run's reply. */
  readonly reply: Reply;
  /** The last round's number. */
  readonly rounds: number;
  /** The results the program gave the calls of its tools in each round before the last, one list for each round, oldest first. */
  readonly clientToolResults: readonly (readonly ClientToolResult[])[];
}

/** A round's number, or the most runs: a whole number of at least 1. */
function roundNumber(round: number, what: string): number {
  if (!Number.isSafeInteger(round) || round < 1) {
    throw new RangeError(`${what} is a whole number of at least 1`);
  }
  return round;
}

/**
 * A conversation to answer in rounds: the first round's start, the tools to
 * offer and the run's values to offer them with, the most runs, the retry
 * policy of a keyed start, and the first round's number (B38.1).
 */
export class AnswerInRounds<C> {
  readonly #aura: Aura;
  readonly #firstStart: StartRun;
  readonly #tools: ToolsVia<C>;
  readonly #runValues: C;
  readonly #mostRuns: number;
  #retryPolicy: StartRetryPolicy | undefined;
  #firstRound = 1;

  /** @internal */
  constructor(aura: Aura, firstStart: StartRun, tools: ToolsVia<C>, runValues: C, mostRuns: number) {
    this.#aura = aura;
    this.#firstStart = firstStart;
    this.#tools = tools;
    this.#runValues = runValues;
    this.#mostRuns = roundNumber(mostRuns, "the most runs");
  }

  /** Tries each keyed round's start as the given policy says (B38.4). */
  retryPolicy(policy: StartRetryPolicy): this {
    this.#retryPolicy = policy;
    return this;
  }

  /**
   * Starts the rounds at the given round, for a conversation whose earlier
   * rounds ran before, as in a program that restarted: the first start is
   * that round's, with its key, and its round is the given number. The most
   * runs stay the highest round's number (B38.13, B38.14).
   */
  firstRound(round: number): this {
    this.#firstRound = roundNumber(round, "a round");
    return this;
  }

  /**
   * Answers the conversation, handing each round's run to the given function
   * before its reply is read, and gives the reply the last round ended with
   * (B38.8). An error the function throws stops the rounds there, and leaves
   * the run to go on (B38.12). A first round past the most runs is refused
   * before anything is sent (B38.15). Any other refusal is a `RoundsError`
   * naming the round (B38.9 to B38.11).
   *
   * Each round's start is the first round's with the conversation and every
   * earlier round's results, and the key the first start was given, if any,
   * made the round's own (B38.2, B38.3). A reply that calls client tools
   * while runs are left is answered with the toolbox, and the results go into
   * the next round (B38.5). Any other reply ends the rounds, and so does a
   * calling reply once the most runs are spent, or of a start whose history
   * comes from the session, which cannot send results (B38.6).
   */
  async reply(onEachRun: (runOfRound: RunOfRound) => void | Promise<void>): Promise<LastReply> {
    if (this.#firstRound > this.#mostRuns) {
      throw RoundsError.firstRoundPastMostRuns(this.#firstRound, this.#mostRuns);
    }
    const firstKey = idempotencyKeyOf(this.#firstStart);
    const fromSession = historyComesFromSession(this.#firstStart);
    let conversation = this.#firstStart.conversation;
    const clientToolResults: ClientToolResult[][] = [];
    let round = this.#firstRound;
    for (;;) {
      const runOfRound: RunOfRound = { round, outcome: await this.#start(round, conversation, firstKey) };
      const run = runOfRound.outcome.run.id;
      try {
        await onEachRun(runOfRound);
      } catch (error) {
        throw RoundsError.program(round, run, error);
      }
      let reply: Reply;
      try {
        reply = await this.#aura.followRun(run).reply();
      } catch (error) {
        if (error instanceof ReplyError) {
          throw RoundsError.reply(round, run, error);
        }
        throw error;
      }
      if (reply.kind !== "clientToolCalls" || fromSession || round >= this.#mostRuns) {
        return { run, reply, rounds: round, clientToolResults };
      }
      const results = await this.#tools.toolbox.answer(this.#runValues, reply.calls);
      clientToolResults.push(results);
      conversation = withMoreResults(conversation, results);
      round += 1;
    }
  }

  /** Starts the given round's run on the conversation, its tools offered, as B38.4 says. */
  async #start(round: number, conversation: Conversation, firstKey: IdempotencyKey | undefined): Promise<StartOutcome> {
    const start = startOnConversation(this.#firstStart, conversation);
    try {
      this.#tools.offerTo(start, this.#runValues);
    } catch (error) {
      if (error instanceof ToolOfferError) {
        throw RoundsError.offer(round, error);
      }
      throw error;
    }
    const key = firstKey === undefined ? undefined : keyOfRound(firstKey, round);
    try {
      if (key === undefined) {
        return await this.#aura.startRun(start);
      }
      if (this.#retryPolicy === undefined) {
        return await this.#aura.startRun(start.idempotencyKey(key));
      }
      return await this.#aura.startRunWithRetries(start, key, this.#retryPolicy);
    } catch (error) {
      if (error instanceof StartError) {
        throw RoundsError.start(round, error);
      }
      throw error;
    }
  }
}

/**
 * The given conversation with one more round's results after the earlier
 * rounds', as a new conversation, so the program's is left as it is.
 */
function withMoreResults(conversation: Conversation, results: readonly ClientToolResult[]): Conversation {
  const next = conversation.earlier.prompt(conversation.prompt);
  if (conversation.promptAuthor !== undefined) {
    next.withPromptAuthor(conversation.promptAuthor);
  }
  for (const earlierResults of conversation.clientToolResults) {
    next.withClientToolResults(earlierResults);
  }
  return next.withClientToolResults(results);
}

/**
 * The key of the given round's start: the start's own for round 1, and
 * `<key>:<round>` for each round after it, so a start sent again for a round
 * finds that round's run. None when that key would be too long (B38.3).
 */
export function keyOfRound(firstKey: IdempotencyKey, round: number): IdempotencyKey | undefined {
  if (round === 1) {
    return firstKey;
  }
  try {
    return IdempotencyKey.parse(`${firstKey.text}:${round}`);
  } catch {
    return undefined;
  }
}
