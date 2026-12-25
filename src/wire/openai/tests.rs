use super::*;
use crate::config::{Choice, Endpoint, MaxTokensField, ThinkingBudget};
use crate::wire::{Call, Reasoning, Reply, Served, Wire};

fn read(chunks: &[Value]) -> Reply {
    let mut collector = Collector::default();
    for chunk in chunks {
        collector.add(serde_json::from_value(chunk.clone()).unwrap()).unwrap();
    }
    collector.finish()
}

#[test]
fn the_index_of_a_tool_call_does_not_decide_the_size_of_an_answer() {
    use crate::wire::{Broken, MOST_CALLS};
    let part = |collector: &mut Collector, index: Value, name: &str, arguments: &str| {
        let chunk = json!({"choices": [{"delta": {"tool_calls": [{"index": index, "function": {"name": name, "arguments": arguments}}]}}]});
        collector.add(serde_json::from_value(chunk).unwrap())
    };
    let names = |collector: Collector| collector.finish().calls.into_iter().map(|c| (c.name, c.arguments)).collect::<Vec<_>>();
    let one = |name: &str, arguments: &str| (name.to_string(), arguments.to_string());

    // A huge index, the first one past the limit, and one that no computer counts to.
    for (index, place) in [(json!(4_000_000_000u64), 4_000_000_000), (json!(MOST_CALLS), MOST_CALLS), (json!(u64::MAX), usize::MAX)] {
        let mut collector = Collector::default();
        part(&mut collector, json!(0), "read", "{}").unwrap();
        assert_eq!(part(&mut collector, index, "glob", "{}"), Err(Broken::CallIndex(place)));
        assert_eq!(names(collector), [one("read", "{}")], "the refused part made no place");
    }

    let mut gap = Collector::default();
    part(&mut gap, json!(0), "read", "{}").unwrap();
    part(&mut gap, json!(5), "glob", "{}").unwrap();
    part(&mut gap, json!(MOST_CALLS - 1), "grep", "{}").unwrap();
    assert_eq!(names(gap), [one("read", "{}"), one("glob", "{}"), one("grep", "{}")], "the places between the calls hold no call");

    let mut repeat = Collector::default();
    for (name, arguments) in [("re", ""), ("ad", "{\"a\""), ("", ": 1}")] {
        part(&mut repeat, json!(0), name, arguments).unwrap();
    }
    assert_eq!(names(repeat), [one("read", "{\"a\": 1}")], "the parts of one index are one call");

    // A server that names no index sends each call whole, and each one takes the next place.
    let mut whole = Collector::default();
    for _ in 0..MOST_CALLS {
        part(&mut whole, Value::Null, "read", "{}").unwrap();
    }
    assert_eq!(part(&mut whole, Value::Null, "read", "{}"), Err(Broken::CallIndex(MOST_CALLS)));
    assert_eq!(whole.finish().calls.len(), MOST_CALLS);
}

fn call(id: &str, arguments: &str) -> Call {
    Call { id: id.into(), name: "read".into(), arguments: arguments.into() }
}

fn answer(text: &str, reasoning: Option<(&str, ReasoningForm)>, calls: Vec<Call>) -> Message {
    let reasoning = reasoning.map(|(text, form)| Reasoning { text: text.into(), form: Some(form) });
    Message::Assistant(Answer { text: text.into(), reasoning, calls })
}

fn tool(id: &str, text: &str) -> Message {
    Message::Tool { call_id: id.into(), text: text.into() }
}

fn body_of(endpoint: &Endpoint, model: &Model, choice: &Choice, messages: &[Message], tools: &[Value], max_tokens: Option<u64>) -> Value {
    // As `Config::model` gives it: an entry without a name of its own has the name of the choice as its id.
    let model = Model { id: choice.model.clone(), ..model.clone() };
    Request { endpoint, model: &model, choice, messages, tools, max_tokens }.body()
}

fn sent(model: &Model, history: &[Message]) -> Vec<Value> {
    body_of(&Endpoint::default(), model, &Choice::default(), history, &[], None)["messages"].as_array().unwrap().clone()
}

const C1: &str = r#"{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}"#;

fn c1() -> Value {
    serde_json::from_str(C1).unwrap()
}

