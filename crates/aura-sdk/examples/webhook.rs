//! A webhook that answers later. Something outside POSTs a ticket and a
//! callback URL to `/tickets`. The program starts a run on the ticket's
//! session, labelled with the ticket, and asks AURA to POST the run's ending
//! to the program's own `/aura-events`, with the ticket and the callback URL
//! in that URL's query. It answers the sender at once. When the ending
//! arrives, it reads the run's answer and posts it to the callback URL. It
//! keeps nothing between requests, so a restart loses nothing.
//!
//! `AURA_URL=http://localhost:8080 PUBLIC_URL=http://localhost:3000 cargo run -p aura-sdk --example webhook`

use std::sync::Arc;

use aura_sdk::{
    Aura, Conversation, EventType, EventTypes, Labels, Reply, RunEvent, SessionTarget, StartError,
    StartRun, Webhook,
};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

/// What every request reads: the client, where this program is reached, and
/// an HTTP client for the callbacks.
struct Program {
    aura: Aura,
    public_url: reqwest::Url,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Ticket {
    id: String,
    text: String,
    callback_url: String,
}

/// The query of `/aura-events`, as the start named it.
#[derive(Deserialize)]
struct TicketCallback {
    ticket: String,
    callback: String,
}

/// What the program posts to a ticket's callback URL.
#[derive(Serialize)]
struct TicketAnswer {
    ticket: String,
    answer: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let program = Arc::new(Program {
        aura: Aura::from_env()?,
        public_url: std::env::var("PUBLIC_URL")?.parse()?,
        http: reqwest::Client::new(),
    });
    let app = Router::new()
        .route("/tickets", post(on_ticket))
        .route("/aura-events", post(on_aura_event))
        .with_state(program);
    axum::serve(tokio::net::TcpListener::bind("0.0.0.0:3000").await?, app).await?;
    Ok(())
}

async fn on_ticket(State(program): State<Arc<Program>>, Json(ticket): Json<Ticket>) -> StatusCode {
    let Ok(start) = start_for(&program.public_url, &ticket) else {
        return StatusCode::BAD_REQUEST;
    };
    match program.aura.start_run(start).await {
        Ok(_) => StatusCode::ACCEPTED,
        Err(StartError::SessionBusy) => StatusCode::CONFLICT, // already on this ticket
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn start_for(public_url: &reqwest::Url, ticket: &Ticket) -> anyhow::Result<StartRun> {
    let mut events_url = public_url.join("/aura-events")?;
    events_url
        .query_pairs_mut()
        .append_pair("ticket", &ticket.id)
        .append_pair("callback", &ticket.callback_url);
    let endings = EventTypes::new(EventType::FINISHED)
        .with(EventType::CANCELLED)
        .with(EventType::FAILED)
        .with(EventType::PARKED);
    let labels = Labels::new().with("ticket".parse()?, ticket.id.parse()?)?;
    Ok(StartRun::new(Conversation::new(ticket.text.parse()?))
        .session(SessionTarget::Named(ticket.id.parse()?))
        .labels(labels)
        .webhook(Webhook::new(events_url.as_str().parse()?, endings)))
}

async fn on_aura_event(
    State(program): State<Arc<Program>>,
    Query(ticket_callback): Query<TicketCallback>,
    body: Bytes,
) -> StatusCode {
    let Ok(delivery) = aura_sdk::webhook::parse(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let RunEvent::Ended(_) = delivery.event else {
        return StatusCode::OK; // only endings were asked for
    };
    let run = delivery.run;
    let Ok(reply) = program.aura.follow_run(run.clone()).reply().await else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let answer = match reply {
        Reply::Answered { text, .. } => text,
        Reply::Cancelled { .. } => "The run was cancelled before it answered.".to_owned(),
        Reply::Failed { message, .. } => {
            eprintln!("run {run} failed: {message}"); // for the log only
            "The run failed before it answered.".to_owned()
        }
        Reply::Parked { .. } => "The run is waiting on an approval before it answers.".to_owned(),
        // This program offers no client tools, so no run calls one.
        Reply::ClientToolCalls { .. } => "The run asked for a tool this program lacks.".to_owned(),
    };
    let posted = program
        .http
        .post(&ticket_callback.callback)
        .json(&TicketAnswer {
            ticket: ticket_callback.ticket,
            answer,
        })
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    match posted {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::BAD_GATEWAY,
    }
}
