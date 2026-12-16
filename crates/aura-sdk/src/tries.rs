//! Trying a call again until AURA answers it: the deadline each try is
//! given, the waits between tries, and the window the tries begin in.

use std::time::Duration;

/// The tries of a call: the deadline each try is given, the first and the
/// longest wait between tries, and the window, counted from when the first
/// try began, that the tries begin in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Tries {
    deadline_per_try: Duration,
    first_wait: Duration,
    longest_wait: Duration,
    window: Duration,
}

/// Why a set of tries cannot be followed. Each policy that holds tries
/// turns it into its own error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriesRefusal {
    ZeroDeadline,
    ZeroFirstWait,
    LongestWaitShorterThanFirst,
}

impl Tries {
    /// Behaviour rules B37.5 and B39.9 (`BEHAVIOUR.md`): 30s for each try,
    /// waits doubling from 2s up to 15s, and no try begun once the wait
    /// before it would end 60s after the first try began.
    pub(crate) const DEFAULT: Self = Self {
        deadline_per_try: Duration::from_secs(30),
        first_wait: Duration::from_secs(2),
        longest_wait: Duration::from_secs(15),
        window: Duration::from_secs(60),
    };

    /// Behaviour rules B37.6 and B39.10 (`BEHAVIOUR.md`): a zero deadline is
    /// refused, since no try could be answered, a zero first wait, since
    /// every wait after it would double to zero and the tries would go on
    /// with no pause for the whole window, and a longest wait shorter than
    /// the first. A zero window makes one try.
    pub(crate) fn new(
        deadline_per_try: Duration,
        first_wait: Duration,
        longest_wait: Duration,
        window: Duration,
    ) -> Result<Self, TriesRefusal> {
        if deadline_per_try.is_zero() {
            return Err(TriesRefusal::ZeroDeadline);
        }
        if first_wait.is_zero() {
            return Err(TriesRefusal::ZeroFirstWait);
        }
        if longest_wait < first_wait {
            return Err(TriesRefusal::LongestWaitShorterThanFirst);
        }
        Ok(Self {
            deadline_per_try,
            first_wait,
            longest_wait,
            window,
        })
    }

    /// The wait after the given one: twice it, up to the longest wait.
    pub(crate) fn next_wait(&self, wait: Duration) -> Duration {
        wait.saturating_mul(2).min(self.longest_wait)
    }

    /// Behaviour rules B37.2, B37.4 and B39.8 (`BEHAVIOUR.md`): makes tries
    /// of the call until one is answered, and gives back that answer, or
    /// how many tries were made when none was.
    ///
    /// A try is answered when it gives `Some`. A try that gives `None`, or
    /// that has not given anything by the deadline per try, is tried again
    /// after the wait, unless that wait would end at or past the window,
    /// counted from when the first try began.
    pub(crate) async fn until_answered<T, Try>(
        &self,
        mut one_try: impl FnMut() -> Try,
    ) -> Result<T, u32>
    where
        Try: Future<Output = Option<T>>,
    {
        let first_try_began = tokio::time::Instant::now();
        let mut wait = self.first_wait;
        let mut tries: u32 = 0;
        loop {
            // A count at its most stays there rather than wrap or panic.
            tries = tries.saturating_add(1);
            if let Ok(Some(answer)) = tokio::time::timeout(self.deadline_per_try, one_try()).await {
                return Ok(answer);
            }
            let wait_ends = first_try_began.elapsed().saturating_add(wait);
            if wait_ends >= self.window {
                return Err(tries);
            }
            tokio::time::sleep(wait).await;
            wait = self.next_wait(wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_doubles_up_to_the_longest_without_overflowing() {
        let tries = Tries::new(
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::MAX,
            Duration::MAX,
        )
        .expect("tries");
        assert_eq!(
            tries.next_wait(Duration::from_secs(2)),
            Duration::from_secs(4)
        );
        assert_eq!(tries.next_wait(Duration::MAX), Duration::MAX);
        assert_eq!(
            Tries::DEFAULT.next_wait(Duration::from_secs(8)),
            Duration::from_secs(15)
        );
    }
}
