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

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

pub(crate) use crewhand_protocol::config::ReasoningFields;
pub(crate) use crewhand_protocol::{Lenient, ReasoningForm};

use crate::config::{Choice, Endpoint, Model, ReasoningHistory};

pub(crate) use openai::Chunk;

pub(crate) use crewhand_protocol::config::Wire;

fn family(wire: Wire) -> &'static openai::Family {
    match wire {
        Wire::OpenAi => &openai::FAMILY,
        Wire::Mistral => &mistral::FAMILY,
        Wire::DeepSeek => &deepseek::FAMILY,
        Wire::Qwen => &qwen::FAMILY,
        Wire::Glm => &glm::FAMILY,
    }
}

/// Refuses a form for the reasoning of earlier answers that the server of this family refuses, and
/// a list of forms that would send one reasoning twice in one place or in the content and a field.
pub(crate) fn check_reasoning_field(wire: Wire, reasoning_field: Option<&ReasoningFields>) -> Result<()> {
    let forms = reasoning_field.map_or(&[][..], ReasoningFields::as_slice);
    if reasoning_field.is_some() && forms.is_empty() {
        bail!("reasoning_field is an empty list. Name one form or more, or remove it");
    }
    for (n, form) in forms.iter().enumerate() {
        if forms.iter().take(n).any(|earlier| earlier == form) {
            bail!("reasoning_field names {} twice. Name each form once", word(form));
        }
    }
    if forms.len() > 1 && forms.contains(&ReasoningForm::Thinking) {
        bail!("reasoning_field lists thinking with a field, so the reasoning would go into the content and into a field. Use thinking alone, or only fields");
    }
    if let openai::History::Only(only) = family(wire).history
        && forms.iter().any(|form| *form != only)
    {
        bail!("the wire format {} takes reasoning only as {}, and its server refuses another form. Remove reasoning_field, or set it to {}", word(wire), word(only), word(only));
    }
    Ok(())
}

/// Refuses a body field of `session_body_fields` that would replace a field of the body, that is
/// named twice, or that the server of the family refuses as a field that it does not know.
pub(crate) fn check_session_fields(endpoint: &Endpoint) -> Result<()> {
    let fields = &endpoint.session_body_fields;
    if let (openai::UnknownFields::Refused, Some(first)) = (family(endpoint.wire).unknown_fields, fields.first()) {
        bail!("the server of the wire format {} refuses a field that it does not know, such as {first}. Remove session_body_fields", word(endpoint.wire));
    }
    let own = openai::own_fields(family(endpoint.wire));
    for (n, field) in fields.iter().enumerate() {
        if field.trim().is_empty() {
            bail!("an empty name. Name a field of the request body");
        }
        if fields.iter().take(n).any(|earlier| earlier == field) {
            bail!("{field} stands twice. Name each field once");
        }
        if own.contains(field) || endpoint.extra_body.contains_key(field) || endpoint.thinking_budget.as_ref().is_some_and(|t| &t.field == field) {
            bail!("{field} is a field that the request body already uses. Name another field");
        }
    }
    Ok(())
}

/// Refuses the field `store` for a family whose server refuses it.
pub(crate) fn check_send_store(wire: Wire, send_store: Option<bool>) -> Result<()> {
    match (family(wire).store, send_store) {
        (openai::Store::Refused, Some(true)) => bail!("the server of the wire format {} refuses the field store. Remove send_store, or set it to false", word(wire)),
        (openai::Store::Sent | openai::Store::Refused, _) => Ok(()),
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

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Usage {
    /// Prompt tokens that were not read from the cache.
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    /// The part of `output` that the server counts as reasoning. None when the server does not say.
    pub reasoning: Option<u64>,
}

impl Usage {
    /// All tokens of the prompt, the part of the context window that the request used.
    pub(crate) fn prompt(&self) -> u64 {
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
/// it chose. Each is None when the server does not name it. `headers` holds the headers of the
/// answer that the endpoint names in `record_headers`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Served {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub headers: BTreeMap<String, String>,
}

/// The finish reason of an answer that the length limit of the model cut.
pub(crate) fn cut_at_limit(finish: &str) -> bool {
    finish == "length"
}

impl Reply {
    pub(crate) fn cut_at_limit(&self) -> bool {
        cut_at_limit(&self.finish)
    }

    /// The server stopped the answer because its filter judged the content, not because the model ended it.
    pub(crate) fn stopped_by_filter(&self) -> bool {
        self.finish == "content_filter"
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
        openai::body(self, family(self.endpoint.wire))
    }

    /// What `body`, the body of this request, sent, for the measure of the replay of reasoning.
    pub(crate) fn sent(&self, body: &Value) -> Sent {
        let plain = Model { reasoning_history: ReasoningHistory::Drop, ..self.model.clone() };
        let plain_bytes = Request { model: &plain, ..*self }.body().to_string().len();
        Sent { plain_bytes: u64::try_from(plain_bytes).unwrap_or(u64::MAX), reasoning: body.to_string().len() != plain_bytes }
    }
}

/// The size of a request body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sent {
    /// The bytes of the body without the reasoning of the earlier answers.
    pub plain_bytes: u64,
    /// The body held reasoning of earlier answers.
    pub reasoning: bool,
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
