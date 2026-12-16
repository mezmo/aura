//! Finding a program's runs again after it restarts.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ConnectError;

use crate::client::{Aura, never_reached_aura};
use crate::error::{
    ListRunsError, ListingRetryPolicyError, NewestRunsError, RunGroupsError, TransportError,
};
use crate::labels::{LabelKey, LabelValue, Labels};
use crate::run::{Run, RunSummary};
use crate::tries::{Tries, TriesRefusal};

impl Aura {
    /// Every run whose labels hold every given pair, oldest first.
    ///
    /// Behaviour rule B24, finding a program's runs again after it restarts
    /// (`BEHAVIOUR.md`).
    ///
    /// AURA keeps no record of a reply, so the list holds the runs the
    /// program has already answered as well. The program leaves those out
    /// by its own record, such as where it posts replies. Runs still going
    /// are listed too, and [`Run::reply`] waits for their ending. Runs are
    /// ordered by when they started, then by id. With no labels nothing is
    /// sent, since the listing would hold every program's runs.
    ///
    /// ```no_run
    /// # async fn reply_already_posted(
    /// #     run: &aura_sdk::RunId,
    /// # ) -> Result<bool, Box<dyn std::error::Error>> {
    /// #     Ok(false)
    /// # }
    /// # async fn example(aura: aura_sdk::Aura) -> Result<(), Box<dyn std::error::Error>> {
    /// use aura_sdk::Labels;
    ///
    /// let this_program = Labels::new().with("consumer".parse()?, "slack-bot".parse()?)?;
    /// for run in aura.runs_with_labels(&this_program).await? {
    ///     if reply_already_posted(run.id()).await? {
    ///         continue;
    ///     }
    ///     let reply = run.reply().await?;
    ///     // post the reply where the run's labels say it goes
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn runs_with_labels(&self, labels: &Labels) -> Result<Vec<Run>, ListRunsError> {
        let labels_header = labels.header_text().ok_or(ListRunsError::NoLabels)?;
        let listed = self
            .summaries_with_labels(&labels_header)
            .await
            .map_err(|failure| match failure {
                ListingFailure::Call(error) => listing_refusal(error),
                ListingFailure::Unreadable(error) => ListRunsError::Transport(error),
            })?;
        Ok(listed
            .into_iter()
            .map(|summary| Run::new(self.clone(), summary))
            .collect())
    }