#[test]
fn a_conversation_goes_to_the_server_in_the_openai_form() {
    let history = [
        Message::System("Be brief.".into()),
        Message::user("Read a.txt."),
        answer("", Some(("I read it.", ReasoningForm::ReasoningContent)), vec![call("c1", r#"{"file_path": "a.txt"}"#)]),
        tool("c1", "1: hello"),
        Message::User { text: "The image:".into(), images: vec!["data:image/png;base64,AAAA".into()] },
        answer("It says hello.", Some(("Done.", ReasoningForm::Reasoning)), Vec::new()),
    ];
    let model = Model { max_tokens: Some(100), ..Model::default() };
    let tools = [json!({"type": "function", "function": {"name": "read"}})];
    let body = body_of(&Endpoint::default(), &model, &Choice { model: "m".into(), effort: Some("high".into()) }, &history, &tools, None);
    let expected = json!({
        "model": "m",
        "stream": true,
        "stream_options": {"include_usage": true},
        "store": false,
        "max_completion_tokens": 100,
        "reasoning_effort": "high",
        "tools": [{"type": "function", "function": {"name": "read"}}],
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": "Read a.txt."},
            {"role": "assistant", "content": null, "reasoning_content": "I read it.",
             "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\": \"a.txt\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "1: hello"},
            {"role": "user", "content": [{"type": "text", "text": "The image:"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]},
            {"role": "assistant", "content": "It says hello.", "reasoning": "Done."},
        ],
    });
    assert_eq!(body, expected);

    let reply = read(&[
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "I read"}}]}),
        json!({"choices": [{"index": 0, "delta": {"reasoning_content": " it."}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\""}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": ": \"a.txt\"}"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 50, "completion_tokens": 9, "prompt_tokens_details": {"cached_tokens": 20}, "completion_tokens_details": {"reasoning_tokens": 4}}}),
    ]);
    assert_eq!(Message::Assistant(Answer::of(&reply, &[r#"{"file_path": "a.txt"}"#.into()])), history[2], "the stream gives the generic answer back");
    assert_eq!((reply.finish.as_str(), reply.usage.input, reply.usage.cached, reply.usage.output, reply.usage.reasoning), ("tool_calls", 30, 20, 9, Some(4)));
}

#[test]
fn a_stream_of_parts_gives_one_reply() {
    let r = read(&[
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "think"}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "bash", "arguments": "{\"comm"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "and\": \"ls\"}"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
               "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 40}}}),
    ]);
    assert_eq!(r.reasoning, "think");
    assert_eq!(r.reasoning_form, Some(ReasoningForm::ReasoningContent));
    assert_eq!(r.calls, vec![Call { id: "a".into(), name: "bash".into(), arguments: "{\"command\": \"ls\"}".into() }]);
    assert_eq!((r.usage.input, r.usage.cached, r.usage.output, r.usage.prompt()), (60, 40, 7, 100));
    assert_eq!(r.usage.reasoning, None, "a server that does not report the count leaves it unknown");
}

#[test]
fn each_reasoning_field_and_each_name_of_the_cached_tokens_is_read() {
    for (field, form) in [("reasoning_content", ReasoningForm::ReasoningContent), ("reasoning", ReasoningForm::Reasoning), ("reasoning_text", ReasoningForm::ReasoningText)] {
        let r = read(&[json!({"choices": [{"delta": {field: "why"}}]}), json!({"choices": [{"delta": {"content": "yes"}, "finish_reason": "stop"}]})]);
        assert_eq!((r.reasoning.as_str(), r.reasoning_form, r.text.as_str()), ("why", Some(form), "yes"), "{field}");
    }
    let first = read(&[json!({"choices": [{"delta": {"reasoning": "a", "reasoning_content": "b"}}]}), json!({"choices": [{"delta": {"reasoning": "c"}}]})]);
    assert_eq!((first.reasoning.as_str(), first.reasoning_form), ("bc", Some(ReasoningForm::ReasoningContent)), "one field of a chunk, and the first form stays");
    let cached = |usage: Value| read(&[json!({"usage": usage})]).usage.cached;
    assert_eq!(cached(json!({"prompt_tokens": 9, "prompt_cache_hit_tokens": 4})), 4);
    assert_eq!(cached(json!({"prompt_tokens": 9, "cached_tokens": 3})), 3);
    assert_eq!(cached(json!({"prompt_tokens": 9, "prompt_tokens_details": {"cached_tokens": 2}, "cached_tokens": 3})), 2, "the details come first");
}

#[test]
fn one_odd_field_of_a_chunk_loses_only_itself() {
    let r = read(&[
        json!({"choices": [{"delta": {"content": 5, "reasoning_content": "why", "tool_calls": [7, {"function": {"name": "read", "arguments": {"a": 1}}}]}}]}),
        json!({"choices": [{"delta": {"content": "yes"}, "finish_reason": null}], "usage": {"prompt_tokens": 10.5, "completion_tokens": 3, "prompt_tokens_details": null}}),
        json!({"choices": "none"}),
        json!({"choices": [{"delta": "x", "message": {"content": "!"}, "finish_reason": "stop"}]}),
    ]);
    assert_eq!((r.text.as_str(), r.reasoning.as_str(), r.finish.as_str()), ("yes!", "why", "stop"));
    assert_eq!((r.usage.input, r.usage.output), (0, 3), "a count that is no whole number is none");
    assert_eq!(r.calls.len(), 1, "a call that is not an object holds its place, and the next keeps its name");
    assert_eq!((r.calls[0].name.as_str(), r.calls[0].arguments.as_str()), ("read", ""));
    let error: Chunk = serde_json::from_value(json!({"error": {"message": "oops"}})).unwrap();
    assert_eq!(error.error(), Some(json!({"message": "oops"})));
    let text: Chunk = serde_json::from_value(json!({"error": "oops"})).unwrap();
    assert_eq!(text.error(), None, "only an object is an error");
}

#[test]
fn the_reasoning_tokens_of_the_usage_are_read_when_the_server_reports_them() {
    let usage = |raw: Value| serde_json::from_value::<RawUsage>(raw).unwrap().generic().reasoning;
    assert_eq!(usage(json!({"prompt_tokens": 9, "completion_tokens": 50, "completion_tokens_details": {"reasoning_tokens": 36}})), Some(36));
    assert_eq!(usage(json!({"completion_tokens": 50, "completion_tokens_details": {"reasoning_tokens": 0}})), Some(0), "a reported zero is a count");
    assert_eq!(usage(json!({"completion_tokens": 50, "completion_tokens_details": {"accepted_prediction_tokens": 3}})), None);
    assert_eq!(usage(json!({"completion_tokens": 50})), None);
    assert_eq!(usage(json!({"completion_tokens": 10, "completion_tokens_details": {"reasoning_tokens": 40}})), Some(10), "never more than the output");
}

#[test]
fn a_model_that_drops_its_reasoning_gets_a_history_without_it() {
    let history = [
        Message::user("go"),
        answer("", Some(("think a", ReasoningForm::ReasoningContent)), vec![call("c1", "{}")]),
        tool("c1", "ok"),
        answer("done", Some(("think b", ReasoningForm::Reasoning)), Vec::new()),
        answer("x", Some(("think c", ReasoningForm::ReasoningText)), Vec::new()),
    ];
    let recorded = [
        json!({"role": "user", "content": "go"}),
        json!({"role": "assistant", "content": null, "reasoning_content": "think a", "tool_calls": [c1()]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
        json!({"role": "assistant", "content": "done", "reasoning": "think b"}),
        json!({"role": "assistant", "content": "x", "reasoning_text": "think c"}),
    ];
    assert_eq!(sent(&Model::default(), &history), recorded.to_vec(), "the default keeps each reasoning field");
    assert_eq!(history.iter().map(Message::json).collect::<Vec<_>>(), recorded.to_vec(), "the recorded form is the form of the default");
    let sent = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() }, &history);
    assert_eq!(sent[1], json!({"role": "assistant", "content": null, "tool_calls": [c1()]}));
    assert_eq!(sent[3], json!({"role": "assistant", "content": "done"}));
    assert_eq!(sent[4], json!({"role": "assistant", "content": "x"}));
    assert_eq!((&sent[0], &sent[2]), (&recorded[0], &recorded[2]), "other messages stay as they are");
}

#[test]
fn a_model_can_name_the_field_that_its_reasoning_goes_back_in() {
    let history = [
        Message::user("go"),
        answer("", Some(("think a", ReasoningForm::Reasoning)), vec![call("c1", "{}")]),
        tool("c1", "ok"),
        answer("done", Some(("think b", ReasoningForm::ReasoningContent)), Vec::new()),
        answer("plain", None, Vec::new()),
    ];
    let model = Model { reasoning_field: Some(ReasoningForm::ReasoningContent.into()), ..Model::default() };
    let named = sent(&model, &history);
    assert_eq!(named[1], json!({"role": "assistant", "content": null, "reasoning_content": "think a", "tool_calls": [c1()]}));
    assert_eq!(named[3], json!({"role": "assistant", "content": "done", "reasoning_content": "think b"}), "a reasoning in the named field stays");
    assert_eq!(named[4], json!({"role": "assistant", "content": "plain"}), "an answer without reasoning gets no field");
    let dropped = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..model }, &history);
    assert!(dropped.iter().all(|m| m.get("reasoning_content").is_none() && m.get("reasoning").is_none()), "drop wins");
}

