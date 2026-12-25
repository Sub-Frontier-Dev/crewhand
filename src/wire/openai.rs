//! The chat completions API of OpenAI, the base of each wire format: the request body, the
//! messages in it, and the chunks of a stream or of a whole answer. A family of servers is a
//! [`Family`], one set of parameters of this base, in a file of its own. [`FAMILY`] is the API
//! itself, the default, which most servers speak.
//!
//! A server of this format sends the reasoning in one of the fields of [`ReasoningForm`]. The
//! reader also takes the content parts of Mistral (`mistral.rs`), so an answer marks the form that
//! its server used, and its reasoning goes back in that form unless a family or a setting names one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Answer, Broken, Collector, Lenient, Message, ReasoningForm, Request, Usage, mistral};
use crate::config::{Choice, Endpoint, MaxTokensField, Model, ReasoningHistory};

/// The parameters of a family of servers that speak this format. A setting of the endpoint or of
/// the model wins over each of them.
#[derive(Debug)]
pub(super) struct Family {
    /// Where the reasoning of earlier answers goes when the model names no form.
    pub(super) history: History,
    pub(super) store: Store,
    /// The thinking level to the word of `reasoning_effort`, when the model has no table. A level
    /// that the table does not hold sends no word. None sends each level as it is.
    pub(super) efforts: Option<&'static [(&'static str, &'static str)]>,
    /// The field of the output limit that the servers of the family read.
    pub(super) max_tokens_field: MaxTokensField,
    pub(super) unknown_fields: UnknownFields,
}

/// What the server of a family does with a field of the body that it does not know.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum UnknownFields {
    /// The servers of the family take it, or most of them do.
    Taken,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum History {
    /// In the form that each answer marked, and in `unmarked` for an answer that marked none.
    AsMarked { unmarked: ReasoningForm },
    /// In this form for each answer. The server refuses each other form.
    Only(ReasoningForm),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Store {
    /// Each request says `"store": false`, so that the server keeps no copy of the conversation.
    Sent,
    /// The server refuses the field, so the endpoint cannot ask for it.
    Refused,
}

/// The chat completions API itself.
pub(super) const FAMILY: Family = Family {
    history: History::AsMarked { unmarked: ReasoningForm::ReasoningContent },
    store: Store::Sent,
    efforts: None,
    max_tokens_field: MaxTokensField::MaxCompletionTokens,
    unknown_fields: UnknownFields::Taken,
};

/// Where the reasoning of the earlier answers goes in a request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Placement<'a> {
    /// In the form that each answer marked, and in `unmarked` for an answer that marked none.
    AsMarked {
        unmarked: ReasoningForm,
    },
    /// In each of these forms. `Config::check` lets `thinking` stand only alone.
    In(&'a [ReasoningForm]),
    Nowhere,
}

impl Placement<'_> {
    /// A form that the model names wins over the form of the family.
    fn of<'a>(family: &'a Family, model: &'a Model) -> Placement<'a> {
        match (model.reasoning_history, &model.reasoning_field, &family.history) {
            (ReasoningHistory::Drop, _, _) => Placement::Nowhere,
            (ReasoningHistory::Keep, Some(fields), _) => Placement::In(fields.as_slice()),
            (ReasoningHistory::Keep, None, History::Only(form)) => Placement::In(std::slice::from_ref(form)),
            (ReasoningHistory::Keep, None, History::AsMarked { unmarked }) => Placement::AsMarked { unmarked: *unmarked },
        }
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "<[Value]>::is_empty")]
    tools: &'a [Value],
    /// The output limit, in the field that `MaxTokensField` names. The other one stays out.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    /// The thinking budget under the name that the endpoint gives it, and the extra fields of the
    /// endpoint. They come last, so that an extra field replaces a field above with its name.
    #[serde(flatten)]
    more: serde_json::Map<String, Value>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// The body of a request to a server of `family`.
pub(super) fn body(request: &Request, family: &Family) -> Value {
    let (endpoint, model) = (request.endpoint, request.model);
    let most = request.max_tokens.or(model.max_tokens);
    let level = request.choice.effort.as_deref();
    let placement = Placement::of(family, model);
    let store = match (endpoint.send_store, family.store) {
        (Some(send), _) => send,
        (None, Store::Sent) => true,
        (None, Store::Refused) => false,
    };
    let mut more = serde_json::Map::new();
    if let (Some(level), Some(thinking)) = (level, &endpoint.thinking_budget)
        && let Some(budget) = thinking.by_effort.get(level).copied()
    {
        let budget = most.map_or(budget, |m| budget.min(m.saturating_sub(1024).max(1)));
        more.insert(thinking.field.clone(), json!(budget));
    }
    more.extend(endpoint.extra_body.clone());
    let (max_completion_tokens, max_tokens) = match model.max_tokens_field.unwrap_or(family.max_tokens_field) {
        MaxTokensField::MaxCompletionTokens => (most, None),
        MaxTokensField::MaxTokens => (None, most),
    };
    let body = Body {
        model: &request.choice.model,
        messages: request.messages.iter().map(|m| message(m, placement)).collect(),
        stream: true,
        stream_options: StreamOptions { include_usage: true },
        store: store.then_some(false),
        tools: request.tools,
        max_completion_tokens,
        max_tokens,
        reasoning_effort: level.and_then(|level| effort_word(family, model, level)),
        more,
    };
    serde_json::to_value(body).expect("a body of strings, numbers and JSON values serializes")
}

