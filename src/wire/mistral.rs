//! The API of Mistral. Its chunks and its messages have the shape of the chat completions API
//! (`openai.rs`), with one difference: when the model reasons, the content of a message is a list
//! of parts. A part of type `thinking` holds the reasoning as a list of text parts, and a part of
//! type `text` holds words of the answer. A stream sends the thinking as lists of one thinking
//! part, then one list with the last thinking part and the first text part, then plain strings.
//!
//! The server refuses a request with the field `store`, and a message with a reasoning field such
//! as `reasoning_content`, with 422. A model that sees the thinking parts of its earlier answers
//! reasons better, and an answer with only a thinking part beside its tool calls is taken.
//!
//! `reasoning_effort` takes only low, high and max, and the server refuses medium, xhigh and none
//! with 422. So the level medium sends low, and xhigh sends max.
//!
//! The output limit goes in `max_completion_tokens`, which the server takes, although it refuses
//! fields that it does not know.

use serde::{Deserialize, Serialize};

use super::openai::{Family, History, Store, UnknownFields};
use super::{Collector, Lenient, ReasoningForm};
use crate::config::MaxTokensField;

/// The reasoning of each earlier answer goes back as thinking parts, whatever form its server
/// used, and no request says `store`.
pub(super) const FAMILY: Family = Family {
    history: History::Only(ReasoningForm::Thinking),
    store: Store::Refused,
    efforts: Some(&[("low", "low"), ("medium", "low"), ("high", "high"), ("xhigh", "max"), ("max", "max")]),
    max_tokens_field: MaxTokensField::MaxCompletionTokens,
    unknown_fields: UnknownFields::Refused,
};