    /// The newest run of each group the given groups name, with how many
    /// runs each group has, and the runs that are in no group.
    ///
    /// Behaviour rule B39, the newest run of each group after a restart
    /// (`BEHAVIOUR.md`).
    ///
    /// The runs are listed as [`Aura::runs_with_labels`] lists them, and
    /// tried again as the groups' [`ListingRetryPolicy`] says while AURA
    /// does not answer. A group is the runs that hold the same value for
    /// each group key; its newest run is the one that started last, and
    /// its round is how many of its runs AURA holds. Groups come in the
    /// order their first runs started.
    ///
    /// ```no_run
    /// # async fn example(aura: aura_sdk::Aura) -> Result<(), Box<dyn std::error::Error>> {
    /// use std::time::{Duration, SystemTime};
    ///
    /// use aura_sdk::{Labels, RunGroups};
    ///
    /// let this_program = Labels::new().with("consumer".parse()?, "slack-bot".parse()?)?;
    /// let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    /// let groups = RunGroups::new(this_program, ["message".parse()?])?.started_since(an_hour_ago);
    /// let newest = aura.newest_run_of_each_group(&groups).await?;
    /// for newest_of_group in newest.groups {
    ///     println!("{} in round {}", newest_of_group.run.id(), newest_of_group.round);
    /// }
    /// for run in newest.runs_without_group {
    ///     eprintln!("run {} carries no message label", run.id());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn newest_run_of_each_group(
        &self,
        groups: &RunGroups,
    ) -> Result<NewestRuns, NewestRunsError> {
        let listed = groups
            .retry_policy
            .tries
            .until_answered(|| async {
                match self.summaries_with_labels(&groups.labels_header).await {
                    Ok(listed) => Some(Ok(listed)),
                    Err(ListingFailure::Call(error)) if never_reached_aura(&error) => None,
                    Err(ListingFailure::Call(error)) => Some(Err(NewestRunsError::Refused {
                        code: error.code.as_str(),
                    })),
                    Err(ListingFailure::Unreadable(error)) => {
                        Some(Err(NewestRunsError::Transport(error)))
                    }
                }
            })
            .await
            .map_err(|tries| NewestRunsError::Unanswered { tries })??;
        let newest = newest_of_each_group(listed, &groups.group_keys, groups.started_since);
        Ok(NewestRuns {
            groups: newest
                .groups
                .into_iter()
                .map(|group| NewestRunOfGroup {
                    group: group.group,
                    round: group.round,
                    run: Run::new(self.clone(), group.newest),
                })
                .collect(),
            runs_without_group: newest
                .runs_without_group
                .into_iter()
                .map(|summary| Run::new(self.clone(), summary))
                .collect(),
        })
    }

    /// Behaviour rules B24.4 and B24.8 (`BEHAVIOUR.md`): every run whose
    /// labels hold every pair of the given `x-aura-metadata` text, read
    /// page by page, ordered by when they started, then by id.
    async fn summaries_with_labels(
        &self,
        labels_header: &str,
    ) -> Result<Vec<RunSummary>, ListingFailure> {
        let mut listed = Vec::new();
        let mut cursor = None;
        loop {
            let request = pb::ListRunsRequest {
                metadata: vec![labels_header.to_owned()],
                cursor,
                ..Default::default()
            };
            let page = self
                .rpc()
                .list_runs(request)
                .await
                .map_err(ListingFailure::Call)?
                .into_owned();
            for run in page.runs {
                listed.push(RunSummary::from_proto(run).map_err(ListingFailure::Unreadable)?);
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        listed.sort_by(|left, right| {
            (left.started_at(), left.id()).cmp(&(right.started_at(), right.id()))
        });
        Ok(listed)
    }
}

/// What stopped one listing of runs by their labels.
enum ListingFailure {
    /// The call failed, or AURA refused it.
    Call(ConnectError),
    /// A listed run does not read as a run summary.
    Unreadable(TransportError),
}

/// Behaviour rule B24.9 (`BEHAVIOUR.md`): AURA's refusal of a listing by
/// its code, keeping none of AURA's words (B19.4).
fn listing_refusal(error: ConnectError) -> ListRunsError {
    if never_reached_aura(&error) {
        return ListRunsError::Transport(error.into());
    }
    ListRunsError::Refused {
        code: error.code.as_str(),
    }
}

/// The tries of a listing of runs: the deadline each try is given, the
/// first and the longest wait between tries, and the window, counted from
/// when the first try began, that the tries begin in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ListingRetryPolicy {
    tries: Tries,
}

impl ListingRetryPolicy {
    /// A policy from, in order: the deadline each try is given, the wait
    /// after the first try that got no answer, the longest wait, and the
    /// window, since no try begins once the wait before it would end that
    /// long or more after the first try began.
    ///
    /// Behaviour rule B39.10 (`BEHAVIOUR.md`): refused as a start's policy
    /// is (B37.6).
    pub fn new(
        deadline_per_try: Duration,
        first_wait: Duration,
        longest_wait: Duration,
        window: Duration,
    ) -> Result<Self, ListingRetryPolicyError> {
        let tries =
            Tries::new(deadline_per_try, first_wait, longest_wait, window).map_err(|refusal| {
                match refusal {
                    TriesRefusal::ZeroDeadline => ListingRetryPolicyError::ZeroDeadline,
                    TriesRefusal::ZeroFirstWait => ListingRetryPolicyError::ZeroFirstWait,
                    TriesRefusal::LongestWaitShorterThanFirst => {
                        ListingRetryPolicyError::LongestWaitShorterThanFirst
                    }
                }
            })?;
        Ok(Self { tries })
    }
}

impl Default for ListingRetryPolicy {
    /// Behaviour rule B39.9 (`BEHAVIOUR.md`): a start's default (B37.5).
    fn default() -> Self {
        Self {
            tries: Tries::DEFAULT,
        }
    }
}

/// Which runs [`Aura::newest_run_of_each_group`] lists, how it groups them,
/// and how it tries the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunGroups {
    /// The program's labels as `x-aura-metadata` carries them.
    labels_header: String,
    group_keys: Vec<LabelKey>,
    started_since: Option<SystemTime>,
    retry_policy: ListingRetryPolicy,
}

