//! Compaction of the history of an agent. Long tool results are cut to their head and tail. If
//! that is not enough, a summary replaces the older messages. The texts come from `prompts/`.

use serde_json::Value;

use crate::config::{Choice, Endpoint, Model as Entry};
use crate::llm;
use crate::prompts::{Prompts, Text};
use crate::session::{Held, Session};
use crate::wire::{self, Message, Reply};

/// The longest tool result that stays whole, and the parts of a longer one that stay.
pub(crate) const PRUNE_ABOVE: usize = 8192;
const PRUNE_HEAD: usize = 4096;
const PRUNE_TAIL: usize = 1024;
pub(crate) const PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";

const THRESHOLD_RATIO: f64 = 0.8;
const RETAIN_RATIO: f64 = 0.16;

pub(crate) const SUMMARY_OPEN: &str = "<compacted-summary>";
pub(crate) const SUMMARY_CLOSE: &str = "</compacted-summary>";

pub(crate) fn checkpoint(prompts: &Prompts, summary: &str) -> String {
    format!("{}\n\n{SUMMARY_OPEN}\n{}\n{SUMMARY_CLOSE}", prompts.get(Text::CompactionPreamble), summary.trim())
}

pub(crate) fn prune(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= PRUNE_ABOVE {
        return None;
    }
    let head: String = chars.iter().take(PRUNE_HEAD).collect();
    let tail: String = chars.iter().skip(chars.len().saturating_sub(PRUNE_TAIL)).collect();
    Some(format!("{head}{PRUNE_MARKER}{tail}"))
}

#[derive(Debug, PartialEq)]
pub(crate) struct Spec {
    pub threshold: u64,
    pub retain: u64,
}

/// The threshold is the smaller of 80% of the window and the window less the reserved answer and
/// the headroom. 16% of the message budget stays.
pub(crate) fn spec(window: u64, reserved: u64, headroom: u64) -> Spec {
    let budget = window.saturating_sub(reserved);
    let pressure = budget.saturating_sub(headroom).max(1);
    let threshold = crate::whole(window as f64 * THRESHOLD_RATIO).min(pressure);
    let retain = crate::whole(budget as f64 * RETAIN_RATIO).min(threshold.saturating_sub(1));
    Spec { threshold, retain }
}

/// A rough count of tokens: four characters each.
pub(crate) fn estimate(messages: &[Held]) -> u64 {
    messages.iter().map(|h| h.message.json().to_string().len() as u64 / 4).sum()
}

/// The first message that stays: the newest messages up to `retain` tokens, starting at a user or
/// an assistant message, so that each tool result keeps its call. A long tool result counts as
/// pruned, as the kept messages are pruned after the summary.
pub(crate) fn first_kept(history: &[Held], retain: u64) -> usize {
    let mut at = history.len();
    let mut sum = 0;
    for held in history.iter().rev() {
        let one = std::slice::from_ref(held);
        let size = estimate(one).saturating_sub(prunable(one));
        if sum + size > retain {
            break;
        }
        sum += size;
        at -= 1;
    }
    while history.get(at).is_some_and(|held| tool_text(&held.message).is_some()) {
        at += 1;
    }
    at
}

#[cfg(test)]
pub(crate) fn is_summary_request(body: &Value) -> bool {
    let last = body["messages"].as_array().and_then(|m| m.last());
    last.is_some_and(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with(Text::CompactionRequest.default_text())))
}

pub(crate) fn is_overflow(error: &str) -> bool {
    let e = error.to_lowercase();
    OVERFLOW_SIGNS.iter().any(|sign| e.contains(sign))
}

/// Words with which model servers say that a request is longer than the context. Each names the
/// size of the context or the tokens, so that an error such as "context deadline exceeded" of a
/// timeout does not count.
const OVERFLOW_SIGNS: [&str; 14] = [
    "context length",
    "context_length",
    "context window",
    "context size",
    "context limit",
    "context overflow",
    "maximum context",
    "exceed context",
    "exceeds context",
    "exceeds the context",
    "exceeds the model's context",
    "too many tokens",
    "prompt is too long",
    "input is too long",
];

/// Answers of `read` below this size are not worth a note.
const LEAST_REPEAT_CHARS: usize = 1024;

/// The note for a `read` whose text an earlier answer of the conversation still holds, word for word.
/// The text is the same only if the call names the same lines and the file has not changed. A call
/// that already got this note gets the text, so the model can ask for it again.
pub(crate) fn repeated_read(history: &[Held], text: &str) -> Option<String> {
    if text.len() < LEAST_REPEAT_CHARS {
        return None;
    }
    let results = || history.iter().filter_map(|held| tool_text(&held.message));
    let note = format!(
        "[You read exactly these lines before, and the files have not changed since. That answer is still in this conversation, {} characters long. Send this call again only if you need the text a second time.]",
        text.chars().count()
    );
    (results().any(|old| old == text) && !results().any(|old| old == note)).then_some(note)
}

