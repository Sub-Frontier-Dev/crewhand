//! The family of the Qwen models. Through a router with the shape of the chat completions API, a
//! stream sends the reasoning in the field `reasoning`, and the answer in `content` as plain
//! strings. The name of that field depends on the server that answers: a server that runs the
//! weights itself, such as vLLM or llama.cpp, sends the reasoning in `reasoning_content`. The usage holds `prompt_tokens_details.cached_tokens` and
//! `completion_tokens_details.reasoning_tokens`.
//!
//! The server takes `store: false`. The reasoning of an earlier answer goes back in the form that
//! the answer marked, and in `reasoning_content` when it marked none. `reasoning_effort` takes low,
//! high and xhigh, as the card of the model says. So the level medium sends low, and max sends
//! xhigh, the top word. The form rests on the configs that run these models, not on a refusal of
//! the server.
//!
//! The output limit goes in `max_tokens`: the API of Alibaba reads only that field for several Qwen
//! models. The servers that run the weights and the routers read it too.

use super::ReasoningForm;
use super::openai::{Family, History, Store, UnknownFields};
use crate::config::MaxTokensField;

pub(super) const FAMILY: Family = Family {
    history: History::AsMarked { unmarked: ReasoningForm::ReasoningContent },
    store: Store::Sent,
    efforts: Some(&[("low", "low"), ("medium", "low"), ("high", "high"), ("xhigh", "xhigh"), ("max", "xhigh")]),
    max_tokens_field: MaxTokensField::MaxTokens,
    unknown_fields: UnknownFields::Taken,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::config::{Endpoint, Model};
    use crate::wire::testing::{answer, body, conversation, effort, endpoint, own_table, read};
    use crate::wire::{Answer, Message, ReasoningForm, Wire};

    #[test]
    fn a_conversation_goes_to_the_server_in_the_qwen_form() {
        let sent = body(&endpoint(Wire::Qwen), &Model::default(), Some("max"), &conversation());
        let expected = json!({
            "model": "m",
            "stream": true,
            "stream_options": {"include_usage": true},
            "store": false,
            "reasoning_effort": "xhigh",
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

        let details = json!([{"type": "reasoning.text", "text": "It is"}]);
        let reply = read(&[
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "", "reasoning": "It is", "reasoning_details": details}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": "", "reasoning": " short."}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": "Yes"}}]}),
            json!({"choices": [{"index": 0, "delta": {"content": "."}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 40, "completion_tokens": 6, "prompt_tokens_details": {"cached_tokens": 8}, "completion_tokens_details": {"reasoning_tokens": 3}}}),
        ]);
        let expected = answer("Yes.", Some(("It is short.", Some(ReasoningForm::Reasoning))), Vec::new());
        assert_eq!(Message::Assistant(Answer::of(&reply, &[])), expected, "reasoning_details adds nothing");
        assert_eq!((reply.usage.input, reply.usage.cached, reply.usage.output, reply.usage.reasoning), (32, 8, 6, Some(3)));
        let own_server = read(&[json!({"choices": [{"delta": {"reasoning_content": "Hm.", "content": "Ok."}, "finish_reason": "stop"}]})]);
        assert_eq!(own_server.reasoning_form, Some(ReasoningForm::ReasoningContent), "a server of the weights marks its own field");
    }

    #[test]
    fn the_settings_win_over_the_qwen_defaults() {
        let words = ["low", "medium", "high", "xhigh", "max", "off", "none", "extreme"].map(|level| effort(Wire::Qwen, &Model::default(), level));
        assert_eq!(words, [Some(json!("low")), Some(json!("low")), Some(json!("high")), Some(json!("xhigh")), Some(json!("xhigh")), None, None, None]);
        assert_eq!(effort(Wire::Qwen, &own_table(), "max"), Some(json!("high")), "the table of the model wins");
        let named = Model { reasoning_field: Some(ReasoningForm::ReasoningContent.into()), ..Model::default() };
        let sent = body(&endpoint(Wire::Qwen), &named, None, &conversation());
        assert_eq!(sent["messages"][2]["reasoning_content"], "I read it.", "a named field wins over the marked form");
        assert!(sent["messages"][2].get("reasoning").is_none());
        let quiet = Endpoint { send_store: Some(false), ..endpoint(Wire::Qwen) };
        assert!(body(&quiet, &Model::default(), None, &[]).get("store").is_none());
    }
}