impl RunGroups {
    /// The runs that carry every one of the given labels, grouped by their
    /// values of the given keys, each group of every run that holds the
    /// same value for each key.
    ///
    /// Behaviour rule B39.1 (`BEHAVIOUR.md`): no labels, no group key, and a
    /// group key given twice are refused.
    pub fn new(
        labels: Labels,
        group_keys: impl IntoIterator<Item = LabelKey>,
    ) -> Result<Self, RunGroupsError> {
        let labels_header = labels.header_text().ok_or(RunGroupsError::NoLabels)?;
        let mut distinct_keys: Vec<LabelKey> = Vec::new();
        for key in group_keys {
            if distinct_keys.contains(&key) {
                return Err(RunGroupsError::DuplicateGroupKey(key));
            }
            distinct_keys.push(key);
        }
        if distinct_keys.is_empty() {
            return Err(RunGroupsError::NoGroupKeys);
        }
        Ok(Self {
            labels_header,
            group_keys: distinct_keys,
            started_since: None,
            retry_policy: ListingRetryPolicy::default(),
        })
    }

    /// Only the groups whose first run started at or after the given time.
    ///
    /// Behaviour rule B39.7 (`BEHAVIOUR.md`).
    pub fn started_since(mut self, time: SystemTime) -> Self {
        self.started_since = Some(time);
        self
    }

    /// Tries the listing as the given policy says, in place of the default.
    ///
    /// Behaviour rule B39.8 (`BEHAVIOUR.md`).
    pub fn retry_policy(mut self, policy: ListingRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }
}

/// What [`Aura::newest_run_of_each_group`] found.
#[derive(Debug)]
pub struct NewestRuns {
    /// The newest run of each group, in the order the groups' first runs
    /// started.
    pub groups: Vec<NewestRunOfGroup>,
    /// The listed runs that lack a group key, oldest first.
    pub runs_without_group: Vec<Run>,
}

/// A group's newest run.
#[derive(Debug)]
pub struct NewestRunOfGroup {
    /// The group keys and the group's value of each, in the order of the
    /// keys.
    pub group: Labels,
    /// How many of the group's runs AURA holds, counted from 1.
    pub round: NonZeroU32,
    pub run: Run,
}

/// The newest run of each group, and the runs in no group, before they are
/// handed to the program as runs.
struct NewestSummaries {
    groups: Vec<NewestSummaryOfGroup>,
    runs_without_group: Vec<RunSummary>,
}

struct NewestSummaryOfGroup {
    group: Labels,
    first_started_at: SystemTime,
    round: NonZeroU32,
    newest: RunSummary,
}

/// Behaviour rules B39.2 to B39.7 (`BEHAVIOUR.md`): groups the listed runs,
/// given oldest first, by their values of the group keys, keeps the newest
/// run of each and counts its runs, and leaves out a group whose first run
/// started before the given time, and a run in no group that did.
///
/// A group is dropped whole, after its runs are counted, so a round is
/// never counted from part of a group.
fn newest_of_each_group(
    listed: Vec<RunSummary>,
    group_keys: &[LabelKey],
    started_since: Option<SystemTime>,
) -> NewestSummaries {
    let started_in_time =
        |started_at: SystemTime| started_since.is_none_or(|since| started_at >= since);
    let mut groups: Vec<NewestSummaryOfGroup> = Vec::new();
    let mut place_of_group: HashMap<Vec<LabelValue>, usize> = HashMap::new();
    let mut runs_without_group = Vec::new();
    for summary in listed {
        let Some(values) = values_of_keys(summary.labels(), group_keys) else {
            if started_in_time(summary.started_at()) {
                runs_without_group.push(summary);
            }
            continue;
        };
        match place_of_group.get(&values) {
            Some(&place) => {
                let group = &mut groups[place];
                group.round = group.round.saturating_add(1);
                group.newest = summary;
            }
            None => {
                let group = group_keys
                    .iter()
                    .zip(&values)
                    .try_fold(Labels::new(), |group, (key, value)| {
                        group.with(key.clone(), value.clone())
                    })
                    .expect("a group's keys are distinct and no more than the run's own labels");
                place_of_group.insert(values, groups.len());
                groups.push(NewestSummaryOfGroup {
                    group,
                    first_started_at: summary.started_at(),
                    round: NonZeroU32::MIN,
                    newest: summary,
                });
            }
        }
    }
    groups.retain(|group| started_in_time(group.first_started_at));
    NewestSummaries {
        groups,
        runs_without_group,
    }
}

/// The run's value of each key, in the order of the keys, or `None` when
/// it lacks one.
fn values_of_keys(labels: &Labels, keys: &[LabelKey]) -> Option<Vec<LabelValue>> {
    keys.iter().map(|key| labels.get(key).cloned()).collect()
}