/// A part of the content of a message, as a server sends it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Part {
    Text {
        #[serde(default)]
        text: Lenient<String>,
    },
    /// The part can carry a `signature`, which is not kept: the models of this server send none,
    /// and the server takes a thinking part without one in a later request.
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
    use crate::wire::{Answer, Call, Collector, Message, Reasoning, ReasoningForm, Reply, Request, Wire};

    fn read(chunks: &[Value]) -> Reply {
        let mut collector = Collector::default();
        for chunk in chunks {
            collector.add(serde_json::from_value(chunk.clone()).unwrap()).unwrap();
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
        let reasoning = reasoning.map(|(text, form)| Reasoning { text: text.into(), form: Some(form) });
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
        let as_parts = Model { reasoning_field: Some(ReasoningForm::Thinking.into()), ..Model::default() };
        let as_field = Model { reasoning_field: Some(ReasoningForm::ReasoningContent.into()), ..Model::default() };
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

    fn mistral() -> Endpoint {
        Endpoint { wire: Wire::Mistral, ..Endpoint::default() }
    }

    #[test]
    fn a_conversation_goes_to_the_server_in_the_mistral_form() {
        let read_a = Call { id: "c1".into(), name: "read".into(), arguments: r#"{"file_path": "a.txt"}"#.into() };
        let history = [
            Message::System("Be brief.".into()),
            Message::user("Read a.txt."),
            answer("", Some(("I read it.", ReasoningForm::Thinking)), vec![read_a]),
            Message::Tool { call_id: "c1".into(), text: "1: hello".into() },
            answer("It says hello.", Some(("Done.", ReasoningForm::ReasoningContent)), Vec::new()),
            answer("Yes.", None, Vec::new()),
        ];
        let table = [("low", "low"), ("high", "high"), ("max", "max")].map(|(level, word)| (level.to_string(), Some(word.to_string())));
        let model = Model { id: "magistral".into(), max_tokens: Some(100), efforts: Some(table.into_iter().collect()), ..Model::default() };
        let tools = [json!({"type": "function", "function": {"name": "read"}})];
        let choice = Choice { model: "magistral".into(), effort: Some("max".into()) };
        let body = Request { endpoint: &mistral(), model: &model, choice: &choice, messages: &history, tools: &tools, max_tokens: None }.body();
        let expected = json!({
            "model": "magistral",
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_completion_tokens": 100,
            "reasoning_effort": "max",
            "tools": [{"type": "function", "function": {"name": "read"}}],
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Read a.txt."},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": [{"type": "text", "text": "I read it."}]}],
                 "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\": \"a.txt\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "1: hello"},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": [{"type": "text", "text": "Done."}]}, {"type": "text", "text": "It says hello."}]},
                {"role": "assistant", "content": "Yes."},
            ],
        });
        assert_eq!(body, expected, "no store, and each reasoning as thinking parts, whatever form its server used");

        let reply = read(&[
            delta(json!([thinking("I read")])),
            delta(json!([{"type": "thinking", "thinking": [{"type": "text", "text": " it."}], "closed": true, "signature": "sig"}, {"type": "text", "text": "It says"}])),
            delta(json!(" hello.")),
            json!({"choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 50, "completion_tokens": 9, "prompt_tokens_details": {"cached_tokens": 20}, "completion_tokens_details": {"reasoning_tokens": 4}}}),
        ]);
        let expected = answer("It says hello.", Some(("I read it.", ReasoningForm::Thinking)), Vec::new());
        assert_eq!(Message::Assistant(Answer::of(&reply, &[])), expected, "the stream gives the generic answer back");
        assert_eq!((reply.finish.as_str(), reply.usage.input, reply.usage.cached, reply.usage.output, reply.usage.reasoning), ("stop", 30, 20, 9, Some(4)));
        let calls = read(&[
            delta(json!([thinking("I read a.txt.")])),
            json!({"choices": [{"index": 0, "delta": {"content": "", "tool_calls": [{"id": "c1", "index": 0, "function": {"name": "read", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        assert_eq!((calls.reasoning.as_str(), calls.calls.len(), calls.text.as_str()), ("I read a.txt.", 1, ""));
    }

    #[test]
    fn mistral_gets_no_store_and_no_reasoning_field() {
        let history = [
            answer("a", Some(("one", ReasoningForm::ReasoningContent)), Vec::new()),
            answer("b", Some(("two", ReasoningForm::Reasoning)), Vec::new()),
            answer("c", Some(("three", ReasoningForm::ReasoningText)), Vec::new()),
        ];
        let body = |endpoint: &Endpoint, model: &Model| Request { endpoint, model, choice: &Choice::default(), messages: &history, tools: &[], max_tokens: None }.body();
        let kept = body(&mistral(), &Model::default());
        assert!(kept.get("store").is_none());
        for message in kept["messages"].as_array().unwrap() {
            assert!(["reasoning_content", "reasoning", "reasoning_text"].iter().all(|field| message.get(field).is_none()), "{message}");
            assert_eq!(message["content"][0]["type"], "thinking", "{message}");
        }
        let dropped = body(&mistral(), &Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() });
        assert_eq!(dropped["messages"][2], json!({"role": "assistant", "content": "c"}), "drop leaves the reasoning out");
        let named = body(&mistral(), &Model { reasoning_field: Some(ReasoningForm::Thinking.into()), ..Model::default() });
        assert_eq!(named["messages"], kept["messages"]);
        let effort = |level: &str, model: &Model| {
            let choice = Choice { model: "m".into(), effort: Some(level.into()) };
            Request { endpoint: &mistral(), model, choice: &choice, messages: &[], tools: &[], max_tokens: None }.body().get("reasoning_effort").cloned()
        };
        assert_eq!(
            ["low", "medium", "high", "xhigh", "max", "off", "none", "extreme"].map(|level| effort(level, &Model::default())),
            [Some(json!("low")), Some(json!("low")), Some(json!("high")), Some(json!("max")), Some(json!("max")), None, None, None]
        );
        let own = Model { efforts: Some([("medium".to_string(), Some("high".to_string()))].into_iter().collect()), ..Model::default() };
        assert_eq!((effort("medium", &own), effort("max", &own)), (Some(json!("high")), None), "the table of the model wins over that of the family");
        let extra = Endpoint { extra_body: json!({"store": false}).as_object().unwrap().clone(), ..mistral() };
        assert_eq!(body(&extra, &Model::default())["store"], false, "a field of extra_body goes as it is");
    }

    #[test]
    fn mistral_refuses_a_reasoning_field_and_takes_thinking_parts() {
        assert!(
            crate::wire::check_reasoning_field(Wire::Mistral, None).is_ok() && crate::wire::check_reasoning_field(Wire::Mistral, Some(&ReasoningForm::Thinking.into())).is_ok()
        );
        for field in [ReasoningForm::ReasoningContent, ReasoningForm::Reasoning, ReasoningForm::ReasoningText] {
            let error = crate::wire::check_reasoning_field(Wire::Mistral, Some(&field.into())).unwrap_err().to_string();
            assert!(error.contains("reasoning_field") && error.contains("thinking"), "{error}");
            assert!(crate::wire::check_reasoning_field(Wire::OpenAi, Some(&field.into())).is_ok());
        }
        let error = crate::wire::check_send_store(Wire::Mistral, Some(true)).unwrap_err().to_string();
        assert!(error.contains("refuses the field store"), "{error}");
        assert!(crate::wire::check_send_store(Wire::Mistral, Some(false)).is_ok() && crate::wire::check_send_store(Wire::Mistral, None).is_ok());
        assert!(crate::wire::check_send_store(Wire::OpenAi, Some(true)).is_ok());
    }
}
