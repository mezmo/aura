//! The key that makes a start safe to send again, and how a keyed start is
//! tried until AURA answers it.

use std::str::FromStr;
use std::time::Duration;

use crate::error::{IdempotencyKeyError, StartRetryPolicyError};
use crate::tries::{Tries, TriesRefusal};

/// The most characters a key holds, as AURA reads one.
const LONGEST_KEY_CHARS: usize = 255;

/// The key AURA finds a start's run by when the start is sent again: 1 to
/// 255 visible ASCII characters, with no spaces. A start sent with the key
/// of a run AURA holds answers with that run and starts nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// A new random key: a version 4 UUID in its hyphenated form.
    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4().hyphenated().to_string())
    }

    /// The key as the value of `idempotency-key`.
    pub(crate) fn header_value(&self) -> http::HeaderValue {
        http::HeaderValue::from_str(&self.0)
            .expect("visible ASCII, which any header value can hold")
    }
}

impl FromStr for IdempotencyKey {
    type Err = IdempotencyKeyError;

    /// Behaviour rule B28, a start safe to send again (`BEHAVIOUR.md`).
    fn from_str(text: &str) -> Result<Self, IdempotencyKeyError> {
        let visible_ascii = text.bytes().all(|byte| byte.is_ascii_graphic());
        if text.is_empty() || text.len() > LONGEST_KEY_CHARS || !visible_ascii {
            return Err(IdempotencyKeyError);
        }
        Ok(Self(text.to_owned()))
    }
}

impl TryFrom<&str> for IdempotencyKey {
    type Error = IdempotencyKeyError;

    fn try_from(text: &str) -> Result<Self, IdempotencyKeyError> {
        text.parse()
    }
}

impl TryFrom<String> for IdempotencyKey {
    type Error = IdempotencyKeyError;

    fn try_from(text: String) -> Result<Self, IdempotencyKeyError> {
        text.parse()
    }
}

impl AsRef<str> for IdempotencyKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// The tries of a keyed start: the deadline each try is given, the first
/// and the longest wait between tries, and the window, counted from when
/// the first try began, that the tries begin in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StartRetryPolicy {
    tries: Tries,
}

impl StartRetryPolicy {
    /// A policy from, in order: the deadline each try is given, the wait
    /// after the first try that got no answer, the longest wait, and the
    /// window, since no try begins once the wait before it would end that
    /// long or more after the first try began.
    ///
    /// Behaviour rule B37, retrying a keyed start (`BEHAVIOUR.md`): refused
    /// as B37.6 says.
    pub fn new(
        deadline_per_try: Duration,
        first_wait: Duration,
        longest_wait: Duration,
        window: Duration,
    ) -> Result<Self, StartRetryPolicyError> {
        let tries =
            Tries::new(deadline_per_try, first_wait, longest_wait, window).map_err(|refusal| {
                match refusal {
                    TriesRefusal::ZeroDeadline => StartRetryPolicyError::ZeroDeadline,
                    TriesRefusal::ZeroFirstWait => StartRetryPolicyError::ZeroFirstWait,
                    TriesRefusal::LongestWaitShorterThanFirst => {
                        StartRetryPolicyError::LongestWaitShorterThanFirst
                    }
                }
            })?;
        Ok(Self { tries })
    }

    pub(crate) fn tries(&self) -> &Tries {
        &self.tries
    }
}

impl Default for StartRetryPolicy {
    /// Behaviour rule B37.5 (`BEHAVIOUR.md`).
    fn default() -> Self {
        Self {
            tries: Tries::DEFAULT,
        }
    }
}
