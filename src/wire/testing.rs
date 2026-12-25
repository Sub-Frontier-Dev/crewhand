//! What the tests of the families share: one generic conversation, the body of a request for it,
//! and the read of a stream.

use serde_json::Value;

use super::{Answer, Call, Collector, Message, Reasoning, ReasoningForm, Reply, Request, Wire};
use crate::config::{Choice, Endpoint, Model};

pub(super) fn read(chunks: &[Value]) -> Reply {
    let mut collector = Collector::default();
    for chunk in chunks {
        collector.add(serde_json::from_value(chunk.clone()).unwrap()).unwrap();
    }
    collector.finish()
}

pub(super) fn answer(text: &str, reasoning: Option<(&str, Option<ReasoningForm>)>, calls: Vec<Call>) -> Message {
    let reasoning = reasoning.map(|(text, form)| Reasoning { text: text.into(), form });
    Message::Assistant(Answer { text: text.into(), reasoning, calls })
}

pub(super) fn read_a() -> Call {
    Call { id: "c1".into(), name: "read".into(), arguments: r#"{"file_path": "a.txt"}"#.into() }
}

/// A conversation with reasoning in each form: marked `reasoning`, marked none, and marked
/// `reasoning_content`.
pub(super) fn conversation() -> Vec<Message> {
    vec![
        Message::System("Be brief.".into()),
        Message::user("Read a.txt."),
        answer("", Some(("I read it.", Some(ReasoningForm::Reasoning))), vec![read_a()]),
        Message::Tool { call_id: "c1".into(), text: "1: hello".into() },
        answer("It says hello.", Some(("Done.", None)), Vec::new()),
        answer("Yes.", Some(("Sure.", Some(ReasoningForm::ReasoningContent))), Vec::new()),
    ]
}

/// The body for `messages` to `endpoint`, with the thinking level `effort`.
pub(super) fn body(endpoint: &Endpoint, model: &Model, effort: Option<&str>, messages: &[Message]) -> Value {
    let choice = Choice { model: "m".into(), effort: effort.map(str::to_string) };
    let model = Model { id: "m".into(), ..model.clone() };
    Request { endpoint, model: &model, choice: &choice, messages, tools: &[], max_tokens: None }.body()
}

pub(super) fn endpoint(wire: Wire) -> Endpoint {
    Endpoint { wire, ..Endpoint::default() }
}

/// The effort word that the body for the level gives, or none.
pub(super) fn effort(wire: Wire, model: &Model, level: &str) -> Option<Value> {
    body(&endpoint(wire), model, Some(level), &[]).get("reasoning_effort").cloned()
}

/// A model whose own table maps `max` to `high`.
pub(super) fn own_table() -> Model {
    Model { efforts: Some([("max".to_string(), Some("high".to_string()))].into_iter().collect()), ..Model::default() }
}
