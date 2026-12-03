//! The rules of `spec/protocol.md`'s Durations and timestamps. The readers
//! refuse a value `duration.proto` or `timestamp.proto` holds invalid, which
//! prost-types' conversions normalize instead.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The seconds of the longest valid duration.
pub const MAX_SECONDS: i64 = 315_576_000_000;

/// The nanos of the longest valid duration, and of the latest valid timestamp.
pub const MAX_NANOS: i32 = 999_999_999;

/// 0001-01-01T00:00:00Z.
pub const MIN_TIMESTAMP_SECONDS: i64 = -62_135_596_800;

/// 9999-12-31T23:59:59Z.
pub const MAX_TIMESTAMP_SECONDS: i64 = 253_402_300_799;

/// Saturates at the longest valid duration.
#[must_use]
pub fn duration(duration: Duration) -> prost_types::Duration {
    match i64::try_from(duration.as_secs()) {
        Ok(seconds) if seconds <= MAX_SECONDS => prost_types::Duration {
            seconds,
            nanos: i32::try_from(duration.subsec_nanos()).unwrap_or(MAX_NANOS),
        },
        _ => prost_types::Duration {
            seconds: MAX_SECONDS,
            nanos: MAX_NANOS,
        },
    }
}

/// Refuses an invalid duration, and a negative one as its own error.
pub fn read_duration(duration: prost_types::Duration) -> Result<Duration, DurationError> {
    let prost_types::Duration { seconds, nanos } = duration;
    let valid = seconds.unsigned_abs() <= MAX_SECONDS.unsigned_abs()
        && nanos.unsigned_abs() <= MAX_NANOS.unsigned_abs()
        && (seconds == 0 || nanos == 0 || (seconds > 0) == (nanos > 0));
    if !valid {
        return Err(DurationError::Invalid(duration));
    }
    match (u64::try_from(seconds), u32::try_from(nanos)) {
        (Ok(seconds), Ok(nanos)) => Ok(Duration::new(seconds, nanos)),
        _ => Err(DurationError::Negative(duration)),
    }
}

/// Saturates at the earliest and latest valid timestamps.
#[must_use]
pub fn timestamp(at: SystemTime) -> prost_types::Timestamp {
    let earliest =
        UNIX_EPOCH.checked_sub(Duration::from_secs(MIN_TIMESTAMP_SECONDS.unsigned_abs()));
    let latest = UNIX_EPOCH.checked_add(Duration::new(
        MAX_TIMESTAMP_SECONDS.unsigned_abs(),
        MAX_NANOS.unsigned_abs(),
    ));
    let at = earliest.map_or(at, |earliest| at.max(earliest));
    let at = latest.map_or(at, |latest| at.min(latest));
    prost_types::Timestamp::from(at)
}

/// Refuses a timestamp out of range, one whose nanos lie outside 0 to
/// [`MAX_NANOS`], and one `SystemTime` cannot hold.
pub fn read_timestamp(timestamp: prost_types::Timestamp) -> Result<SystemTime, InvalidTimestamp> {
    let valid = (MIN_TIMESTAMP_SECONDS..=MAX_TIMESTAMP_SECONDS).contains(&timestamp.seconds)
        && (0..=MAX_NANOS).contains(&timestamp.nanos);
    valid
        .then(|| SystemTime::try_from(timestamp).ok())
        .flatten()
        .ok_or(InvalidTimestamp(timestamp))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurationError {
    Invalid(prost_types::Duration),
    Negative(prost_types::Duration),
}

impl fmt::Display for DurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(duration) => write!(
                f,
                "{} s and {} ns is not a valid duration",
                duration.seconds, duration.nanos
            ),
            Self::Negative(duration) => write!(
                f,
                "{} s and {} ns is negative",
                duration.seconds, duration.nanos
            ),
        }
    }
}

impl std::error::Error for DurationError {}

impl From<DurationError> for tonic::Status {
    fn from(error: DurationError) -> Self {
        Self::invalid_argument(error.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidTimestamp(pub prost_types::Timestamp);

impl fmt::Display for InvalidTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} s and {} ns is not a valid timestamp",
            self.0.seconds, self.0.nanos
        )
    }
}

