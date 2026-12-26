//! What the tests of the families share: one generic conversation, the body of a request for it,
//! and the read of a stream.

use serde_json::{Value, json};

use super::{Answer, Call, Collector, Message, Reasoning, ReasoningForm, Reply, Request, Wire};
use crate::config::{Choice, Endpoint, Model, ReasoningHistory};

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
fn effort(wire: Wire, model: &Model, level: &str) -> Option<String> {
    body(&endpoint(wire), model, Some(level), &[]).get("reasoning_effort").map(|word| word.as_str().unwrap().to_string())
}

/// What holds for each family whose servers take the reasoning in a field of the message. `words` are
/// its effort words for low, medium, high, xhigh and max.
pub(super) fn check_family(wire: Wire, words: [&str; 5]) {
    let endpoint = endpoint(wire);
    let sent = |model: &Model| body(&endpoint, model, None, &conversation())["messages"].clone();
    let expected = json!({
        "model": "m",
        "stream": true,
        "stream_options": {"include_usage": true},
        "store": false,
        "reasoning_effort": words[4],
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": "Read a.txt."},
            {"role": "assistant", "content": null, "reasoning": "I read it.",
             "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\": \"a.txt\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "1: hello"},
            {"role": "assistant", "content": "It says hello.", "reasoning_content": "Done."},
            {"role": "assistant", "content": "Yes.", "reasoning_content": "Sure."},
        ],
    });
    assert_eq!(body(&endpoint, &Model::default(), Some("max"), &conversation()), expected, "each reasoning in the form of its answer, and reasoning_content for none");

    let levels = ["low", "medium", "high", "xhigh", "max"].map(|level| effort(wire, &Model::default(), level));
    assert_eq!(levels, words.map(|word| Some(word.to_string())));
    for level in ["off", "none", "extreme"] {
        assert_eq!(effort(wire, &Model::default(), level), None, "{level}");
    }
    let table = Model { efforts: Some([("max".to_string(), Some("high".to_string()))].into_iter().collect()), ..Model::default() };
    assert_eq!(effort(wire, &table, "max").as_deref(), Some("high"), "the table of the model wins");

    for (form, field, other) in [(ReasoningForm::Reasoning, "reasoning", "reasoning_content"), (ReasoningForm::ReasoningContent, "reasoning_content", "reasoning")] {
        let messages = sent(&Model { reasoning_field: Some(form.into()), ..Model::default() });
        for (place, text) in [(2, "I read it."), (4, "Done."), (5, "Sure.")] {
            assert_eq!((&messages[place][field], messages[place].get(other)), (&json!(text), None), "a named field wins over the marked form");
        }
    }
    let dropped = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() });
    assert_eq!(dropped[5], json!({"role": "assistant", "content": "Yes."}));
    let quiet = Endpoint { send_store: Some(false), ..endpoint };
    assert!(body(&quiet, &Model::default(), None, &[]).get("store").is_none());
}
