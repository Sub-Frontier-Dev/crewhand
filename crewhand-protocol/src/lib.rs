//! The data that crewhand shares with the programs around it, as types: what a session file
//! holds, and the words that its records use. A program that starts workers, such as an
//! orchestrator, compiles against this crate, so a change of a format is a compile error there.
//!
//! The crate holds types and their serde forms and no logic of the harness. It depends on serde
//! alone.

// The limit of AGENTS.md for a function. clippy.toml holds the number. A test may be longer.
#![cfg_attr(not(test), deny(clippy::too_many_lines))]

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub mod config;
pub mod hooks;
pub mod run;
pub mod session;

/// Where the reasoning of a message is: a field of the message, or the thinking parts of its content.
/// The words are those of the setting `reasoning_field` and of the field `reasoningField` of a
/// session record.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningForm {
    ReasoningContent,
    Reasoning,
    ReasoningText,
    /// Parts of type `thinking` at the start of the content, the form of Mistral.
    Thinking,
}

impl ReasoningForm {
    /// The form that a word names, or none for an empty or unknown word.
    pub fn parse(word: &str) -> Option<ReasoningForm> {
        // An empty word names no form, as in the record of an answer without reasoning.
        ReasoningForm::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(word)).ok()
    }
}

/// Whether the requests of an agent counted the reasoning that went back with its earlier answers,
/// as the prompt tokens of the server show it. The words are those of the session records and of
/// the outcome of `crewhand run`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplayVerdict {
    /// Too few steps with enough reasoning to judge, or numbers that do not allow it.
    #[default]
    CannotTell,
    Counted,
    /// The server dropped the reasoning, so the model does not see what it thought before.
    NotCounted,
}

/// Why the model server did not serve a turn. The serde word is the `code` of the end of the turn
/// in the session file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Why {
    /// No answer in all tries: no connection, a stream that broke, 429 or 5xx. The same turn can
    /// work later.
    NoService,
    /// The server refused the request for reasons of the account: the key, the credit or the plan
    /// (401, 402, 403). Another try fails the same way until a person changes the account.
    Refused,
}

/// A value of outside data that counts as missing when it has another shape than `T`. One odd
/// field of a chunk or a record then loses only itself, not the rest.
#[derive(Debug)]
pub struct Lenient<T>(pub Option<T>);

impl<T> Default for Lenient<T> {
    fn default() -> Lenient<T> {
        Lenient(None)
    }
}

/// A value that is there is written as it is, so that a writer and a reader share one type.
impl<T: Serialize> Serialize for Lenient<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Lenient<T>, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // Another shape is a missing value, by the rule of this type.
        Ok(Lenient(T::deserialize(value).ok()))
    }
}

/// For `deserialize_with` on a field that stays an `Option<T>`: a value of another shape reads as none.
pub(crate) fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(deserializer: D) -> Result<Option<T>, D::Error> {
    Ok(Lenient::<T>::deserialize(deserializer)?.0)
}