#[test]
fn a_model_can_send_its_reasoning_back_in_several_fields() {
    use crate::wire::ReasoningFields;
    let history = [
        Message::user("go"),
        answer("", Some(("think a", ReasoningForm::Reasoning)), vec![call("c1", "{}")]),
        tool("c1", "ok"),
        answer("done", Some(("think b", ReasoningForm::ReasoningText)), Vec::new()),
        answer("plain", None, Vec::new()),
    ];
    let fields = ReasoningFields::Several(vec![ReasoningForm::ReasoningContent, ReasoningForm::Reasoning]);
    let model = Model { reasoning_field: Some(fields), ..Model::default() };
    let both = sent(&model, &history);
    assert_eq!(both[1], json!({"role": "assistant", "content": null, "reasoning_content": "think a", "reasoning": "think a", "tool_calls": [c1()]}));
    assert_eq!(both[3], json!({"role": "assistant", "content": "done", "reasoning_content": "think b", "reasoning": "think b"}), "whatever field the answer came in");
    assert_eq!(both[4], json!({"role": "assistant", "content": "plain"}), "an answer without reasoning gets no field");
    let dropped = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..model }, &history);
    assert!(dropped.iter().all(|m| m.get("reasoning_content").is_none() && m.get("reasoning").is_none()), "drop wins");
    let thinking = sent(&Model { reasoning_field: Some(ReasoningFields::Several(vec![ReasoningForm::Thinking])), ..Model::default() }, &history);
    assert_eq!(thinking[3]["content"][0]["type"], "thinking", "{}", thinking[3]);
}