/// The text of a tool result, or none for another message.
fn tool_text(message: &Message) -> Option<&str> {
    match message {
        Message::Tool { text, .. } => Some(text),
        Message::System(_) | Message::User { .. } | Message::Assistant(_) => None,
    }
}

pub(crate) struct History<'a> {
    pub messages: &'a mut Vec<Held>,
    pub session: &'a mut Session,
    pub last_prompt: &'a mut u64,
    pub sent_len: &'a mut usize,
    pub turn: u64,
    /// The tokens of the requests of the agent, which count the summary request too.
    pub usage: &'a mut crate::llm::Totals,
}

/// The model of the summary, with the compaction policy of the model:
/// (headroom tokens, max tokens of the summary).
pub(crate) struct Model<'a> {
    pub endpoint: &'a Endpoint,
    pub client: &'a reqwest::Client,
    pub choice: &'a Choice,
    pub entry: &'a Entry,
    pub policy: (u64, u64),
    pub prompts: &'a Prompts,
    pub end_above: Option<u64>,
}

impl Model<'_> {
    pub(crate) fn spec(&self) -> Spec {
        match self.end_above {
            Some(threshold) => end_spec(threshold),
            None => spec(self.entry.context_window, self.entry.max_tokens.unwrap_or(4096), self.policy.0),
        }
    }
}

/// The compaction at the end of a turn keeps the newest quarter of its threshold as it is.
pub(crate) fn end_spec(threshold: u64) -> Spec {
    Spec { threshold, retain: threshold / 4 }
}

/// The estimated tokens of the next request, if they pass the threshold, or with `force`.
pub(crate) fn due(history: &[Held], sent_len: usize, last_prompt: u64, spec: &Spec, force: bool) -> Option<u64> {
    let measure = last_prompt + estimate(history.get(sent_len..).unwrap_or_default());
    (force || (last_prompt != 0 && measure >= spec.threshold)).then_some(measure)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    Pruned,
    /// This summary replaced the older messages. The facts of the session follow it again.
    Summarized(String),
}

fn prune_from(h: &mut History<'_>, from: usize) {
    let mut saved = 0u64;
    for held in h.messages.iter_mut().skip(from) {
        let Message::Tool { call_id, text } = &mut held.message else { continue };
        let Some(short) = prune(text) else { continue };
        saved += (text.len() - short.len()) as u64 / 4;
        h.session.tool_result_pruned(held.seq, call_id, &short);
        *text = short;
    }
    *h.last_prompt = h.last_prompt.saturating_sub(saved);
}

fn prunable(messages: &[Held]) -> u64 {
    let saving = |text: &str| prune(text).map(|short| (text.len() - short.len()) as u64 / 4);
    messages.iter().filter_map(|held| tool_text(&held.message)).filter_map(saving).sum()
}

/// Prunes the long tool results if that is enough, and gives the first message that stays after a
/// summary if it is not. A summary goes first and only the kept messages are pruned after it,
/// because pruning changes the history and a summary request after it would miss the prompt cache
/// of the server. Only a request that the server refused as too long prunes everything first.
pub(crate) fn prune_or_cut(h: &mut History<'_>, spec: &Spec, measure: u64, force: bool) -> Option<usize> {
    if force || measure.saturating_sub(prunable(h.messages)) < spec.threshold {
        prune_from(h, 0);
        if !force {
            return None;
        }
    }
    let cut = first_kept(h.messages, if force { 0 } else { spec.retain });
    if cut == 0 {
        prune_from(h, 0);
        return None;
    }
    Some(cut)
}

/// Replaces the messages before `cut` with a summary. `instructions` go after the request for the
/// summary.
pub(crate) async fn replace_with_summary(mut h: History<'_>, m: Model<'_>, cut: usize, system: String, tools: Vec<Value>, instructions: Option<String>) -> anyhow::Result<Outcome> {
    let id = uuid::Uuid::new_v4().to_string();
    h.session.compaction_start(&id, h.turn);
    let mut messages = vec![Message::System(system)];
    messages.extend(h.messages.iter().take(cut).map(|held| held.message.clone()));
    let request = m.prompts.get(Text::CompactionRequest);
    let request = match instructions {
        Some(more) => format!("{request}\n\n{more}"),
        None => request.to_string(),
    };
    messages.push(Message::user(request));
    let reply = match summarize(&m, &messages, &tools, h.usage).await {
        Ok(reply) => reply,
        Err(e) => {
            h.session.compaction_end(&id, h.turn, true);
            return Err(e);
        }
    };
    let summary = reply.text.trim().to_string();
    if summary.is_empty() || reply.cut_at_limit() {
        h.session.compaction_end(&id, h.turn, true);
        prune_from(&mut h, 0);
        return Ok(Outcome::Pruned);
    }
    let checkpoint = checkpoint(m.prompts, &summary);
    let kept: Vec<u64> = h.messages.iter().skip(cut).map(|held| held.seq).collect();
    let seq = h.session.compaction_summary(&id, &summary, &reply.usage, &kept, &checkpoint);
    h.session.compaction_end(&id, h.turn, false);
    let tail = h.messages.split_off(cut);
    *h.messages = vec![Held { seq, message: Message::user(checkpoint) }];
    h.messages.extend(tail);
    // The next request starts a new prompt with the checkpoint, so pruning the kept part costs
    // no cache.
    prune_from(&mut h, 1);
    *h.last_prompt = 0;
    *h.sent_len = 0;
    Ok(Outcome::Summarized(summary))
}

