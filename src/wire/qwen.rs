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

    use crate::wire::testing::{answer, check_family, read};
    use crate::wire::{Answer, Message, ReasoningForm, Wire};

    #[test]
    fn a_conversation_and_the_settings_go_to_the_server_in_the_qwen_form() {
        check_family(Wire::Qwen, ["low", "low", "high", "xhigh", "xhigh"]);
    }

    #[test]
    fn a_stream_of_qwen_gives_the_answer_with_its_reasoning_and_its_usage() {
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
}
