//! Answering a conversation in rounds: a run that calls the program's own
//! tools ends with the calls, and the next run, given their results, asks
//! the same prompt, until a run ends any other way or the most runs are
//! spent.
//!
//! ```no_run
//! # async fn example(
//! #     aura: aura_sdk::Aura,
//! #     toolbox: aura_sdk::Toolbox<()>,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use std::convert::Infallible;
//! use std::num::NonZeroU32;
//!
//! use aura_sdk::{Conversation, RunOfRound, StartRun, ToolsVia};
//!
//! let start = StartRun::new(Conversation::new("is ticket 42 open?".parse()?));
//! let most_runs = NonZeroU32::new(8).expect("not zero");
//! let last = aura
//!     .answer_in_rounds(start, ToolsVia::ClientTools(&toolbox), &(), most_runs)
//!     .reply(async |run_of_round: &RunOfRound| {
//!         println!("round {}: run {}", run_of_round.round(), run_of_round.run().id());
//!         Ok::<(), Infallible>(())
//!     })
//!     .await?;
//! println!("{} rounds: {:?}", last.rounds, last.reply);
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::num::NonZeroU32;

use crate::client::Aura;
use crate::client_tools::ClientToolResult;
use crate::error::RoundsError;
use crate::idempotency::{IdempotencyKey, StartRetryPolicy};
use crate::ids::RunId;
use crate::reply::Reply;
use crate::run::{Run, StartOutcome};
use crate::start::StartRun;
use crate::tools::{ToolContext, ToolsVia};

/// A conversation to answer in rounds: the first round's start, the tools
/// to offer and the run's values to offer them with, the most runs, the
/// retry policy of a keyed start, and the first round's number.
#[must_use = "a conversation is answered only once `reply` is awaited"]
pub struct AnswerInRounds<'a, C> {
    aura: Aura,
    first_start: StartRun,
    tools: ToolsVia<'a, C>,
    run_values: &'a C,
    most_runs: NonZeroU32,
    retry_policy: Option<StartRetryPolicy>,
    first_round: NonZeroU32,
}

impl<C> fmt::Debug for AnswerInRounds<'_, C> {
    /// Leaves out the run's values, which may hold secrets (B36.12).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnswerInRounds")
            .field("first_start", &self.first_start)
            .field("tools", &self.tools)
            .field("most_runs", &self.most_runs)
            .field("retry_policy", &self.retry_policy)
            .field("first_round", &self.first_round)
            .finish_non_exhaustive()
    }
}

/// One round's run, as its start gave it: started by this start, or found
/// by the round's key.
#[derive(Debug)]
pub struct RunOfRound {
    round: NonZeroU32,
    outcome: StartOutcome,
}

impl RunOfRound {
    /// The round's number.
    pub fn round(&self) -> NonZeroU32 {
        self.round
    }

    /// What the round's start did: started the run, or found the run an
    /// earlier start with the round's key started.
    pub fn outcome(&self) -> &StartOutcome {
        &self.outcome
    }

    pub fn run(&self) -> &Run {
        self.outcome.run()
    }
}

/// The reply a conversation answered in rounds ended with, and how it got
/// there.
#[derive(Debug, Clone)]
pub struct LastReply {
    /// The run of the last round.
    pub run: RunId,
    /// The last run's reply.
    pub reply: Reply,
    /// The last round's number.
    pub rounds: NonZeroU32,
    /// The results the program gave the calls of its tools in each round
    /// before the last, one list for each round, oldest first.
    pub client_tool_results: Vec<Vec<ClientToolResult>>,
}

impl Aura {
    /// Answers a conversation in rounds, with the given start as the first
    /// round's, its tools offered as the given [`ToolsVia`] says on every
    /// round's start, and at most the given number of runs.
    ///
    /// Behaviour rule B38, answering in rounds (`BEHAVIOUR.md`).
    pub fn answer_in_rounds<'a, C: ToolContext>(
        &self,
        first_start: StartRun,
        tools: ToolsVia<'a, C>,
        run_values: &'a C,
        most_runs: NonZeroU32,
    ) -> AnswerInRounds<'a, C> {
        AnswerInRounds {
            aura: self.clone(),
            first_start,
            tools,
            run_values,
            most_runs,
            retry_policy: None,
            first_round: NonZeroU32::MIN,
        }
    }
}

