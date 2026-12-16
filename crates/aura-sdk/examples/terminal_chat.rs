//! A terminal chat. Each line typed is a prompt, and the answer prints as it
//! is written. Ctrl-C stops the answer by cancelling the run. Killed
//! mid-answer and started again, it shows the rest of that answer first, then
//! picks the conversation up from AURA.
//!
//! It offers the agent one tool of its own, the directory it runs in, and
//! answers the agent's calls of it in rounds (`Aura::answer_in_rounds`):
//! each run that calls it ends with the calls, and the next run is given
//! their results. An agent that takes no client tools chats without it.
//!
//! A tool call that waits for a person's approval asks at the terminal, and
//! the next line typed answers it: `y` allows the call, anything else denies
//! it.
//!
//! `AURA_URL=http://localhost:8080 cargo run -p aura-sdk --example terminal_chat`

use std::io::Write;
use std::num::NonZeroU32;

use aura_sdk::{
    ApprovalAnswer, ApprovalAnswerError, Aura, DecisionId, Ending, History, LastReply, Prompt,
    Reply, ResumePoint, RoundsError, RunEvent, RunEvents, RunId, RunOfRound, SessionId,
    SessionName, SessionTarget, StartError, StartRun, Tool, ToolFailure, ToolName, Toolbox,
    ToolsVia,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};

/// The lines typed at the terminal.
type TypedLines = Lines<BufReader<Stdin>>;

/// Where the chat keeps its place between runs of the program.
const SAVED_CHAT: &str = ".aura-chat.json";

/// The most runs the chat starts for one prompt: the first, and up to 8
/// more, each given the results of the chat's tools the run before it
/// called, so an agent that keeps calling never holds the chat.
const MOST_RUNS_PER_PROMPT: NonZeroU32 = NonZeroU32::new(9).expect("9 is not zero");

/// The chat's place: its session, and where it was reading the run it was
/// showing when it stopped.
#[derive(Default, Serialize, Deserialize)]
struct SavedChat {
    session: Option<SessionId>,
    unfinished_run: Option<ResumePoint>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let aura = Aura::from_env()?;
    let mut saved = load_saved_chat()?;
    // The saved session goes on where it was; a first run names one.
    let session_name = match &saved.session {
        Some(session) => SessionName::try_from(session.clone())?,
        None => "terminal-chat".parse()?,
    };

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    // A run that a killed chat left going: show the rest of its answer first.
    if let Some(point) = saved.unfinished_run.clone() {
        print_answer(&aura, aura.resume(point).events(), &mut saved, &mut lines).await?;
    }

    let mut history = match &saved.session {
        Some(session) => aura.history(session).await?,
        None => History::new(),
    };

    let mut toolbox = chat_toolbox()?;
    while let Some(line) = lines.next_line().await? {
        let Ok(prompt) = Prompt::try_from(line) else {
            continue; // a blank line asks nothing
        };
        let conversation = history.prompt(prompt);
        let start =
            StartRun::new(conversation.clone()).session(SessionTarget::Named(session_name.clone()));
        let answered = answer_in_rounds(&aura, &start, &toolbox, &mut saved, &mut lines).await;
        // Only a refusal of the first round's start falls back: a later
        // round's start carries the earlier rounds' results, which a start
        // with no tools cannot send, so its refusal ends the prompt.
        let answered = match answered {
            Err(RoundsError::Start {
                round,
                error: StartError::ClientToolsNotTaken,
            }) if round == NonZeroU32::MIN => {
                eprintln!("the agent takes no client tools, so the chat goes on without them");
                toolbox = Toolbox::new();
                answer_in_rounds(&aura, &start, &toolbox, &mut saved, &mut lines).await
            }
            answered => answered,
        };
        let last = match answered {
            Err(RoundsError::Program { error, .. }) => return Err(error),
            answered => answered?,
        };
        if matches!(last.reply, Reply::ClientToolCalls { .. }) {
            eprintln!(
                "the agent still calls the chat's tools after {MOST_RUNS_PER_PROMPT} runs, so \
                 the chat stops this prompt unanswered"
            );
        }
        // The history keeps the prompt, the results of the chat's tools, and
        // the answer when there is one.
        let LastReply {
            reply,
            client_tool_results,
            ..
        } = last;
        history = client_tool_results
            .into_iter()
            .fold(conversation, |conversation, results| {
                conversation.with_client_tool_results(results)
            })
            .record(&reply);
    }
    Ok(())
}