/// Asks for the summary with the same tools, model setting and history as the requests of the
/// agent, so that the server can use its prompt cache. A model that still calls a tool gets a
/// second request that forbids tools.
async fn summarize(m: &Model<'_>, messages: &[Message], tools: &[Value], usage: &mut llm::Totals) -> anyhow::Result<Reply> {
    let request = wire::Request { endpoint: m.endpoint, model: m.entry, choice: m.choice, messages, tools, max_tokens: Some(m.policy.1) };
    let mut body = request.body();
    let reply = llm::complete(m.client, m.endpoint, &body).await?;
    llm::count(usage, &reply.usage);
    if reply.calls.is_empty() {
        return Ok(reply);
    }
    wire::without_tool_calls(&mut body);
    let reply = llm::complete(m.client, m.endpoint, &body).await?;
    llm::count(usage, &reply.usage);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_of_text_that_the_conversation_holds_gets_a_note_once() {
        let tool = |seq: u64, text: &str| Held { seq, message: Message::Tool { call_id: format!("c{seq}"), text: text.into() } };
        let file = "1: line\n".repeat(200);
        let other = "1: other\n".repeat(200);
        let mut history = vec![Held { seq: 1, message: Message::user(file.clone()) }, tool(2, &other)];
        assert_eq!(repeated_read(&history, &file), None, "only an answer of a tool counts");
        history.push(tool(3, &file));
        let note = repeated_read(&history, &file).unwrap();
        assert!(note.starts_with("[You read exactly these lines before") && note.contains("1600 characters"), "{note}");
        assert_eq!(repeated_read(&history, &format!("{file}1: new\n")), None, "a changed file gives its text");
        assert_eq!(repeated_read(&[tool(1, "short"), tool(2, "short")], "short"), None, "a short answer is not worth a note");
        history.push(tool(4, &note));
        assert_eq!(repeated_read(&history, &file), None, "the same call once more gives the text");
        let pruned = prune(&file).map(|short| vec![tool(5, &short)]).unwrap_or_default();
        assert_eq!(repeated_read(&pruned, &file), None, "a pruned answer no longer holds the text");
    }

    #[test]
    fn a_long_result_keeps_its_head_and_tail() {
        assert_eq!(prune(&"x".repeat(8192)), None);
        let long: String = (0..10_000).map(|n| char::from(b'a' + (n % 26) as u8)).collect();
        let cut = prune(&long).unwrap();
        assert!(cut.starts_with(long.get(..4096).unwrap()) && cut.ends_with(long.get(long.len() - 1024..).unwrap()));
        assert!(cut.contains(PRUNE_MARKER) && cut.chars().count() == 4096 + PRUNE_MARKER.len() + 1024);
    }

    #[test]
    fn the_threshold_and_the_retained_part() {
        // A window of 100000, 8192 reserved for the answer, 12500 headroom (one eighth).
        assert_eq!(spec(100_000, 8192, 12_500), Spec { threshold: 79_308, retain: 14_689 });
        assert_eq!(spec(262_144, 32_000, 32_768).threshold, 197_376);
    }

    #[test]
    fn the_kept_part_starts_at_a_call_and_not_at_its_result() {
        let held = |seq, message| Held { seq, message };
        let tool = |text: &str| Message::Tool { call_id: "c1".into(), text: text.into() };
        let answer = Message::Assistant(wire::Answer { text: "a".repeat(400), ..wire::Answer::default() });
        let history = vec![held(1, Message::user("task")), held(2, answer), held(3, tool(&"r".repeat(400))), held(4, tool("r"))];
        assert_eq!(first_kept(&history, 10), 4, "nothing fits: no message stays");
        assert_eq!(first_kept(&history, 150), 4, "the results alone would lose their call");
        assert_eq!(first_kept(&history, estimate(&history[1..])), 1, "all but the task fit");
        for overflow in [
            "the model server answered 400: This model's maximum context length is 32768 tokens",
            "error: {\"code\": \"context_length_exceeded\"}",
            "the request exceeds the available context size, try increasing it",
            "The input (40000 tokens) is longer than the model's context length (32768 tokens).",
            "prompt is too long: 210000 tokens > 200000 maximum",
            "Too many tokens in the input",
            "input length and `max_tokens` exceed context limit: 197000 + 8192 > 200000",
            "the conversation exceeds the model's context",
            "Context overflow: the request exceeds the context",
            "prompt is too long",
            "Error: input is too long for this model",
        ] {
            assert!(is_overflow(overflow), "{overflow}");
        }
        for other in ["the model server answered 400: bad tool schema", "the model server sent an error: context deadline exceeded", "context canceled", "rate limit exceeded"] {
            assert!(!is_overflow(other), "{other}");
        }
    }
}