impl<C: ToolContext> AnswerInRounds<'_, C> {
    /// Tries each keyed round's start as the given policy says.
    ///
    /// Behaviour rule B38, answering in rounds (`BEHAVIOUR.md`).
    pub fn retry_policy(mut self, policy: StartRetryPolicy) -> Self {
        self.retry_policy = Some(policy);
        self
    }

    /// Starts the rounds at the given round, for a conversation whose
    /// earlier rounds ran before, as in a process that restarted: the
    /// first start is that round's, with its key, and its round is the
    /// given number. The most runs stay the highest round's number.
    ///
    /// Behaviour rule B38, answering in rounds (`BEHAVIOUR.md`).
    pub fn first_round(mut self, round: NonZeroU32) -> Self {
        self.first_round = round;
        self
    }

    /// Answers the conversation, handing each round's run to the given
    /// function before its reply is read, and gives the reply the last
    /// round ended with. An error from the function stops the rounds there,
    /// and leaves the run to go on. A first round past the most runs is
    /// refused before anything is sent.
    ///
    /// Behaviour rule B38, answering in rounds (`BEHAVIOUR.md`).
    ///
    /// Each round's start is the first round's with the conversation and
    /// every earlier round's results, and the key the first start was given,
    /// if any, made the round's own. A reply that calls client tools while
    /// runs are left is answered with the toolbox, and the results go into
    /// the next round. Any other reply ends the rounds, and so does a
    /// calling reply once the most runs are spent, or of a start whose
    /// history comes from the session, which cannot send results.
    ///
    /// To spawn the rounds as a task of their own, the function owns what
    /// it captures (`async move` over owned values or `Arc`s): a function
    /// that captures a reference makes the rounds' future not `Send` on
    /// rustc 1.95.
    pub async fn reply<E>(
        self,
        mut on_each_run: impl AsyncFnMut(&RunOfRound) -> Result<(), E>,
    ) -> Result<LastReply, RoundsError<E>> {
        let Self {
            aura,
            mut first_start,
            tools,
            run_values,
            most_runs,
            retry_policy,
            first_round,
        } = self;
        if first_round > most_runs {
            return Err(RoundsError::FirstRoundPastMostRuns {
                round: first_round,
                most_runs,
            });
        }
        let first_key = first_start.take_idempotency_key();
        let mut start_before_tools = first_start;
        let mut client_tool_results = Vec::new();
        let mut round = first_round;
        loop {
            let round_start = tools
                .offer_to(start_before_tools.clone(), run_values)
                .map_err(|error| RoundsError::Offer { round, error })?;
            let key = first_key.as_ref().and_then(|key| key_of_round(key, round));
            let started = match (key, retry_policy) {
                (Some(key), Some(policy)) => {
                    aura.start_run_with_retries(round_start, key, policy).await
                }
                (Some(key), None) => aura.start_run(round_start.idempotency_key(key)).await,
                (None, _) => aura.start_run(round_start).await,
            };
            let run_of_round = RunOfRound {
                round,
                outcome: started.map_err(|error| RoundsError::Start { round, error })?,
            };
            let run_id = run_of_round.run().id().clone();
            on_each_run(&run_of_round)
                .await
                .map_err(|error| RoundsError::Program {
                    round,
                    run: run_id.clone(),
                    error,
                })?;
            let reply = match run_of_round.outcome.into_run().reply().await {
                Ok(reply) => reply,
                Err(error) => {
                    return Err(RoundsError::Reply {
                        round,
                        run: run_id,
                        error,
                    });
                }
            };
            // A start whose history comes from the session has no
            // conversation to carry the results in.
            let conversation = start_before_tools.conversation().cloned();
            match (reply, conversation) {
                (Reply::ClientToolCalls { calls, .. }, Some(conversation)) if round < most_runs => {
                    let results = tools.toolbox().answer(run_values, calls).await;
                    client_tool_results.push(results.clone());
                    start_before_tools = start_before_tools
                        .with_conversation(conversation.with_client_tool_results(results));
                    round = round.saturating_add(1);
                }
                (reply, _) => {
                    return Ok(LastReply {
                        run: run_id,
                        reply,
                        rounds: round,
                        client_tool_results,
                    });
                }
            }
        }
    }
}

/// The key of the given round's start: the start's own for round 1, and
/// `<key>:<round>` for each round after it, so a start sent again for a
/// round finds that round's run. None when that key would be too long.
///
/// Behaviour rule B38, answering in rounds (`BEHAVIOUR.md`).
fn key_of_round(first_key: &IdempotencyKey, round: NonZeroU32) -> Option<IdempotencyKey> {
    if round == NonZeroU32::MIN {
        return Some(first_key.clone());
    }
    IdempotencyKey::try_from(format!("{}:{round}", first_key.as_ref())).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(number: u32) -> NonZeroU32 {
        NonZeroU32::new(number).expect("a round number")
    }

    /// A program can spawn the rounds as a task of their own when its
    /// function owns what it captures. A function that captures a reference
    /// makes the rounds' future not `Send` on rustc 1.95, whose proof of
    /// `Send` for an async closure's future does not hold for every
    /// lifetime of the closure's borrow of itself.
    #[test]
    fn the_rounds_can_be_spawned_with_a_function_that_owns_its_state() {
        fn spawnable<T: Future<Output: Send> + Send + 'static>(_: T) {}
        let aura = Aura::builder("http://127.0.0.1:1".parse().expect("a URL"))
            .build()
            .expect("a client");
        spawnable(async move {
            let toolbox = crate::tools::Toolbox::<()>::new();
            let start = StartRun::new(crate::start::Conversation::new(
                "hi".parse().expect("a prompt"),
            ));
            let mut runs_seen = Vec::new();
            aura.answer_in_rounds(start, ToolsVia::ClientTools(&toolbox), &(), round(2))
                .reply(async move |run_of_round: &RunOfRound| {
                    tokio::task::yield_now().await;
                    runs_seen.push(run_of_round.run().id().clone());
                    Ok::<(), std::convert::Infallible>(())
                })
                .await
                .map(|last| last.rounds)
        });
    }

    #[test]
    fn the_first_round_keeps_the_key_and_later_rounds_add_their_number() {
        let key = IdempotencyKey::try_from("msg-1").expect("a key");
        assert_eq!(key_of_round(&key, round(1)), Some(key.clone()));
        assert_eq!(
            key_of_round(&key, round(2)).as_ref().map(AsRef::as_ref),
            Some("msg-1:2")
        );
        assert_eq!(
            key_of_round(&key, round(10)).as_ref().map(AsRef::as_ref),
            Some("msg-1:10")
        );
    }

    #[test]
    fn a_round_key_too_long_is_none() {
        let longest = IdempotencyKey::try_from("k".repeat(255)).expect("a key");
        assert_eq!(key_of_round(&longest, round(1)), Some(longest.clone()));
        assert_eq!(key_of_round(&longest, round(2)), None);
    }
}