#[test]
fn an_answer_of_thoughts_alone_has_an_empty_text() {
    let thought = answer("", Some(("PLAN-1", ReasoningForm::Reasoning)), Vec::new());
    assert_eq!(thought.json(), json!({"role": "assistant", "content": "", "reasoning": "PLAN-1"}));
    assert_eq!(answer("", None, Vec::new()).json(), json!({"role": "assistant", "content": ""}));
    assert_eq!(answer("", Some(("PLAN-1", ReasoningForm::Reasoning)), vec![call("c1", "{}")]).json()["content"], Value::Null);
    let empty = answer("", Some(("", ReasoningForm::Reasoning)), Vec::new());
    assert_eq!(empty.json(), json!({"role": "assistant", "content": ""}), "an empty reasoning has no field");
    let unmarked = Message::Assistant(Answer { text: "x".into(), reasoning: Some(Reasoning { text: "old".into(), form: None }), calls: Vec::new() });
    assert_eq!(unmarked.json(), json!({"role": "assistant", "content": "x", "reasoning_content": "old"}), "an answer that marked no form goes back in the form of the family");
}

#[test]
fn the_effort_word_comes_from_the_table_of_the_model() {
    let table = [("high".to_string(), Some("high".to_string())), ("off".to_string(), None)].into_iter().collect();
    let model = Model { id: "m".into(), context_window: 1000, max_tokens: Some(8000), efforts: Some(table), ..Model::default() };
    let endpoint = Endpoint {
        thinking_budget: Some(ThinkingBudget { field: "thinking_token_budget".into(), by_effort: [("high".to_string(), 20000)].into_iter().collect() }),
        ..Endpoint::default()
    };
    let b = body_of(&endpoint, &model, &Choice { model: "m".into(), effort: Some("high".into()) }, &[], &[], None);
    assert_eq!(b["reasoning_effort"], "high");
    assert_eq!(b["max_completion_tokens"], 8000);
    assert_eq!(b["store"], false);
    assert_eq!(b["thinking_token_budget"], 8000 - 1024, "a budget stays below max_tokens");
    let off = body_of(&endpoint, &model, &Choice { model: "m".into(), effort: Some("off".into()) }, &[], &[], None);
    assert!(off.get("reasoning_effort").is_none());
    let free = body_of(&Endpoint::default(), &Model::default(), &Choice { model: "x".into(), effort: Some("max".into()) }, &[], &[], None);
    assert_eq!(free["reasoning_effort"], "max", "a model without a table gets the level as it is");
    let extra = Endpoint { extra_body: json!({"top_k": 20, "store": true}).as_object().unwrap().clone(), ..Endpoint::default() };
    let b = body_of(&extra, &Model::default(), &Choice::default(), &[], &[], None);
    assert_eq!((b["top_k"].clone(), b["store"].clone()), (json!(20), json!(true)), "the extra fields go last and win");
}