/// The names of the fields that a body of `family` can hold, from a body with each of them.
pub(super) fn own_fields(family: &Family) -> Vec<String> {
    let endpoint = Endpoint { send_store: Some(true), ..Endpoint::default() };
    let model = Model { max_tokens: Some(1), ..Model::default() };
    let choice = Choice { model: String::new(), effort: Some("high".into()) };
    let tools = [Value::Null];
    let mut body = body(&Request { endpoint: &endpoint, model: &model, choice: &choice, messages: &[], tools: &tools, max_tokens: None }, family);
    super::without_tool_calls(&mut body);
    body.as_object().map(|fields| fields.keys().cloned().collect()).unwrap_or_default()
}

/// The word of `reasoning_effort` for a thinking level. The table of the model wins over that of
/// the family, and in a table a word of null sends none.
fn effort_word<'a>(family: &Family, model: &'a Model, level: &'a str) -> Option<&'a str> {
    match (&model.efforts, family.efforts) {
        (Some(table), _) => table.get(level).and_then(Option::as_deref),
        (None, Some(table)) => table.iter().find(|(known, _)| *known == level).map(|(_, word)| *word),
        (None, None) => Some(level),
    }
}

/// The message as the default family sends it, with its reasoning in the form of its server.
pub(super) fn recorded(message: &Message) -> Value {
    let model = Model::default();
    let placement = Placement::of(&FAMILY, &model);
    serde_json::to_value(self::message(message, placement)).expect("a message of strings serializes")
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum WireMessage<'a> {
    System {
        content: &'a str,
    },
    User {
        content: UserContent<'a>,
    },
    Assistant {
        content: Option<AssistantContent<'a>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall<'a>>,
        /// The reasoning in its field, or nothing.
        #[serde(flatten)]
        reasoning: BTreeMap<ReasoningForm, &'a str>,
    },
    Tool {
        tool_call_id: &'a str,
        content: &'a str,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(&'a str),
    Parts(Vec<UserPart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrl<'a> },
}

#[derive(Serialize)]
struct ImageUrl<'a> {
    url: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AssistantContent<'a> {
    Text(&'a str),
    Parts(Vec<mistral::SentPart<'a>>),
}

#[derive(Serialize)]
struct ToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: CallKind,
    function: Function<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum CallKind {
    Function,
}

#[derive(Serialize)]
struct Function<'a> {
    name: &'a str,
    arguments: &'a str,
}

fn message<'a>(message: &'a Message, placement: Placement<'_>) -> WireMessage<'a> {
    match message {
        Message::System(text) => WireMessage::System { content: text },
        Message::User { text, images } if images.is_empty() => WireMessage::User { content: UserContent::Text(text) },
        Message::User { text, images } => {
            let images = images.iter().map(|url| UserPart::ImageUrl { image_url: ImageUrl { url } });
            WireMessage::User { content: UserContent::Parts(std::iter::once(UserPart::Text { text }).chain(images).collect()) }
        }
        Message::Assistant(answer) => assistant(answer, placement),
        Message::Tool { call_id, text } => WireMessage::Tool { tool_call_id: call_id, content: text },
    }
}

fn assistant<'a>(answer: &'a Answer, placement: Placement<'_>) -> WireMessage<'a> {
    let reasoning = answer.reasoning.as_ref().filter(|r| !r.text.is_empty());
    let marked: [ReasoningForm; 1];
    let (text, forms): (&str, &[ReasoningForm]) = match (reasoning, placement) {
        (None, _) | (Some(_), Placement::Nowhere) => ("", &[]),
        (Some(r), Placement::AsMarked { unmarked }) => {
            marked = [r.form.unwrap_or(unmarked)];
            (r.text.as_str(), &marked)
        }
        (Some(r), Placement::In(forms)) => (r.text.as_str(), forms),
    };
    let tool_calls = answer.calls.iter().map(|c| ToolCall { id: &c.id, kind: CallKind::Function, function: Function { name: &c.name, arguments: &c.arguments } }).collect();
    if forms.contains(&ReasoningForm::Thinking) {
        let content = Some(AssistantContent::Parts(mistral::content(text, &answer.text)));
        return WireMessage::Assistant { content, tool_calls, reasoning: BTreeMap::new() };
    }
    // Next to tool calls, an empty text is null, as most chat templates expect it. Without a call,
    // an empty text stays a text: strict servers refuse a message that has neither, such as an
    // answer of thoughts alone, and then each later request of the session fails.
    let content = (!answer.text.is_empty() || answer.calls.is_empty()).then_some(AssistantContent::Text(&answer.text));
    WireMessage::Assistant { content, tool_calls, reasoning: forms.iter().map(|form| (*form, text)).collect() }
}

/// One event of a stream, or a whole answer.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Chunk {
    choices: Lenient<Vec<Lenient<ChunkChoice>>>,
    usage: Lenient<RawUsage>,
    error: Lenient<Map<String, Value>>,
    model: Lenient<String>,
    /// A router such as OpenRouter names the provider that served the answer.
    provider: Lenient<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChunkChoice {
    /// A stream sends a delta, a whole answer a message of the same shape.
    delta: Lenient<Delta>,
    message: Lenient<Delta>,
    finish_reason: Lenient<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Delta {
    content: Lenient<Content>,
    reasoning_content: Lenient<String>,
    reasoning: Lenient<String>,
    reasoning_text: Lenient<String>,
    tool_calls: Lenient<Vec<Lenient<CallDelta>>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Lenient<mistral::Part>>),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CallDelta {
    index: Lenient<u64>,
    id: Lenient<String>,
    function: Lenient<FunctionDelta>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FunctionDelta {
    name: Lenient<String>,
    arguments: Lenient<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawUsage {
    prompt_tokens: Lenient<u64>,
    completion_tokens: Lenient<u64>,
    prompt_tokens_details: Lenient<PromptDetails>,
    /// The name of DeepSeek for the cached tokens.
    prompt_cache_hit_tokens: Lenient<u64>,
    cached_tokens: Lenient<u64>,
    completion_tokens_details: Lenient<CompletionDetails>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PromptDetails {
    cached_tokens: Lenient<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CompletionDetails {
    reasoning_tokens: Lenient<u64>,
}

impl RawUsage {
    fn generic(self) -> Usage {
        let prompt = self.prompt_tokens.0.unwrap_or(0);
        let cached = self.prompt_tokens_details.0.and_then(|d| d.cached_tokens.0).or(self.prompt_cache_hit_tokens.0).or(self.cached_tokens.0).unwrap_or(0);
        let output = self.completion_tokens.0.unwrap_or(0);
        // Some servers count the reasoning on top of completion_tokens. The part is never more than the whole.
        let reasoning = self.completion_tokens_details.0.and_then(|d| d.reasoning_tokens.0).map(|n| n.min(output));
        Usage { input: prompt.saturating_sub(cached), output, cached, reasoning }
    }
}

impl Chunk {
    /// The error that the server sent in place of an answer.
    pub(crate) fn error(&self) -> Option<Value> {
        self.error.0.clone().map(Value::Object)
    }

    /// The `message` of the error that the server sent.
    pub(crate) fn error_message(&self) -> Option<String> {
        self.error.0.as_ref()?.get("message")?.as_str().map(str::to_string)
    }

    pub(super) fn read_into(self, collector: &mut Collector) -> Result<(), Broken> {
        collector.served(self.model.0, self.provider.0);
        if let Some(usage) = self.usage.0 {
            collector.reply.usage = usage.generic();
        }
        let Some(choice) = self.choices.0.and_then(|choices| choices.into_iter().next()).and_then(|first| first.0) else { return Ok(()) };
        if let Some(delta) = choice.delta.0.or(choice.message.0) {
            delta.read_into(collector)?;
        }
        if let Some(finish) = choice.finish_reason.0 {
            collector.reply.finish = finish;
        }
        Ok(())
    }
}

impl Delta {
    fn read_into(self, collector: &mut Collector) -> Result<(), Broken> {
        let fields = [(ReasoningForm::ReasoningContent, self.reasoning_content), (ReasoningForm::Reasoning, self.reasoning), (ReasoningForm::ReasoningText, self.reasoning_text)];
        if let Some((form, text)) = fields.into_iter().find_map(|(form, text)| Some((form, text.0?))) {
            collector.reasoning(&text, form);
        }
        match self.content.0 {
            Some(Content::Text(text)) => collector.reply.text.push_str(&text),
            Some(Content::Parts(parts)) => parts.into_iter().filter_map(|part| part.0).for_each(|part| part.read_into(collector)),
            None => {}
        }
        for call in self.tool_calls.0.into_iter().flatten() {
            let call = call.0.unwrap_or_default();
            let function = call.function.0.unwrap_or_default();
            // An index that the computer cannot count to is past every limit.
            let index = call.index.0.map(|i| usize::try_from(i).unwrap_or(usize::MAX));
            collector.call(index, call.id.0, function.name.0, function.arguments.0)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
