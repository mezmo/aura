// A terminal chat. Each line typed is a prompt, and the answer prints as it
// is written. [Ctrl-C] stops the answer by cancelling the run. Killed
// mid-answer and started again, it shows the rest of that answer first, then
// picks the conversation up from AURA.
//
// It offers the agent one tool of its own, the directory it runs in, and
// answers the agent's calls of it before the answer goes on. An agent that
// takes no client tools chats without it.
//
// A tool call that waits for a person's approval asks at the terminal, and
// the next line typed answers it: `y` allows the call, anything else denies
// it.
//
// AURA_URL=http://localhost:8080 npm run example

import { readFileSync, writeFileSync } from "node:fs";
import { createInterface } from "node:readline";
import {
  ApprovalAnswer,
  ApprovalAnswerError,
  Aura,
  CancelReason,
  ClientTool,
  type ClientToolCall,
  type ClientToolResult,
  ClientTools,
  type Conversation,
  DenialReason,
  endingText,
  EventId,
  Sequence,
  History,
  Prompt,
  type ResumePoint,
  type Run,
  type RunEvent,
  type RunEvents,
  RunId,
  SessionId,
  SessionName,
  SessionTarget,
  StartError,
  StartRun,
  ToolName,
} from "@mezmo/aura-sdk";

/** Where the chat keeps its place between runs of the program. */
const SAVED_CHAT = ".aura-chat.json";

/**
 * The most runs in a row, for one prompt, whose client tool calls the chat
 * answers before it gives up on the prompt.
 */
const MAX_CLIENT_TOOL_ROUNDS = 8;

/** The chat's place: its session, and where it was reading the run it was showing when it stopped. */
interface SavedChat {
  session?: SessionId;
  unfinishedRun?: ResumePoint;
}

/** What a read of the next line gives when [Ctrl-C] comes first. */
const STOPPED = Symbol("stopped at the terminal");

const aura = Aura.fromEnv(process.env);
const saved = loadSavedChat();
// The saved session goes on where it was; a first run names one.
const sessionName =
  saved.session === undefined ? SessionName.parse("terminal-chat") : SessionName.fromSessionId(saved.session);
let tools = chatTools();

const lines = createInterface({ input: process.stdin, terminal: false })[Symbol.asyncIterator]();
/** A line asked for and not taken yet, kept for the next read. */
let lineComing: Promise<IteratorResult<string>> | undefined;

/** The run whose answer is printing, and how to stop waiting for a line about it. */
let shownRun: { id: RunId; stopWaiting: () => void } | undefined;
process.on("SIGINT", () => {
  if (shownRun === undefined) {
    process.exit(130);
  }
  shownRun.stopWaiting();
  aura.cancelRun(shownRun.id, CancelReason.parse("stopped at the terminal")).catch((error: unknown) => {
    console.error(`the run could not be cancelled: ${String(error)}`);
  });
});

// A run that a killed chat left going: show the rest of its answer first.
if (saved.unfinishedRun !== undefined) {
  await printAnswer(aura.resume(saved.unfinishedRun).events());
}

let history = saved.session === undefined ? new History() : await aura.history(saved.session);

for (;;) {
  const line = await nextLine();
  if (typeof line !== "string") {
    break;
  }
  let prompt: Prompt;
  try {
    prompt = Prompt.parse(line);
  } catch {
    continue; // a blank line asks nothing
  }
  const conversation = history.prompt(prompt);
  // The agent may call the chat's tool, and each run that calls it ends with
  // the calls; the next run gets their results, up to MAX_CLIENT_TOOL_ROUNDS
  // runs for the prompt, so an agent that keeps calling never holds the chat.
  for (let clientToolRounds = 0; ; clientToolRounds++) {
    const run = await startRun(conversation);
    saved.session = run.summary.session;
    await printAnswer(aura.followRun(run.id).events());
    const reply = await aura.followRun(run.id).reply();
    if (reply.kind === "clientToolCalls" && clientToolRounds < MAX_CLIENT_TOOL_ROUNDS) {
      conversation.withClientToolResults(reply.calls.map(runChatTool));
      continue;
    }
    if (reply.kind === "clientToolCalls") {
      console.error(
        `the agent still calls the chat's tools after ${MAX_CLIENT_TOOL_ROUNDS} rounds of their results, ` +
          "so the chat stops this prompt unanswered",
      );
    }
    // The history keeps the prompt, the tools' results so far, and any answer.
    history = conversation.record(reply);
    break;
  }
}

/** Starts the run that answers the conversation, offering the chat's tools until the agent refuses them. */
async function startRun(conversation: Conversation): Promise<Run> {
  const startWith = (offered: ClientTools) =>
    new StartRun(conversation).session(SessionTarget.named(sessionName)).clientTools(offered);
  try {
    return (await aura.startRun(startWith(tools))).run;
  } catch (error) {
    if (!(error instanceof StartError && error.case === "ClientToolsNotTaken")) {
      throw error;
    }
    console.error("the agent takes no client tools, so the chat goes on without them");
    tools = new ClientTools();
    return (await aura.startRun(startWith(tools))).run;
  }
}

