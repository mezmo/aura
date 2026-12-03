use std::time::Duration;

use backon::ExponentialBuilder;

/// Jitter lengthens each wait by up to its own length, so the steps stop at
/// half of `cap` and no wait passes `cap`.
pub(crate) fn backoff(first: Duration, cap: Duration) -> ExponentialBuilder {
    ExponentialBuilder::new()
        .with_min_delay(first)
        .with_max_delay(cap / 2)
        .with_jitter()
        .without_max_times()
}

#[cfg(test)]
mod tests {
    use backon::BackoffBuilder;

    use super::*;

    #[test]
    fn every_wait_falls_between_the_first_and_the_cap() {
        let first = Duration::from_secs(1);
        let cap = Duration::from_secs(60);
        let waits: Vec<_> = backoff(first, cap).build().take(20).collect();
        assert_eq!(waits.len(), 20, "the waits never run out");
        assert!(
            waits.iter().all(|wait| (first..=cap).contains(wait)),
            "{waits:?}"
        );
        assert!(waits[0] <= first * 2, "{waits:?}");
        assert!(waits[19] >= cap / 2, "{waits:?}");
    }
}
