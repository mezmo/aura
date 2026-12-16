//! Listing runs.

use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ConnectError;

use crate::client::{Aura, never_reached_aura, refusal_word};
use crate::error::RunListingError;
use crate::ids::AgentName;
use crate::run::{Run, RunSummary};

/// Which runs [`Aura::runs`] lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunListing {
    agent: Option<AgentName>,
}

impl RunListing {
    /// Every run AURA holds.
    pub fn new() -> Self {
        Self::default()
    }

    /// Only the runs of the given agent.
    ///
    /// Behaviour rule B26, listing runs by agent (`BEHAVIOUR.md`).
    pub fn agent(mut self, agent: AgentName) -> Self {
        self.agent = Some(agent);
        self
    }
}

impl Aura {
    /// Every run the listing selects, oldest first.
    ///
    /// Behaviour rule B26, listing runs by agent (`BEHAVIOUR.md`).
    ///
    /// The listing is read page by page until AURA gives no next page.
    /// Runs are ordered by when they started, then by id.
    ///
    /// ```no_run
    /// # async fn example(aura: aura_sdk::Aura) -> Result<(), Box<dyn std::error::Error>> {
    /// use aura_sdk::RunListing;
    ///
    /// for run in aura.runs(&RunListing::new().agent("sre".parse()?)).await? {
    ///     println!("{} {}", run.id(), run.summary().status());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn runs(&self, listing: &RunListing) -> Result<Vec<Run>, RunListingError> {
        let mut listed = Vec::new();
        let mut cursor = None;
        loop {
            let request = pb::ListRunsRequest {
                agent: listing.agent.as_ref().map(ToString::to_string),
                cursor,
                ..Default::default()
            };
            let page = self
                .rpc()
                .list_runs(request)
                .await
                .map_err(listing_refusal)?
                .into_owned();
            for run in page.runs {
                let started_at = run.started_at_unix_ms;
                listed.push((started_at, RunSummary::from_proto(run)?));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        listed.sort_by(|left, right| (left.0, left.1.id()).cmp(&(right.0, right.1.id())));
        Ok(listed
            .into_iter()
            .map(|(_, summary)| Run::new(self.clone(), summary))
            .collect())
    }
}

/// Behaviour rule B26 (`BEHAVIOUR.md`): AURA's refusal of a listing, by its
/// `agent_not_found` word and otherwise by its code, keeping none of AURA's
/// words (B19.4).
fn listing_refusal(error: ConnectError) -> RunListingError {
    if never_reached_aura(&error) {
        return RunListingError::Transport(error.into());
    }
    if refusal_word(&error).as_deref() == Some("agent_not_found") {
        return RunListingError::UnknownAgent;
    }
    RunListingError::Refused {
        code: error.code.as_str(),
    }
}