/** The tools the chat offers the agent: the directory it runs in. */
function chatTools(): ClientTools {
  const offered = new ClientTools();
  offered.insert(
    new ClientTool(ToolName.parse("working_directory"), "The directory the user's terminal chat runs in."),
  );
  return offered;
}

/** Runs a call of the chat's tool, and answers a call of any other tool with an error the model can read. */
function runChatTool(call: ClientToolCall): ClientToolResult {
  return call.withResult(
    call.tool.text === "working_directory" ? process.cwd() : `error: this chat has no tool \`${call.tool.text}\``,
  );
}

async function printAnswer(events: RunEvents): Promise<void> {
  let stopWaiting = () => {};
  const stopped = new Promise<typeof STOPPED>((resolve) => {
    stopWaiting = () => resolve(STOPPED);
  });
  shownRun = { id: events.run, stopWaiting };
  try {
    for (;;) {
      saved.unfinishedRun = events.resumePoint();
      storeSavedChat();
      const next = await events.next();
      if (next.done) {
        break;
      }
      const event = next.value;
      if (event.kind === "text") {
        process.stdout.write(event.text);
      } else if (event.kind === "approvalPending") {
        await askAndAnswer(events.run, event, stopped);
      } else if (event.kind === "ended") {
        console.log(`\n[${event.ending.kind}]`);
        console.error(`ending: ${endingText(event.ending)}`); // the ending's text is for the log only
        break;
      } // reasoning, tools: this chat shows only the answer
    }
  } finally {
    shownRun = undefined;
    await events.return();
  }
  saved.unfinishedRun = undefined;
  storeSavedChat();
}

/** Asks at the terminal whether to allow the call, reads the answer from the next line typed, and sends it. */
async function askAndAnswer(
  run: RunId,
  approval: Extract<RunEvent, { kind: "approvalPending" }>,
  stopped: Promise<typeof STOPPED>,
): Promise<void> {
  process.stdout.write(`\nallow \`${approval.tool.text}\` with ${JSON.stringify(approval.arguments)}? [y/N] `);
  const line = await nextLine(stopped);
  if (line === STOPPED) {
    return; // [Ctrl-C] cancels the run, and the line typed after it is the next prompt's
  }
  const answer =
    line?.trim() === "y" ? ApprovalAnswer.allow() : ApprovalAnswer.deny(DenialReason.parse("the user said no"));
  try {
    await aura.answerApproval(run, approval.decision, answer);
  } catch (error) {
    // Answered elsewhere, or expired: the run's events say what came of it.
    if (!(error instanceof ApprovalAnswerError && error.case === "NotFound")) {
      throw error;
    }
    console.error("the approval no longer waits");
  }
}

/**
 * The next line typed, or nothing once input ends. When `stopped` settles
 * first, the line still to come is kept for the next read.
 */
async function nextLine(stopped?: Promise<typeof STOPPED>): Promise<string | undefined | typeof STOPPED> {
  lineComing ??= lines.next();
  const read = await (stopped === undefined ? lineComing : Promise.race([lineComing, stopped]));
  if (read === STOPPED) {
    return read;
  }
  lineComing = undefined;
  return read.done === true ? undefined : read.value;
}

/** The chat's saved place, in the form the Rust example saves it, so the two read each other's. */
interface SavedChatJson {
  session: string | null;
  unfinished_run: { run: string; after: { event: string; sequence: number } | null } | null;
}

function loadSavedChat(): SavedChat {
  let text: string;
  try {
    text = readFileSync(SAVED_CHAT, "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") {
      return {};
    }
    throw error;
  }
  const json = JSON.parse(text) as SavedChatJson;
  const unfinished = json.unfinished_run;
  return {
    session: json.session === null ? undefined : SessionId.parse(json.session),
    unfinishedRun:
      unfinished === null
        ? undefined
        : {
            run: RunId.parse(unfinished.run),
            after:
              unfinished.after === null
                ? undefined
                : { event: EventId.parse(unfinished.after.event), sequence: Sequence.of(unfinished.after.sequence) },
          },
  };
}

function storeSavedChat(): void {
  const unfinished = saved.unfinishedRun;
  const json: SavedChatJson = {
    session: saved.session?.text ?? null,
    unfinished_run:
      unfinished === undefined
        ? null
        : {
            run: unfinished.run.text,
            after:
              unfinished.after === undefined
                ? null
                : { event: unfinished.after.event.text, sequence: Number(unfinished.after.sequence.value) },
          },
  };
  writeFileSync(SAVED_CHAT, JSON.stringify(json));
}
