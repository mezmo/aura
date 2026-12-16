//! Labels: `key:value` pairs a program puts on a run and reads back.

use std::fmt;
use std::str::FromStr;

use crate::error::{LabelKeyError, LabelValueError, LabelsError};

/// A label's key: header text with no `:` or `,`, not empty, no space at
/// either end.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelKey(String);

/// A label's value: header text with no `,` and no space at either end. It
/// may be empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelValue(String);

impl TryFrom<String> for LabelKey {
    type Error = LabelKeyError;

    /// Behaviour rule B5, labels refused, never cut (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, LabelKeyError> {
        if text.is_empty() {
            return Err(LabelKeyError::Empty);
        }
        if let Some(refused) = character_refused(&text, &[':', ',']) {
            return Err(LabelKeyError::Character(refused));
        }
        if has_space_at_an_end(&text) {
            return Err(LabelKeyError::SpaceAtEnd);
        }
        Ok(Self(text))
    }
}

impl TryFrom<String> for LabelValue {
    type Error = LabelValueError;

    /// Behaviour rule B5, labels refused, never cut (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, LabelValueError> {
        if let Some(refused) = character_refused(&text, &[',']) {
            return Err(LabelValueError::Character(refused));
        }
        if has_space_at_an_end(&text) {
            return Err(LabelValueError::SpaceAtEnd);
        }
        Ok(Self(text))
    }
}

/// The first character of a label's key or value that the header cannot
/// carry: one of the given separators, or anything but visible ASCII and
/// the space.
fn character_refused(text: &str, separators: &[char]) -> Option<char> {
    text.chars().find(|character| {
        separators.contains(character) || !(character.is_ascii_graphic() || *character == ' ')
    })
}

/// Whether the text has a space at either end, which AURA trims off a key
/// or a value as it reads the header.
fn has_space_at_an_end(text: &str) -> bool {
    text.starts_with(' ') || text.ends_with(' ')
}

impl FromStr for LabelKey {
    type Err = LabelKeyError;

    fn from_str(text: &str) -> Result<Self, LabelKeyError> {
        Self::try_from(text.to_owned())
    }
}

impl FromStr for LabelValue {
    type Err = LabelValueError;

    fn from_str(text: &str) -> Result<Self, LabelValueError> {
        Self::try_from(text.to_owned())
    }
}

impl AsRef<str> for LabelKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for LabelValue {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LabelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for LabelValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A run's labels: at most [`Labels::MAX_PAIRS`] pairs, no key twice, in
/// the order they were added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Labels {
    pairs: Vec<(LabelKey, LabelValue)>,
}

impl Labels {
    /// The most pairs AURA takes on one start.
    pub const MAX_PAIRS: usize = 16;

    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a pair, or refuses it and leaves the labels as they were.
    ///
    /// Behaviour rule B5, labels refused, never cut (`BEHAVIOUR.md`).
    pub fn insert(&mut self, key: LabelKey, value: LabelValue) -> Result<(), LabelsError> {
        if self.get(&key).is_some() {
            return Err(LabelsError::DuplicateKey(key));
        }
        if self.pairs.len() >= Self::MAX_PAIRS {
            return Err(LabelsError::TooMany);
        }
        self.pairs.push((key, value));
        Ok(())
    }

    /// These labels with one more pair.
    pub fn with(mut self, key: LabelKey, value: LabelValue) -> Result<Self, LabelsError> {
        self.insert(key, value)?;
        Ok(self)
    }

    pub fn get(&self, key: &LabelKey) -> Option<&LabelValue> {
        self.pairs
            .iter()
            .find(|(pair_key, _)| pair_key == key)
            .map(|(_, value)| value)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&LabelKey, &LabelValue)> {
        self.pairs.iter().map(|(key, value)| (key, value))
    }

    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// The `x-aura-metadata` value, or `None` for no labels.
    ///
    /// Behaviour rule B5, labels refused, never cut (`BEHAVIOUR.md`).
    pub(crate) fn header_value(&self) -> Option<http::HeaderValue> {
        let value = http::HeaderValue::try_from(self.header_text()?)
            .expect("label keys and values are visible ASCII and spaces");
        Some(value)
    }

    /// The pairs as the `x-aura-metadata` header carries them, `key:value`
    /// joined by commas, or `None` for no labels.
    pub(crate) fn header_text(&self) -> Option<String> {
        if self.pairs.is_empty() {
            return None;
        }
        let pairs: Vec<String> = self
            .pairs
            .iter()
            .map(|(key, value)| format!("{key}:{value}"))
            .collect();
        Some(pairs.join(","))
    }
}