#[test]
fn a_server_that_refuses_the_store_field_gets_none() {
    let strict = Endpoint { send_store: Some(false), ..Endpoint::default() };
    let b = body_of(&strict, &Model::default(), &Choice { model: "m".into(), effort: Some("high".into()) }, &[Message::user("hi")], &[json!({"type": "function"})], Some(100));
    assert!(b.get("store").is_none());
    assert_eq!(
        (b["model"].clone(), b["stream"].clone(), b["max_completion_tokens"].clone(), b["reasoning_effort"].clone()),
        (json!("m"), json!(true), json!(100), json!("high")),
        "the other fields stay"
    );
    let named = Endpoint { send_store: Some(false), extra_body: json!({"store": true}).as_object().unwrap().clone(), ..Endpoint::default() };
    assert_eq!(body_of(&named, &Model::default(), &Choice::default(), &[], &[], None)["store"], true, "a field of extra_body goes as it is");
    let from_yaml: Endpoint = serde_norway::from_str("base_url: http://x/v1\nsend_store: false\n").unwrap();
    assert_eq!((from_yaml.send_store, Endpoint::default().send_store), (Some(false), None));
    let asked = Endpoint { send_store: Some(true), ..Endpoint::default() };
    assert_eq!(body_of(&asked, &Model::default(), &Choice::default(), &[], &[], None)["store"], false, "the default family sends it, as a setting of true does");
}

#[test]
fn an_answer_keeps_the_model_and_the_provider_that_the_server_names() {
    let served = |model: Option<&str>, provider: Option<&str>| Served { model: model.map(str::to_string), provider: provider.map(str::to_string), ..Served::default() };
    // The chunks of a router name the full model and the provider in each chunk.
    let routed = [
        json!({"id": "gen-1", "model": "deepseek/deepseek-chat", "provider": "DeepInfra", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"content": "Hi"}}]}),
        json!({"id": "gen-1", "model": "deepseek/deepseek-chat", "provider": "DeepInfra", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 5, "completion_tokens": 1}}),
    ];
    assert_eq!(read(&routed).served, served(Some("deepseek/deepseek-chat"), Some("DeepInfra")));
    let direct = [json!({"model": "deepseek-v4.1-flash-1214", "choices": [{"index": 0, "delta": {"content": "Hi"}}]})];
    assert_eq!(read(&direct).served, served(Some("deepseek-v4.1-flash-1214"), None), "a server without a router names no provider");
    let whole = [json!({"model": "gpt-4o-mini-2024-07-18", "provider": "OpenAI", "choices": [{"index": 0, "message": {"content": "Hi"}, "finish_reason": "stop"}]})];
    assert_eq!(read(&whole).served, served(Some("gpt-4o-mini-2024-07-18"), Some("OpenAI")), "a whole answer, not a stream");
    let odd = [json!({"model": "", "provider": {"name": "x"}, "choices": []}), json!({"model": "late-name", "choices": []}), json!({"model": "other", "choices": []})];
    assert_eq!(read(&odd).served, served(Some("late-name"), None), "an empty name or one of another shape names nothing, and the first name stays");
    assert_eq!(read(&[json!({"choices": []})]).served, Served::default());
}

