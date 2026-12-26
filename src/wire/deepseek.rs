//! The family of DeepSeek, on its own API or on a gateway with the shape of the chat completions
//! API. A stream sends the reasoning in a field and the answer in `content` as plain strings. The
//! name of that field depends on the server that answers: `reasoning_content` on one gateway,
//! `reasoning` on a router. The usage holds the cached tokens in
//! `prompt_tokens_details.cached_tokens`, and also in `cached_tokens` on a gateway or
//! `prompt_cache_hit_tokens` on the own API, and the reasoning tokens in
//! `completion_tokens_details.reasoning_tokens`.
//!
//! The server takes `store: false`, and an earlier answer with `reasoning_content` beside its tool
//! calls. `reasoning_effort` takes the words low, high and max, as the card of the model says. So the
//! level medium sends low, and xhigh sends max. Two gateways refuse a number in place of a word. The reasoning of an earlier answer goes back
//! in the field that the answer came in, and in `reasoning_content` when it marked none: this
//! fallback rests on the configs that run these models, not on a refusal of the server.
//!
//! The output limit goes in `max_tokens`: the own API of DeepSeek reads only that field and ignores
//! `max_completion_tokens`. The servers that run the weights and the routers read it too.

use super::ReasoningForm;
use super::openai::{Family, History, Store, UnknownFields};
use crate::config::MaxTokensField;

pub(super) const FAMILY: Family = Family {
    history: History::AsMarked { unmarked: ReasoningForm::ReasoningContent },
    store: Store::Sent,
    efforts: Some(&[("low", "low"), ("medium", "low"), ("high", "high"), ("xhigh", "max"), ("max", "max")]),
    max_tokens_field: MaxTokensField::MaxTokens,
    unknown_fields: UnknownFields::Taken,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::config::Model;
    use crate::wire::testing::{answer, body, check_family, endpoint, read, read_a};
    use crate::wire::{Answer, Message, ReasoningForm, Wire};

    #[test]
    fn a_conversation_and_the_settings_go_to_the_server_in_the_deepseek_form() {
        check_family(Wire::DeepSeek, ["low", "low", "high", "max", "max"]);
    }

    #[test]
    fn a_stream_of_deepseek_gives_the_answer_with_its_reasoning_and_its_usage() {
        let reply = read(&[
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "", "reasoning_content": "I read"}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": null, "reasoning_content": " it."}}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\": \"a.txt\"}"}}]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                   "usage": {"prompt_tokens": 50, "completion_tokens": 9, "prompt_tokens_details": {"cached_tokens": 20}, "cached_tokens": 20,
                             "completion_tokens_details": {"reasoning_tokens": 4}}}),
        ]);
        let expected = answer("", Some(("I read it.", Some(ReasoningForm::ReasoningContent))), vec![read_a()]);
        assert_eq!(Message::Assistant(Answer::of(&reply, &[read_a().arguments])), expected);
        assert_eq!((reply.usage.input, reply.usage.cached, reply.usage.output, reply.usage.reasoning), (30, 20, 9, Some(4)));
        let own_api = read(&[json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "prompt_cache_hit_tokens": 32}})]);
        assert_eq!(own_api.usage.cached, 32, "the name of the own API");
    }

    #[test]
    fn each_answer_goes_back_in_the_field_that_its_server_used() {
        let gateway = read(&[json!({"choices": [{"delta": {"reasoning_content": "Via the gateway.", "content": "One."}, "finish_reason": "stop"}]})]);
        let router = read(&[json!({"choices": [{"delta": {"reasoning": "Via the router.", "reasoning_details": [], "content": "Two."}, "finish_reason": "stop"}]})]);
        let history = [Message::user("go"), Message::Assistant(Answer::of(&gateway, &[])), Message::user("on"), Message::Assistant(Answer::of(&router, &[]))];
        let sent = body(&endpoint(Wire::DeepSeek), &Model::default(), None, &history);
        assert_eq!(sent["messages"][1], json!({"role": "assistant", "content": "One.", "reasoning_content": "Via the gateway."}));
        assert_eq!(sent["messages"][3], json!({"role": "assistant", "content": "Two.", "reasoning": "Via the router."}));
    }
}