impl std::error::Error for InvalidTimestamp {}

impl From<InvalidTimestamp> for tonic::Status {
    fn from(error: InvalidTimestamp) -> Self {
        Self::invalid_argument(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(seconds: i64, nanos: i32) -> prost_types::Duration {
        prost_types::Duration { seconds, nanos }
    }

    fn stamp(seconds: i64, nanos: i32) -> prost_types::Timestamp {
        prost_types::Timestamp { seconds, nanos }
    }

    #[test]
    fn a_duration_reaches_the_contract_and_back() {
        let wait = Duration::from_millis(1500);
        assert_eq!(duration(wait), raw(1, 500_000_000));
        assert_eq!(read_duration(duration(wait)), Ok(wait));
        assert_eq!(duration(Duration::ZERO), raw(0, 0));
        assert_eq!(read_duration(raw(0, 0)), Ok(Duration::ZERO));
    }

    #[test]
    fn a_writer_saturates_at_the_longest_valid_duration() {
        let longest = Duration::new(315_576_000_000, 999_999_999);
        assert_eq!(duration(Duration::MAX), raw(MAX_SECONDS, MAX_NANOS));
        assert_eq!(duration(longest), raw(MAX_SECONDS, MAX_NANOS));
        assert_eq!(
            duration(Duration::from_secs(315_576_000_001)),
            raw(MAX_SECONDS, MAX_NANOS)
        );
        assert_eq!(read_duration(duration(Duration::MAX)), Ok(longest));
    }

    #[test]
    fn a_reader_refuses_an_invalid_duration() {
        for invalid in [
            raw(1, -1),
            raw(-1, 1),
            raw(MAX_SECONDS + 1, 0),
            raw(-MAX_SECONDS - 1, 0),
            raw(0, 1_000_000_000),
            raw(0, -1_000_000_000),
            raw(i64::MIN, 0),
            raw(0, i32::MIN),
        ] {
            assert_eq!(
                read_duration(invalid),
                Err(DurationError::Invalid(invalid)),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn a_reader_tells_a_negative_duration_apart() {
        for negative in [
            raw(-1, 0),
            raw(0, -1),
            raw(-1, -1),
            raw(-MAX_SECONDS, -MAX_NANOS),
        ] {
            assert_eq!(
                read_duration(negative),
                Err(DurationError::Negative(negative)),
                "{negative:?}"
            );
        }
        let status = tonic::Status::from(DurationError::Negative(raw(-1, 0)));
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn a_timestamp_reaches_the_contract_and_back() {
        let at = UNIX_EPOCH + Duration::new(1_700_000_000, 5);
        assert_eq!(timestamp(at), stamp(1_700_000_000, 5));
        assert_eq!(read_timestamp(timestamp(at)), Ok(at));
        let before = UNIX_EPOCH - Duration::new(1, 250_000_000);
        assert_eq!(timestamp(before), stamp(-2, 750_000_000));
        assert_eq!(read_timestamp(timestamp(before)), Ok(before));
    }

    #[test]
    fn a_writer_saturates_at_the_valid_timestamps() {
        let far = Duration::from_secs(400_000_000_000);
        assert_eq!(
            timestamp(UNIX_EPOCH + far),
            stamp(MAX_TIMESTAMP_SECONDS, MAX_NANOS)
        );
        assert_eq!(timestamp(UNIX_EPOCH - far), stamp(MIN_TIMESTAMP_SECONDS, 0));
    }

    #[test]
    fn a_reader_refuses_an_invalid_timestamp() {
        for invalid in [
            stamp(MAX_TIMESTAMP_SECONDS + 1, 0),
            stamp(MIN_TIMESTAMP_SECONDS - 1, MAX_NANOS),
            stamp(0, -1),
            stamp(0, 1_000_000_000),
        ] {
            assert_eq!(
                read_timestamp(invalid),
                Err(InvalidTimestamp(invalid)),
                "{invalid:?}"
            );
        }
        assert!(read_timestamp(stamp(MAX_TIMESTAMP_SECONDS, MAX_NANOS)).is_ok());
        let status = tonic::Status::from(InvalidTimestamp(stamp(0, -1)));
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }
}
