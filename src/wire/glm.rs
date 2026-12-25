//! The family of the GLM models. Through a router with the shape of the chat completions API, a
//! stream sends the reasoning in the field `reasoning`, and the answer in `content` as plain
//! strings. The name of that field depends on the server that answers, so another server can use
//! `reasoning_content`. The usage holds `prompt_tokens_details.cached_tokens` and
//! `completion_tokens_details.reasoning_tokens`.
//!
//! The server takes `store: false`. It refuses `reasoning_effort: none` with 400, because these
//! models always reason, so the table of effort words holds no level that sends none.
//! `reasoning_effort` takes low, high and max, as the card of the model says, and the server reads
//! every other word as max. So the level medium sends low, and xhigh sends max. The reasoning of an earlier answer goes back in the form that the answer marked, and
//! in `reasoning_content` when it marked none. The table and the form rest on the configs that run
//! these models, not on a refusal of the server.
//!
//! The output limit goes in `max_tokens`: the own API of Z.ai reads only that field and ignores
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

    use crate::config::{Endpoint, Model};
    use crate::wire::testing::{answer, body, conversation, effort, endpoint, own_table, read, read_a};
    use crate::wire::{Answer, Message, ReasoningForm, Wire};

    #[test]
    fn a_conversation_goes_to_the_server_in_the_glm_form() {
        let sent = body(&endpoint(Wire::Glm), &Model::default(), Some("high"), &conversation());
        let expected = json!({
            "model": "m",
            "stream": true,
            "stream_options": {"include_usage": true},
            "store": false,
            "reasoning_effort": "high",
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
        assert_eq!(sent, expected, "each reasoning in the form that its answer marked, and reasoning_content for none");

        let reply = read(&[
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "", "reasoning": "I read", "reasoning_details": [{"type": "reasoning.text"}]}}]}),
            json!({"choices": [{"index": 0, "delta": {"reasoning": " it."}}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"file_path\": \"a.txt\"}"}}]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                   "usage": {"prompt_tokens": 50, "completion_tokens": 9, "prompt_tokens_details": {"cached_tokens": 20}, "completion_tokens_details": {"reasoning_tokens": 4}}}),
        ]);
        let expected = answer("", Some(("I read it.", Some(ReasoningForm::Reasoning))), vec![read_a()]);
        assert_eq!(Message::Assistant(Answer::of(&reply, &[read_a().arguments])), expected);
        assert_eq!((reply.usage.input, reply.usage.cached, reply.usage.output, reply.usage.reasoning), (30, 20, 9, Some(4)));
    }

    #[test]
    fn the_settings_win_over_the_glm_defaults() {
        let words = ["low", "medium", "high", "xhigh", "max", "off", "none", "extreme"].map(|level| effort(Wire::Glm, &Model::default(), level));
        assert_eq!(words, [Some(json!("low")), Some(json!("low")), Some(json!("high")), Some(json!("max")), Some(json!("max")), None, None, None], "no level sends the word none");
        assert_eq!(effort(Wire::Glm, &own_table(), "max"), Some(json!("high")), "the table of the model wins");
        let named = Model { reasoning_field: Some(ReasoningForm::Reasoning.into()), ..Model::default() };
        assert_eq!(body(&endpoint(Wire::Glm), &named, None, &conversation())["messages"][5]["reasoning"], "Sure.", "a named field wins");
        let quiet = Endpoint { send_store: Some(false), ..endpoint(Wire::Glm) };
        assert!(body(&quiet, &Model::default(), None, &[]).get("store").is_none());
    }
}
