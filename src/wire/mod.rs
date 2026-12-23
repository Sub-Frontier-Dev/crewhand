//! The wire formats of the model servers. This module owns what a request body and an answer of a
//! server hold, and it is the only one that knows a family of servers. The agent loop, the
//! compaction and the session work with the generic form of this module: [`Message`], [`Answer`]
//! and [`Reply`]. A family maps that form to the JSON of its server and back. `llm.rs` sends the
//! body and gives each chunk of the answer to a [`Collector`].
//!
//! The setting `wire` of an endpoint chooses the family. Each answer marks the form of its
//! reasoning too, so the default format sends it back in that form without a setting.
//!
//! - `openai.rs`: the chat completions API, the base of each family and the default family. Its
//!   request body, its messages, its chunks, and the parameters of a family.
//! - `mistral.rs`: the family of Mistral, and its content parts, with the reasoning in parts of
//!   type `thinking`.
//! - `deepseek.rs`, `qwen.rs`, `glm.rs`: the families of DeepSeek, Qwen and GLM.

mod deepseek;
mod glm;
mod mistral;
mod openai;
mod qwen;
#[cfg(test)]
mod testing;

use anyhow::{Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::config::{Choice, Endpoint, Model};

pub(crate) use openai::Chunk;

/// The family of a model server: the form of its request body and of its answers.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    /// The chat completions API of OpenAI, which most servers speak.
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    /// The API of Mistral: no field `store`, and reasoning only as thinking parts.
    Mistral,
    /// DeepSeek: the reasoning of earlier answers in `reasoning_content`.
    DeepSeek,
    /// The Qwen models.
    Qwen,
    /// The GLM models of Z.ai.
    Glm,
}

impl Wire {
    fn family(self) -> &'static openai::Family {
        match self {
            Wire::OpenAi => &openai::FAMILY,
            Wire::Mistral => &mistral::FAMILY,
            Wire::DeepSeek => &deepseek::FAMILY,
            Wire::Qwen => &qwen::FAMILY,
            Wire::Glm => &glm::FAMILY,
        }
    }

    /// Refuses a form for the reasoning of earlier answers that the server of this family refuses.
    pub fn check_reasoning_field(self, reasoning_field: Option<ReasoningForm>) -> Result<()> {
        match (self.family().history, reasoning_field) {
            (openai::History::Only(only), Some(form)) if form != only => {
                bail!(
                    "the wire format {} takes reasoning only as {}, and its server refuses another form. Remove reasoning_field, or set it to {}",
                    word(self),
                    word(only),
                    word(only)
                )
            }
            (openai::History::AsMarked { .. } | openai::History::Only(_), _) => Ok(()),
        }
    }

    /// Refuses the field `store` for a family whose server refuses it.
    pub fn check_send_store(self, send_store: Option<bool>) -> Result<()> {
        match (self.family().store, send_store) {
            (openai::Store::Refused, Some(true)) => bail!("the server of the wire format {} refuses the field store. Remove send_store, or set it to false", word(self)),
            (openai::Store::Sent | openai::Store::Refused, _) => Ok(()),
        }
    }
}

/// The word of a value in the config and the session, from serde.
fn word(value: impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        other => format!("{other:?}"),
    }
}

/// One message of a conversation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Message {
    System(String),
    /// A message in the user role. Each image is a data URL, and it follows the text.
    User {
        text: String,
        images: Vec<String>,
    },
    Assistant(Answer),
    Tool {
        call_id: String,
        text: String,
    },
}

impl Message {
    pub(crate) fn user(text: impl Into<String>) -> Message {
        Message::User { text: text.into(), images: Vec::new() }
    }

    /// The message as the default format sends it, with its reasoning in the form that its server
    /// used. The compaction measures this text.
    pub(crate) fn json(&self) -> Value {
        openai::recorded(self)
    }
}

/// An answer of the model, as it goes back to the server in later requests.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Answer {
    pub text: String,
    pub reasoning: Option<Reasoning>,
    pub calls: Vec<Call>,
}

