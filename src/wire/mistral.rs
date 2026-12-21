//! The content parts of Mistral. When the model reasons, the content of a message is a list of
//! parts. A part of type `thinking` holds the reasoning as a list of text parts, and a part of type
//! `text` holds words of the answer. A stream sends the thinking as lists of one thinking part, then
//! one list with the last thinking part and the first text part, then plain strings.

use serde::{Deserialize, Serialize};

use super::{Collector, Lenient, ReasoningForm};

/// A part of the content of a message, as a server sends it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Part {
    Text {
        #[serde(default)]
        text: Lenient<String>,
    },
    Thinking {
        #[serde(default)]
        thinking: Lenient<Vec<Lenient<ThinkingText>>>,
    },
}

/// A piece of the thinking. Its type is `text`, and the text is what counts.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct ThinkingText {
    text: Lenient<String>,
}

impl Part {
    pub(super) fn read_into(self, collector: &mut Collector) {
        match self {
            Part::Text { text } => collector.reply.text.push_str(text.0.as_deref().unwrap_or_default()),
            Part::Thinking { thinking } => {
                let text: String = thinking.0.into_iter().flatten().filter_map(|t| t.0?.text.0).collect();
                collector.reasoning(&text, ReasoningForm::Thinking);
            }
        }
    }
}

/// A part of the content of a message, as crewhand sends it.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum SentPart<'a> {
    Text { text: &'a str },
    Thinking { thinking: Vec<SentPart<'a>> },
}

/// The content of an answer with its reasoning: one thinking part, then the text if there is one.
pub(super) fn content<'a>(thinking: &'a str, text: &'a str) -> Vec<SentPart<'a>> {
    let mut parts = vec![SentPart::Thinking { thinking: vec![SentPart::Text { text: thinking }] }];
    if !text.is_empty() {
        parts.push(SentPart::Text { text });
    }
    parts
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::config::{Choice, Endpoint, Model, ReasoningHistory};
    use crate::wire::{Answer, Call, Collector, Message, Reasoning, ReasoningForm, Reply, Request};

    fn read(chunks: &[Value]) -> Reply {
        let mut collector = Collector::default();
        for chunk in chunks {
            collector.add(serde_json::from_value(chunk.clone()).unwrap());
        }
        collector.finish()
    }

    fn thinking(text: &str) -> Value {
        json!({"type": "thinking", "thinking": [{"type": "text", "text": text}]})
    }

    fn delta(content: Value) -> Value {
        json!({"choices": [{"index": 0, "delta": {"content": content}}]})
    }

    fn answer(text: &str, reasoning: Option<(&str, ReasoningForm)>, calls: Vec<Call>) -> Message {
        let reasoning = reasoning.map(|(text, form)| Reasoning { text: text.into(), form });
        Message::Assistant(Answer { text: text.into(), reasoning, calls })
    }

    fn sent(model: &Model, messages: &[Message]) -> Vec<Value> {
        let request = Request { endpoint: &Endpoint::default(), model, choice: &Choice::default(), messages, tools: &[], max_tokens: None };
        request.body()["messages"].as_array().unwrap().clone()
    }

    #[test]
    fn the_text_parts_of_a_content_list_belong_to_the_answer() {
        let streamed = read(&[
            delta(json!("")),
            delta(json!([thinking("I check the product.")])),
            delta(json!([thinking(" Done."), {"type": "text", "text": "Status:"}])),
            delta(json!(" done\n")),
            delta(json!([{"type": "text", "text": "Not done: "}, {"type": "text", "text": "none"}])),
        ]);
        assert_eq!(streamed.text, "Status: done\nNot done: none", "no thinking in the answer, and no word of the answer lost");
        let whole = read(&[json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": [thinking("x"), {"type": "text", "text": "answer"}]}}]})]);
        assert_eq!(whole.text, "answer", "an answer that is not streamed has the same parts");
        let odd = read(&[delta(json!([{"type": "text"}, {"type": "image_url", "image_url": {"url": "u"}}, "bare"]))]);
        assert_eq!(odd.text, "", "a part without text or of another type adds nothing");
    }

    #[test]
    fn thinking_parts_are_the_reasoning_and_go_back_as_parts() {
        let reply = read(&[delta(json!([thinking("I check")])), delta(json!([thinking(" the product."), {"type": "text", "text": "It is"}])), delta(json!(" 391."))]);
        assert_eq!((reply.reasoning.as_str(), reply.text.as_str(), reply.reasoning_form), ("I check the product.", "It is 391.", Some(ReasoningForm::Thinking)));

        let c1 = Call { id: "c1".into(), name: "read".into(), arguments: "{}".into() };
        let calls = json!([{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}]);
        let parts = json!({"role": "assistant", "content": [thinking("why"), {"type": "text", "text": "answer"}]});
        let field = json!({"role": "assistant", "content": "answer", "reasoning_content": "why"});
        let as_parts = Model { reasoning_field: Some(ReasoningForm::Thinking), ..Model::default() };
        let as_field = Model { reasoning_field: Some(ReasoningForm::ReasoningContent), ..Model::default() };
        assert_eq!(
            sent(&as_parts, &[answer("answer", Some(("why", ReasoningForm::ReasoningContent)), Vec::new())]),
            std::slice::from_ref(&parts),
            "a field moves into the content"
        );
        assert_eq!(sent(&as_field, &[answer("answer", Some(("why", ReasoningForm::Thinking)), Vec::new())]), [field], "and parts move into a field");
        assert_eq!(
            sent(&as_parts, &[answer("", Some(("why", ReasoningForm::Reasoning)), vec![c1.clone()])]),
            [json!({"role": "assistant", "content": [thinking("why")], "tool_calls": calls})],
            "thoughts beside a call have no text part"
        );
        assert_eq!(sent(&as_parts, &[Message::user("hi")]), [json!({"role": "user", "content": "hi"})], "only an assistant message has reasoning");

        let history = [Message::user("hi"), answer("answer", Some(("why", ReasoningForm::Thinking)), Vec::new()), answer("", Some(("why", ReasoningForm::Reasoning)), vec![c1])];
        let recorded = sent(&Model::default(), &history);
        assert_eq!(recorded[1], parts, "the default sends each answer in the form of its server");
        assert_eq!(recorded[2], json!({"role": "assistant", "content": null, "reasoning": "why", "tool_calls": calls}));
        let dropped = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() }, &history);
        assert_eq!(dropped[1], json!({"role": "assistant", "content": "answer"}));
        assert_eq!(dropped[2], json!({"role": "assistant", "content": null, "tool_calls": calls}));
        let one_form = sent(&as_parts, &history);
        assert_eq!((&one_form[1], &one_form[2]["content"]), (&parts, &json!([thinking("why")])), "a set field puts all reasoning into one form");
    }
}