#[test]
fn a_request_names_the_model_of_the_server_and_not_the_entry() {
    let entry = Model { id: "big".into(), name: Some("helper".into()), max_tokens: Some(16_000), ..Model::default() };
    let choice = Choice { model: "helper".into(), effort: None };
    let body = Request { endpoint: &Endpoint::default(), model: &entry, choice: &choice, messages: &[], tools: &[], max_tokens: None }.body();
    assert_eq!((&body["model"], &body["max_completion_tokens"]), (&json!("big"), &json!(16_000)));
}

#[test]
fn the_size_of_a_body_without_its_reasoning_is_that_of_the_body_that_sends_none() {
    use crate::wire::testing::{body, conversation, endpoint};
    let messages = conversation();
    let choice = Choice { model: "m".into(), effort: None };
    for wire in [Wire::OpenAi, Wire::Mistral, Wire::DeepSeek] {
        let server = endpoint(wire);
        let model = Model { id: "m".into(), ..Model::default() };
        let request = Request { endpoint: &server, model: &model, choice: &choice, messages: &messages, tools: &[], max_tokens: None };
        let sent = request.sent(&request.body());
        let without = Model { reasoning_history: ReasoningHistory::Drop, ..model.clone() };
        let plain = body(&server, &without, None, &messages).to_string();
        assert!(!plain.contains("I read it."), "{wire:?}: {plain}");
        assert_eq!((sent.plain_bytes, sent.reasoning), (plain.len() as u64, true), "{wire:?}");
        let dropped = Request { model: &without, ..request };
        assert_eq!((dropped.sent(&dropped.body()).plain_bytes, dropped.sent(&dropped.body()).reasoning), (plain.len() as u64, false), "{wire:?}: a body without reasoning");
    }
    let plain = [Message::System("Be brief.".into()), Message::user("Hi.")];
    let request = Request { endpoint: &endpoint(Wire::OpenAi), model: &Model::default(), choice: &choice, messages: &plain, tools: &[], max_tokens: None };
    assert!(!request.sent(&request.body()).reasoning, "a conversation without reasoning sends none");
}

#[test]
fn the_output_limit_goes_in_the_field_that_the_servers_of_each_family_read() {
    use crate::wire::testing::{body, endpoint};
    let limited = Model { max_tokens: Some(100), ..Model::default() };
    let rows =
        [(Wire::OpenAi, "max_completion_tokens"), (Wire::Mistral, "max_completion_tokens"), (Wire::DeepSeek, "max_tokens"), (Wire::Glm, "max_tokens"), (Wire::Qwen, "max_tokens")];
    for (wire, field) in rows {
        let sent = body(&endpoint(wire), &limited, None, &[]);
        let fields: Vec<&str> = ["max_tokens", "max_completion_tokens"].into_iter().filter(|f| sent.get(*f).is_some()).collect();
        assert_eq!((fields, &sent[field]), (vec![field], &json!(100)), "{wire:?}");
        assert!(body(&endpoint(wire), &Model::default(), None, &[]).get(field).is_none(), "{wire:?}: no limit, no field");
    }
    let named = |field| Model { max_tokens_field: Some(field), ..limited.clone() };
    let own = body(&endpoint(Wire::DeepSeek), &named(MaxTokensField::MaxCompletionTokens), None, &[]);
    assert_eq!((own.get("max_tokens"), &own["max_completion_tokens"]), (None, &json!(100)), "the model wins over the family");
    let own = body(&endpoint(Wire::OpenAi), &named(MaxTokensField::MaxTokens), None, &[]);
    assert_eq!((own.get("max_completion_tokens"), &own["max_tokens"]), (None, &json!(100)));
    let choice = Choice { model: "m".into(), effort: None };
    let summary = Request { endpoint: &endpoint(Wire::Glm), model: &Model::default(), choice: &choice, messages: &[], tools: &[], max_tokens: Some(500) }.body();
    assert_eq!((summary.get("max_completion_tokens"), &summary["max_tokens"]), (None, &json!(500)), "the limit of a summary request goes the same way");
}