impl Answer {
    /// The answer of `reply`, with the calls and the arguments that go back to the server.
    pub(crate) fn of(reply: &Reply, arguments: &[String]) -> Answer {
        let calls = reply.calls.iter().zip(arguments).map(|(call, arguments)| Call { arguments: arguments.clone(), ..call.clone() }).collect();
        Answer { text: reply.text.clone(), reasoning: Reasoning::of(&reply.reasoning, reply.reasoning_form), calls }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Reasoning {
    pub text: String,
    /// The form that the server used, or none when the answer marked none, such as the record of
    /// an older session. It goes back in the same form, unless the family or the model names one.
    pub form: Option<ReasoningForm>,
}

impl Reasoning {
    /// The reasoning of a text, or none for an empty one.
    pub(crate) fn of(text: &str, form: Option<ReasoningForm>) -> Option<Reasoning> {
        (!text.is_empty()).then(|| Reasoning { text: text.to_string(), form })
    }
}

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

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    /// Prompt tokens that were not read from the cache.
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    /// The part of `output` that the server counts as reasoning. None when the server does not say.
    pub reasoning: Option<u64>,
}

impl Usage {
    /// All tokens of the prompt, the part of the context window that the request used.
    pub fn prompt(&self) -> u64 {
        self.input + self.cached
    }
}

/// One answer of the server, read from its stream or from its whole body.
#[derive(Clone, Debug, Default)]
pub(crate) struct Reply {
    pub reasoning: String,
    /// The form that the server used for the reasoning. None when it used none.
    pub reasoning_form: Option<ReasoningForm>,
    pub text: String,
    pub calls: Vec<Call>,
    pub finish: String,
    pub usage: Usage,
    pub served: Served,
}

/// The model and the provider that the server names in its answer. A server often names the full
/// name of the model that an alias of the request stands for, and a router names the provider that
/// it chose. Each is None when the server does not name it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Served {
    pub model: Option<String>,
    pub provider: Option<String>,
}

impl Reply {
    pub(crate) fn cut_at_limit(&self) -> bool {
        self.finish == "length"
    }
}

/// What a request asks, before a format puts it into a body.
pub(crate) struct Request<'a> {
    pub endpoint: &'a Endpoint,
    pub model: &'a Model,
    pub choice: &'a Choice,
    pub messages: &'a [Message],
    pub tools: &'a [Value],
    /// The most tokens of the answer, in place of the limit of the model.
    pub max_tokens: Option<u64>,
}

impl Request<'_> {
    /// The body in the wire format of the endpoint.
    pub(crate) fn body(&self) -> Value {
        openai::body(self, self.endpoint.wire.family())
    }
}

/// A body that asks for an answer without tool calls.
pub(crate) fn without_tool_calls(body: &mut Value) {
    body["tool_choice"] = json!("none");
}

/// The most tool calls of one answer. The index of a call comes from the server, and each index
/// up to the highest one takes a place in the answer, so the server must not choose it freely.
pub(crate) const MOST_CALLS: usize = 256;

/// An answer that the collector does not take, because it breaks a limit of the harness.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Broken {
    /// A tool call at a place past `MOST_CALLS`.
    CallIndex(usize),
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Broken::CallIndex(index) => write!(f, "it has a tool call with the index {index}, and an answer has at most {MOST_CALLS} tool calls"),
        }
    }
}

/// The answer that the chunks of a stream make, one after the other.
#[derive(Default)]
pub(crate) struct Collector {
    reply: Reply,
}

impl Collector {
    /// Takes one chunk. After an error the answer is not complete, and the request has failed.
    pub(crate) fn add(&mut self, chunk: Chunk) -> Result<(), Broken> {
        chunk.read_into(self)
    }

    fn reasoning(&mut self, text: &str, form: ReasoningForm) {
        self.reply.reasoning.push_str(text);
        self.reply.reasoning_form.get_or_insert(form);
    }

    /// Each chunk of a stream names the same model and provider, so the first name stays. An empty
    /// name names nothing.
    fn served(&mut self, model: Option<String>, provider: Option<String>) {
        let served = &mut self.reply.served;
        for (slot, name) in [(&mut served.model, model), (&mut served.provider, provider)] {
            if slot.is_none() {
                *slot = name.filter(|n| !n.trim().is_empty());
            }
        }
    }

    /// A part of the call at `index`. A server that gives no index sends each call whole.
    fn call(&mut self, index: Option<usize>, id: Option<String>, name: Option<String>, arguments: Option<String>) -> Result<(), Broken> {
        let index = index.unwrap_or(self.reply.calls.len());
        if index >= MOST_CALLS {
            return Err(Broken::CallIndex(index));
        }
        if self.reply.calls.len() <= index {
            self.reply.calls.resize_with(index + 1, Call::default);
        }
        let Some(slot) = self.reply.calls.get_mut(index) else { return Ok(()) };
        if let Some(id) = id {
            slot.id = id;
        }
        slot.name.push_str(name.as_deref().unwrap_or_default());
        slot.arguments.push_str(arguments.as_deref().unwrap_or_default());
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Reply {
        self.reply.calls.retain(|c| !c.name.is_empty());
        for (n, call) in self.reply.calls.iter_mut().enumerate() {
            if call.id.is_empty() {
                call.id = format!("call_{}_{n}", uuid::Uuid::new_v4().simple());
            }
        }
        self.reply
    }
}

/// A value of outside data that counts as missing when it has another shape than `T`. One odd
/// field of a chunk or a record then loses only itself, not the rest.
#[derive(Debug)]
pub(crate) struct Lenient<T>(pub Option<T>);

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