/// Answers the start's conversation in rounds, offering the toolbox's tools
/// as client tools, and prints each run's answer as it is written. No tools
/// offer none.
async fn answer_in_rounds(
    aura: &Aura,
    start: &StartRun,
    toolbox: &Toolbox<()>,
    saved: &mut SavedChat,
    lines: &mut TypedLines,
) -> Result<LastReply, RoundsError<anyhow::Error>> {
    aura.answer_in_rounds(
        start.clone(),
        ToolsVia::ClientTools(toolbox),
        &(),
        MOST_RUNS_PER_PROMPT,
    )
    .reply(async |run_of_round: &RunOfRound| {
        let run = run_of_round.run();
        saved.session = Some(run.summary().session().clone());
        print_answer(aura, run.events(), saved, lines).await
    })
    .await
}

/// The tools the chat offers the agent: the directory it runs in.
fn chat_toolbox() -> anyhow::Result<Toolbox<()>> {
    let mut toolbox = Toolbox::new();
    toolbox.insert(Tool::new(
        "working_directory".parse()?,
        "The directory the user's terminal chat runs in.",
        serde_json::Map::new(),
        |_run_values, _arguments| {
            Box::pin(async {
                std::env::current_dir()
                    .map(|directory| directory.display().to_string().into())
                    .map_err(|error| ToolFailure::new(error.to_string()))
            })
        },
    ))?;
    Ok(toolbox)
}

async fn print_answer(
    aura: &Aura,
    mut events: RunEvents,
    saved: &mut SavedChat,
    lines: &mut TypedLines,
) -> anyhow::Result<()> {
    loop {
        saved.unfinished_run = Some(events.resume_point());
        store_saved_chat(saved)?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => cancel_run_from_terminal(aura, events.run()).await?,
            event = events.next() => match event.transpose()? {
                Some(RunEvent::Text { text, .. }) => {
                    print!("{text}");
                    std::io::stdout().flush()?;
                }
                Some(RunEvent::ApprovalPending { decision, tool, arguments, .. }) => {
                    // Ctrl-C while the chat waits for the answer, or while it
                    // sends it, cancels the run. Reading a line can be dropped
                    // part way without losing what was typed, so a line typed
                    // after the Ctrl-C is still the next prompt's.
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            cancel_run_from_terminal(aura, events.run()).await?;
                        }
                        answered = ask_and_answer(
                            aura, events.run(), &decision, &tool, arguments, lines,
                        ) => answered?,
                    }
                }
                Some(RunEvent::Ended(ending)) => {
                    let ending_kind = match ending {
                        Ending::Finished { .. } => "finished",
                        Ending::Cancelled { .. } => "cancelled",
                        Ending::Failed { .. } => "failed",
                        Ending::Parked { .. } => "parked",
                    };
                    println!("\n[{ending_kind}]");
                    eprintln!("ending: {ending}"); // the ending's text is for the log only
                    break;
                }
                Some(_) => {} // reasoning, tools: this chat shows only the answer
                None => break,
            },
        }
    }
    saved.unfinished_run = None;
    store_saved_chat(saved)?;
    Ok(())
}

/// Asks at the terminal whether to allow the call, reads the answer from the
/// next line typed, and sends it.
async fn ask_and_answer(
    aura: &Aura,
    run: &RunId,
    decision: &DecisionId,
    tool: &ToolName,
    arguments: serde_json::Map<String, serde_json::Value>,
    lines: &mut TypedLines,
) -> anyhow::Result<()> {
    let arguments = serde_json::Value::Object(arguments);
    print!("\nallow `{tool}` with {arguments}? [y/N] ");
    std::io::stdout().flush()?;
    let answer = match lines.next_line().await?.as_deref().map(str::trim) {
        Some("y") => ApprovalAnswer::Allow,
        _ => ApprovalAnswer::Deny {
            reason: Some("the user said no".parse()?),
        },
    };
    match aura.answer_approval(run, decision, answer).await {
        // Answered elsewhere, or expired: the run's events say what came of it.
        Err(ApprovalAnswerError::NotFound) => {
            eprintln!("the approval no longer waits");
            Ok(())
        }
        answered => Ok(answered?),
    }
}

async fn cancel_run_from_terminal(aura: &Aura, run: &RunId) -> anyhow::Result<()> {
    aura.cancel_run(run, "stopped at the terminal".parse()?)
        .await?;
    Ok(())
}

fn load_saved_chat() -> anyhow::Result<SavedChat> {
    match std::fs::read(SAVED_CHAT) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SavedChat::default()),
        Err(e) => Err(e.into()),
    }
}

fn store_saved_chat(saved: &SavedChat) -> anyhow::Result<()> {
    Ok(std::fs::write(SAVED_CHAT, serde_json::to_vec(saved)?)?)
}
