//! A watcher. Shows what every session on the server is doing, kept current,
//! one line each, with the tools each live run is calling. `watcher cancel
//! <run-id>` stops a run from here.
//!
//! `AURA_URL=http://localhost:8080 cargo run -p aura-sdk --example watcher`

use std::collections::BTreeMap;

use aura_sdk::{
    Aura, CancelOutcome, EventType, EventTypes, RunActivity, RunEvent, RunId, RunView,
    SessionActivity, SessionsView, ToolCallId, ToolName,
};
use futures::StreamExt;

/// The tool calls going on, by run and call.
type ToolCalls = BTreeMap<(RunId, ToolCallId), ToolName>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let aura = Aura::from_env()?;
    let args: Vec<String> = std::env::args().collect();
    if let [_, command, run_id] = args.as_slice()
        && command == "cancel"
    {
        let outcome = aura
            .cancel_run(&run_id.parse()?, "cancelled from the watcher".parse()?)
            .await?;
        let what_it_did = match &outcome {
            CancelOutcome::Stopping(_) => "stopped the run",
            CancelOutcome::AlreadyEnded(_) => "the run had already ended",
        };
        println!("{what_it_did}: {}", outcome.summary().status());
        return Ok(());
    }

    let mut sessions = aura.watch_sessions();
    let mut tool_events = aura
        .watch_runs()
        .include(EventTypes::new(EventType::TOOL_START).with(EventType::TOOL_COMPLETE))
        .events();
    let mut view = SessionsView::default();
    let mut tool_calls = ToolCalls::new();
    loop {
        tokio::select! {
            next = sessions.next() => match next.transpose()? {
                Some(sessions) => view = sessions,
                None => break,
            },
            next = tool_events.next() => match next.transpose()? {
                Some(RunActivity::Event { run, event: RunEvent::ToolStarted { call, tool, .. }, .. }) => {
                    tool_calls.insert((run, call), tool);
                }
                Some(RunActivity::Event { run, event: RunEvent::ToolFinished { call, .. }, .. }) => {
                    tool_calls.remove(&(run, call));
                }
                // Calls that started or finished in the skipped events are
                // unknown, so start again from none.
                Some(RunActivity::Missed { .. }) => tool_calls.clear(),
                Some(RunActivity::Event { .. }) => {}
                None => break,
            },
        }
        draw(&view, &tool_calls);
    }
    Ok(())
}

fn draw(view: &SessionsView, tool_calls: &ToolCalls) {
    print!("\x1b[2J\x1b[H"); // clear the terminal
    for session in view.sessions() {
        let (state, run_id, doing) = match session.activity() {
            SessionActivity::Parked => ("parked", String::new(), String::new()),
            SessionActivity::Ended => ("ended", String::new(), String::new()),
            SessionActivity::Active(RunView::Preparing { id }) => {
                ("preparing", id.to_string(), String::new())
            }
            SessionActivity::Active(RunView::Running {
                id,
                waits_on_approval: true,
            }) => ("running", id.to_string(), "needs approval".to_owned()),
            SessionActivity::Active(RunView::Running { id, .. }) => {
                ("running", id.to_string(), tools_of_run(tool_calls, id))
            }
            SessionActivity::Active(RunView::Stopping { id }) => {
                ("stopping", id.to_string(), String::new())
            }
        };
        println!(
            "{:<38} {:<20} {:<9} {:<38} {doing}",
            session.id().to_string(),
            session.agent().to_string(),
            state,
            run_id,
        );
    }
}

/// The tools a run is calling, joined by commas.
fn tools_of_run(tool_calls: &ToolCalls, run: &RunId) -> String {
    tool_calls
        .iter()
        .filter(|((call_run, _), _)| call_run == run)
        .map(|(_, tool)| tool.as_ref())
        .collect::<Vec<_>>()
        .join(", ")
}
