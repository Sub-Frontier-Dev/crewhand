//! The session file of a worker: the writer of each record and the reader that continues a
//! session. Other programs read the records too, such as an orchestrator, so a field must keep its
//! meaning. `docs/sessions.md` describes the format.
//!
//! Each record is a zstd frame of its own. The frames of a file decode as one text, and a reader
//! sees each record at once.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::wire::{Answer, Call, Lenient, Message, Reasoning, ReasoningForm, Reply, Usage};

/// The types of the records. Their home is the protocol crate, which other programs use too.
pub(crate) use crewhand_protocol::session as record;
pub(crate) use record::Source;

use record::{Assistant, At, Content, Head, HeadKind, Helper, Line, Numbered, Part, Record, Role, Tokens};

pub(crate) const FILE: &str = "session.v4.jsonl.zstd";

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) struct Session {
    pub id: String,
    file: File,
    /// The size of the file up to the end of its last whole record.
    len: u64,
    seq: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Held {
    pub seq: u64,
    pub message: Message,
}

impl Session {
    /// A new session. A helper gets a folder without the `session-` prefix, so that a search for
    /// the session of a worker never finds a helper.
    pub(crate) fn create(sessions: &Path, cwd: &Path, helper: bool) -> Result<Session> {
        Session::start(sessions, cwd, helper, BTreeMap::new())
    }

    /// A new session of a worker, with the labels of the config in its head.
    pub(crate) fn create_labeled(sessions: &Path, cwd: &Path, labels: &BTreeMap<String, String>) -> Result<Session> {
        Session::start(sessions, cwd, false, labels.clone())
    }

    fn start(sessions: &Path, cwd: &Path, helper: bool, labels: BTreeMap<String, String>) -> Result<Session> {
        let uuid = uuid::Uuid::new_v4().to_string();
        let id = if helper { uuid.clone() } else { format!("session-{uuid}") };
        let dir = sessions.join(&id);
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot make the session folder {}", dir.display()))?;
        let file = OpenOptions::new().create(true).append(true).open(dir.join(FILE))?;
        let mut session = Session { id: id.clone(), file, len: 0, seq: 0 };
        let head = Head {
            kind: HeadKind::Session,
            version: record::VERSION,
            id,
            created_at: now_ms(),
            cwd: cwd.to_string_lossy().into_owned(),
            is_seeded: false,
            delegation_depth: u8::from(helper),
            labels,
        };
        session.line(&head)?;
        Ok(session)
    }

    /// Continues a session. A part of a record at the end of the file goes, because a program that
    /// reads all frames as one stream would stop there and miss each record behind it.
    pub(crate) fn open(sessions: &Path, id: &str) -> Result<(Session, Replay)> {
        let path = sessions.join(id).join(FILE);
        let bytes = std::fs::read(&path).with_context(|| format!("no session {id} in {}", sessions.display()))?;
        let whole = whole_records(&bytes);
        if whole.end == 0 {
            bail!("the session file {} holds no whole record", path.display());
        }
        let file = OpenOptions::new().append(true).open(&path).with_context(|| format!("cannot open the session file {}", path.display()))?;
        if whole.end < bytes.len() {
            eprintln!("crewhand: the last record of the session {id} was cut off, so the session goes on without it");
            file.set_len(whole.end as u64).with_context(|| format!("cannot cut the session file {}", path.display()))?;
        }
        let replay = Replay::of(&whole.text);
        Ok((Session { id: id.to_string(), file, len: whole.end as u64, seq: replay.next_seq }, replay))
    }

    fn line(&mut self, value: &impl Serialize) -> Result<()> {
        // Through a JSON value, which keeps the keys of each object in the order of their names.
        // The order of a file then does not depend on the order of the fields of a type.
        let mut text = serde_json::to_string(&serde_json::to_value(value)?)?;
        text.push('\n');
        // One frame and one write for each record, so a reader never sees half of two records.
        let frame = zstd::bulk::compress(text.as_bytes(), 1)?;
        self.len = append(&mut self.file, self.len, &frame, |file, len| file.set_len(len))?;
        Ok(())
    }

    /// Writes one record and gives its number. The typed methods below are the only callers, so
    /// that the record format lives in this module, next to its reader.
    fn record(&mut self, record: Record) -> u64 {
        let seq = self.seq;
        self.seq += 1;
        if let Err(e) = self.line(&Line { seq, time: now_ms(), record }) {
            eprintln!("crewhand: cannot write the session: {e}");
        }
        seq
    }
}

/// Adds a frame to a file of the size `len` and gives the new size. A full disk can take a part of the
/// frame, and the next record must not stand behind it, so `cut` then sets the file back to `len`.
fn append<W: Write>(file: &mut W, len: u64, frame: &[u8], cut: impl FnOnce(&mut W, u64) -> std::io::Result<()>) -> Result<u64> {
    if let Err(e) = file.write_all(frame) {
        cut(file, len).with_context(|| format!("cannot take back a part of a record after the error: {e}"))?;
        return Err(e.into());
    }
    Ok(len + frame.len() as u64)
}

/// The records of a session file that are whole.
struct WholeRecords {
    text: String,
    /// Where the last one ends in the file.
    end: usize,
}

/// Reads the frames one by one. A frame that a crash cut off is left out, and the reading goes on
/// at the next start of a frame.
fn whole_records(bytes: &[u8]) -> WholeRecords {
    let (mut text, mut end, mut at) = (Vec::new(), 0, 0);
    while let Some(rest) = bytes.get(at..).filter(|rest| !rest.is_empty()) {
        let frame = zstd::zstd_safe::find_frame_compressed_size(rest).ok().and_then(|size| rest.get(..size)).filter(|frame| !borrows(frame, rest));
        if let Some((size, record)) = frame.and_then(|frame| Some((frame.len(), zstd::stream::decode_all(frame).ok()?))) {
            text.extend_from_slice(&record);
            at += size;
            end = at;
        } else if let Some(next) = rest.windows(FRAME_START.len()).skip(1).position(|start| start == FRAME_START) {
            at += next + 1;
        } else {
            break;
        }
    }
    WholeRecords { text: String::from_utf8_lossy(&text).into_owned(), end }
}

/// Whether the frame at the start of `rest` was cut off and took its missing bytes from the frames
/// behind it. A frame of a session has no checksum, so zstd reads such a mix without an error. Its
/// end then lies inside another frame: a start of a frame stands in it, and none behind it.
fn borrows(frame: &[u8], rest: &[u8]) -> bool {
    let behind = rest.get(frame.len()..).unwrap_or_default();
    let starts_inside = || rest.windows(FRAME_START.len()).take(frame.len()).skip(1).any(|start| start == FRAME_START);
    !behind.is_empty() && !behind.starts_with(&FRAME_START) && starts_inside()
}

/// The magic number of a zstd frame, as RFC 8878 gives it.
const FRAME_START: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The text of a session file, for the tests.
#[cfg(test)]
pub(crate) fn read_text(path: &Path) -> Result<String> {
    Ok(whole_records(&std::fs::read(path)?).text)
}

fn tokens(usage: &Usage) -> Tokens {
    Tokens { input_tokens: usage.input, output_tokens: usage.output, cache_read_tokens: usage.cached, reasoning_tokens: usage.reasoning }
}

fn tool_message(call_id: &str, text: &str, is_error: bool) -> record::ToolMessage {
    record::ToolMessage { role: Role::Tool, tool_call_id: call_id.to_string(), is_error, content: Content::of(text) }
}

/// One writer for each record kind. The fields are those that the readers of the format use.
impl Session {
    pub(crate) fn system_message(&mut self, text: &str) {
        self.record(Record::SystemMessage(At { turn: 1, step: 1, message: record::Text { role: Role::System, content: Content::of(text) } }));
    }

    pub(crate) fn user_message(&mut self, text: &str, source: Source) -> u64 {
        self.record(Record::UserMessage(record::User { content: Content::of(text), role: Role::User, source: Some(record::SourceOf { kind: source }) }))
    }

    pub(crate) fn turn_start(&mut self, turn: u64) {
        self.record(Record::TurnStart { turn });
    }

    pub(crate) fn turn_end(&mut self, turn: u64, reason: record::Reason) {
        self.record(Record::TurnEnd { turn, reason });
    }

    pub(crate) fn step_start(&mut self, turn: u64, step: u64) {
        self.record(Record::StepStart { turn, step });
    }

    pub(crate) fn step_end(&mut self, turn: u64, step: u64) {
        self.record(Record::StepEnd { turn, step });
    }

    pub(crate) fn request_header(&mut self, config: record::RequestConfig, tools: &[Value], window: u64) {
        let context = record::Context { provider: config.provider.clone(), model: config.model.clone(), context_window: window };
        self.record(Record::RequestHeader { header: record::Header { config, tools: tools.to_vec() } });
        self.record(Record::RequestContext(context));
    }

    /// An answer of the model, with the arguments of each call as they go back to the server, and
    /// the facts of its `reply`. A replay reads the same answer back.
    /// `replay` is the verdict that the request of this answer gave on the reasoning of the answer before.
    pub(crate) fn assistant(&mut self, turn: u64, step: u64, answer: &Answer, reply: &Reply, replay: Option<&record::ReplayCheck>) -> u64 {
        let message = record::Answered { role: Role::Assistant, content: parts_of(answer).into_iter().map(|part| Lenient(Some(part))).collect() };
        self.record(Record::AssistantMessage(Box::new(Assistant {
            turn,
            step,
            message,
            usage: tokens(&reply.usage),
            finish_reason: reply.finish.clone(),
            reasoning_field: reply.reasoning_form,
            served_model: reply.served.model.clone(),
            served_provider: reply.served.provider.clone(),
            served_headers: reply.served.headers.clone(),
            reasoning_replay: replay.cloned(),
        })))
    }

    /// A tool call with its raw arguments, as the model wrote them. No replay reads it.
    pub(crate) fn tool_call(&mut self, turn: u64, step: u64, id: &str, name: &str, arguments: &str) {
        self.record(Record::ToolCall(record::Called { turn, step, call_id: id.to_string(), name: name.to_string(), arguments: arguments.to_string() }));
    }

    /// The result of a call. `changed` are the arguments that it ran with, if they are not those
    /// of the call.
    pub(crate) fn tool_result(&mut self, turn: u64, step: u64, call_id: &str, text: &str, is_error: bool, changed: Option<&Value>) -> u64 {
        let message = tool_message(call_id, text, is_error);
        self.record(Record::ToolResult(record::ToolResult { turn: Some(turn), step: Some(step), message, arguments: changed.cloned(), replaces: None, surface_op: None }))
    }

    pub(crate) fn tool_result_pruned(&mut self, old: u64, call_id: &str, text: &str) {
        self.record(Record::CompactionPrune(record::Pruned { shadowed_range: record::Span { start: old, end: old }, shadowed_seqs: vec![old] }));
        let surface_op = Some(record::SurfaceOp { op: "replace".into(), start_seq: old, end_seq: old });
        self.record(Record::ToolResult(record::ToolResult {
            turn: None,
            step: None,
            message: tool_message(call_id, text, false),
            arguments: None,
            replaces: Some(old),
            surface_op,
        }));
    }

    pub(crate) fn compaction_start(&mut self, id: &str, turn: u64) {
        self.record(Record::CompactionStart(record::Compaction { compaction_id: id.to_string(), turn }));
    }

    pub(crate) fn compaction_end(&mut self, id: &str, turn: u64, failed: bool) {
        self.record(Record::CompactionEnd(record::CompactionEnd { compaction_id: id.to_string(), turn, failed }));
    }

    /// The summary of a compaction. The history keeps the records `kept`, after the checkpoint.
    pub(crate) fn compaction_summary(&mut self, id: &str, summary: &str, usage: &Usage, kept: &[u64], checkpoint: &str) -> u64 {
        self.record(Record::CompactionSummary(record::Summary {
            compaction_id: id.to_string(),
            summary: Content::of(summary),
            usage: tokens(usage),
            kept_seqs: kept.to_vec(),
            insert_after: None,
            checkpoint: checkpoint.to_string(),
        }))
    }

    pub(crate) fn todo_write(&mut self, todos: &Value) {
        self.record(Record::TodoWrite { todos: todos.clone() });
    }

    pub(crate) fn agent_cwd(&mut self, cwd: &Path) {
        self.record(Record::AgentCwd { cwd: cwd.to_path_buf() });
    }

    pub(crate) fn subagent_catalog(&mut self, child: &str, name: &str, label: &str, tool: &str, cwd: &Path) {
        let helper = Helper {
            version: 3,
            child_id: child.to_string(),
            name: name.to_string(),
            label: label.to_string(),
            mode: "continuable".into(),
            tool: tool.to_string(),
            cwd: Some(cwd.to_path_buf()),
        };
        self.record(Record::SubagentCatalog(helper));
    }
}

#[derive(Default, Debug)]
pub(crate) struct Replay {
    pub history: Vec<Held>,
    pub next_seq: u64,
    pub last_prompt: u64,
    pub helpers: Vec<Helper>,
    pub cwd: Option<String>,
    /// The last verdict on the replay of reasoning, and how often the session turned to `not-counted`.
    pub reasoning_replay: Option<record::ReplayCheck>,
    pub turns_to_not_counted: u64,
}

/// The parts of an answer in the order of a record: the reasoning, the text, the calls.
fn parts_of(answer: &Answer) -> Vec<Part> {
    let reasoning = answer.reasoning.iter().filter(|r| !r.text.is_empty()).map(|r| Part::Reasoning { text: r.text.clone() });
    let text = (!answer.text.is_empty()).then(|| Part::Text { text: answer.text.clone() });
    let calls = answer.calls.iter().map(|c| Part::ToolCall { id: c.id.clone(), name: c.name.clone(), arguments: c.arguments.clone() });
    reasoning.chain(text).chain(calls).collect()
}

/// The message of an assistant record. Its reasoning keeps the form that the server used: a model
/// that sees earlier turns without their reasoning stops to reason. A record without a form has
/// the default form.
pub(crate) fn assistant_message(parts: Vec<Lenient<Part>>, form: Option<ReasoningForm>) -> Message {
    let mut answer = Answer::default();
    let mut reasoning = String::new();
    for part in parts.into_iter().filter_map(|part| part.0) {
        match part {
            Part::Reasoning { text } => reasoning.push_str(&text),
            Part::Text { text } => answer.text.push_str(&text),
            Part::ToolCall { id, name, arguments } => answer.calls.push(Call { id, name, arguments }),
        }
    }
    answer.reasoning = Reasoning::of(&reasoning, form);
    Message::Assistant(answer)
}

impl Replay {
    pub(crate) fn of(text: &str) -> Replay {
        let mut replay = Replay::default();
        for line in text.lines() {
            let Ok(Line { seq, record, .. }) = serde_json::from_str::<Line>(line) else {
                // A record that this version cannot read still has its number.
                if let Ok(Numbered { seq: Lenient(Some(seq)) }) = serde_json::from_str::<Numbered>(line) {
                    replay.next_seq = replay.next_seq.max(seq + 1);
                }
                continue;
            };
            replay.next_seq = replay.next_seq.max(seq + 1);
            replay.take(seq, record);
        }
        replay.close_open_calls();
        replay
    }

    fn take(&mut self, seq: u64, record: Record) {
        let held = |message| Held { seq, message };
        match record {
            Record::UserMessage(user) => self.history.push(held(Message::user(user.content.text()))),
            Record::AssistantMessage(assistant) => {
                self.last_prompt = assistant.usage.input_tokens + assistant.usage.cache_read_tokens;
                if let Some(check) = assistant.reasoning_replay {
                    self.turns_to_not_counted += u64::from(check.turned && check.session == record::ReplayVerdict::NotCounted);
                    self.reasoning_replay = Some(check);
                }
                self.history.push(held(assistant_message(assistant.message.content, assistant.reasoning_field)));
            }
            Record::ToolResult(result) => match result.replaces {
                // A pruned result takes the place of the full one. A number can stand twice in a
                // file with a broken record, and the prune means the newer one.
                Some(old) => {
                    if let Some(Held { message: Message::Tool { text, .. }, .. }) = self.history.iter_mut().rev().find(|h| h.seq == old) {
                        *text = result.message.content.text();
                    }
                }
                None => self.history.push(held(Message::Tool { call_id: result.message.tool_call_id, text: result.message.content.text() })),
            },
            Record::SubagentCatalog(helper) => self.helpers.push(helper),
            Record::AgentCwd { cwd } => self.cwd = Some(cwd.to_string_lossy().into_owned()),
            Record::CompactionSummary(summary) => {
                self.history.retain(|h| summary.kept_seqs.contains(&h.seq));
                // The summary stands after the task, before the newest messages that stay.
                let at = self.history.iter().position(|h| Some(h.seq) == summary.insert_after).map_or(0, |i| i + 1);
                self.history.insert(at, held(Message::user(summary.checkpoint)));
                self.last_prompt = 0;
            }
            Record::SystemMessage(_)
            | Record::TurnStart { .. }
            | Record::TurnEnd { .. }
            | Record::StepStart { .. }
            | Record::StepEnd { .. }
            | Record::RequestHeader { .. }
            | Record::RequestContext(_)
            | Record::ToolCall(_)
            | Record::CompactionPrune(_)
            | Record::CompactionStart(_)
            | Record::CompactionEnd(_)
            | Record::TodoWrite { .. } => {}
        }
    }

    /// A tool call without a result, from a stop in the middle of a step, gets one. The API
    /// refuses a history with an open call.
    fn close_open_calls(&mut self) {
        let mut at = 0;
        while let Some(held) = self.history.get(at) {
            let seq = held.seq;
            let calls: Vec<String> = match &held.message {
                Message::Assistant(answer) => answer.calls.iter().map(|c| c.id.clone()).collect(),
                Message::System(_) | Message::User { .. } | Message::Tool { .. } => Vec::new(),
            };
            let mut next = at + 1;
            let mut answered = Vec::new();
            while let Some(Held { message: Message::Tool { call_id, .. }, .. }) = self.history.get(next) {
                answered.push(call_id.clone());
                next += 1;
            }
            for id in calls.iter().filter(|id| !answered.contains(id)) {
                let text = "This tool call did not run: the harness stopped before it, or its arguments were not valid JSON.";
                let result = Message::Tool { call_id: id.clone(), text: text.to_string() };
                self.history.insert(next, Held { seq, message: result });
                next += 1;
            }
            at = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::wire::Served;

    fn message(parts: &Value, form: &str) -> Message {
        assistant_message(serde_json::from_value(parts.clone()).unwrap(), ReasoningForm::parse(form))
    }

    #[test]
    fn the_reasoning_of_a_record_goes_back_in_the_form_of_its_server() {
        let parts = json!([{"type": "reasoning", "text": "why"}, {"type": "text", "text": "answer"}, {"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"}]);
        let calls = json!([{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}]);
        let thinking = json!({"type": "thinking", "thinking": [{"type": "text", "text": "why"}]});
        assert_eq!(message(&parts, "thinking").json(), json!({"role": "assistant", "content": [thinking, {"type": "text", "text": "answer"}], "tool_calls": calls}));
        assert_eq!(message(&parts, "reasoning").json(), json!({"role": "assistant", "content": "answer", "reasoning": "why", "tool_calls": calls}));
        assert_eq!(message(&parts, "").json(), json!({"role": "assistant", "content": "answer", "reasoning_content": "why", "tool_calls": calls}));
        let only_call = json!([{"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"}]);
        assert_eq!(message(&only_call, "thinking").json(), json!({"role": "assistant", "content": null, "tool_calls": calls}));
        assert_eq!(message(&json!([{"type": "reasoning", "text": "why"}]), "reasoning_content").json(), json!({"role": "assistant", "content": "", "reasoning_content": "why"}));
    }

    #[test]
    fn an_answer_without_a_call_has_a_text_even_if_it_is_empty() {
        let thought = json!({"type": "reasoning", "text": "PLAN-1"});
        let call = json!({"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"});
        assert_eq!(message(&json!([thought]), "reasoning").json(), json!({"role": "assistant", "content": "", "reasoning": "PLAN-1"}));
        assert_eq!(message(&json!([]), "").json(), json!({"role": "assistant", "content": ""}));
        assert_eq!(message(&json!([thought, call]), "").json()["content"], Value::Null);
    }

    #[test]
    fn a_replay_reads_back_the_answer_that_the_record_holds() {
        let root = std::env::temp_dir().join(format!("crewhand-answers-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let call = |id: &str| Call { id: id.into(), name: "read".into(), arguments: "{\"file_path\": \"a\"}".into() };
        let reasoning = |text: &str, form| Some(Reasoning { text: text.into(), form: Some(form) });
        let answers = [
            Answer { text: "a".into(), reasoning: reasoning("why", ReasoningForm::Thinking), calls: vec![call("c1")] },
            Answer { text: "b".into(), reasoning: reasoning("so", ReasoningForm::Reasoning), calls: Vec::new() },
            Answer { text: String::new(), reasoning: reasoning("then", ReasoningForm::ReasoningText), calls: vec![call("c2"), call("c3")] },
            Answer { text: "plain".into(), ..Answer::default() },
            Answer { text: "old".into(), reasoning: Some(Reasoning { text: "unmarked".into(), form: None }), calls: Vec::new() },
        ];
        for answer in &answers {
            let reply = Reply {
                reasoning: answer.reasoning.as_ref().map(|r| r.text.clone()).unwrap_or_default(),
                reasoning_form: answer.reasoning.as_ref().and_then(|r| r.form),
                ..Reply::default()
            };
            s.assistant(1, 1, answer, &reply, None);
        }
        let (_, replay) = Session::open(&root, &s.id).unwrap();
        let read: Vec<Message> = replay.history.into_iter().map(|h| h.message).filter(|m| matches!(m, Message::Assistant(_))).collect();
        let written: Vec<Message> = answers.into_iter().map(Message::Assistant).collect();
        assert_eq!(read, written);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_usage_of_a_record_holds_the_reasoning_tokens_only_when_the_server_reported_them() {
        let root = std::env::temp_dir().join(format!("crewhand-usage-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let answer = Answer { text: "ok".into(), ..Answer::default() };
        for reasoning in [Some(30), Some(0), None] {
            let usage = Usage { input: 5, output: 40, cached: 2, reasoning };
            s.assistant(1, 1, &answer, &Reply { usage, ..Default::default() }, None);
        }
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        let usages: Vec<Value> =
            text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["type"] == "assistant/message").map(|r| r["data"]["usage"].clone()).collect();
        assert_eq!(usages[0], json!({"inputTokens": 5, "outputTokens": 40, "cacheReadTokens": 2, "reasoningTokens": 30}));
        assert_eq!(usages[1]["reasoningTokens"], 0);
        assert_eq!(usages[2], json!({"inputTokens": 5, "outputTokens": 40, "cacheReadTokens": 2}), "no count, no field");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_record_of_an_answer_holds_the_model_and_the_provider_that_the_server_named() {
        let root = std::env::temp_dir().join(format!("crewhand-served-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let answer = Answer { text: "ok".into(), ..Answer::default() };
        let served = |model: Option<&str>, provider: Option<&str>, headers: &[(&str, &str)]| Served {
            model: model.map(str::to_string),
            provider: provider.map(str::to_string),
            headers: headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
        };
        let gateway = [("X-Request-Id", "req-7"), ("x-upstream", "b2")];
        for named in [served(Some("deepseek/deepseek-chat"), Some("DeepInfra"), &gateway), served(Some("gpt-4o-mini-2024-07-18"), None, &[]), served(None, None, &[])] {
            s.assistant(1, 1, &answer, &Reply { served: named, ..Default::default() }, None);
        }
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        let records: Vec<Value> = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["type"] == "assistant/message").map(|r| r["data"].clone()).collect();
        let names = |r: &Value| (r.get("servedModel").cloned(), r.get("servedProvider").cloned(), r.get("servedHeaders").cloned());
        assert_eq!(names(&records[0]), (Some(json!("deepseek/deepseek-chat")), Some(json!("DeepInfra")), Some(json!({"X-Request-Id": "req-7", "x-upstream": "b2"}))));
        assert_eq!(names(&records[1]), (Some(json!("gpt-4o-mini-2024-07-18")), None, None), "a server that names no provider");
        assert_eq!(names(&records[2]), (None, None, None), "no name, no field");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_verdict_on_the_replay_of_reasoning_is_in_the_record_of_the_answer_and_a_continued_session_reads_the_last() {
        use record::{ReplayCheck, ReplayVerdict};
        let root = std::env::temp_dir().join(format!("crewhand-replay-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let answer = Answer { text: "ok".into(), ..Answer::default() };
        let check = |step, session, turned| ReplayCheck {
            step,
            verdict: ReplayVerdict::NotCounted,
            reasoning_tokens: 4052,
            counted_tokens: 65,
            bytes_per_token: 3.86,
            session,
            counted_steps: 0,
            not_counted_steps: step,
            turned,
        };
        let checks =
            [None, Some(check(1, ReplayVerdict::CannotTell, false)), Some(check(3, ReplayVerdict::NotCounted, true)), Some(check(4, ReplayVerdict::NotCounted, false)), None];
        for replay in &checks {
            s.assistant(1, 1, &answer, &Reply::default(), replay.as_ref());
        }
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        let records: Vec<Value> = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["type"] == "assistant/message").map(|r| r["data"].clone()).collect();
        assert_eq!(records[0].get("reasoningReplay"), None, "no verdict, no field");
        assert_eq!(
            records[2]["reasoningReplay"],
            json!({"step": 3, "verdict": "not-counted", "reasoningTokens": 4052, "countedTokens": 65, "bytesPerToken": 3.86, "session": "not-counted", "countedSteps": 0, "notCountedSteps": 3, "turned": true})
        );
        assert_eq!(records[3]["reasoningReplay"].get("turned"), None, "a check that turns nothing leaves the field out");
        let (_, replay) = Session::open(&root, &s.id).unwrap();
        assert_eq!((replay.reasoning_replay, replay.turns_to_not_counted), (Some(check(4, ReplayVerdict::NotCounted, false)), 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_are_zstd_frames_that_zstd_reads_as_one_text() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        s.user_message("<!-- mark -->", Source::User);
        let path = root.join(&s.id).join(FILE);
        let text = read_text(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("<!-- mark -->"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The texts of the user in a session.
    fn said(replay: &Replay) -> Vec<String> {
        replay.history.iter().map(|held| held.message.json()["content"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_session_goes_on_behind_a_record_that_was_cut_off_and_loses_none_after_it() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        let long = format!("{{\"type\":\"user/message\",\"text\":\"{}\"}}\n", (0..400).map(|n| n.to_string()).collect::<String>());
        let frame = zstd::bulk::compress(long.as_bytes(), 1).unwrap();
        // Cut inside the magic number, the head of the frame, its content, and one byte before its end.
        for cut in [1, 3, 6, frame.len() / 2, frame.len() - 1] {
            let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
            s.user_message("before", Source::User);
            let path = root.join(&s.id).join(FILE);
            let whole = std::fs::read(&path).unwrap();
            std::fs::write(&path, [whole.as_slice(), &frame[..cut]].concat()).unwrap();
            assert_eq!(read_text(&path).unwrap().lines().count(), 2, "cut at {cut}");
            let (mut again, replay) = Session::open(&root, &s.id).unwrap();
            assert_eq!(said(&replay), ["before"], "cut at {cut}");
            assert_eq!(std::fs::read(&path).unwrap(), whole, "only the part of a record goes, cut at {cut}");
            again.user_message("after", Source::User);
            again.user_message("last", Source::User);
            // As another program reads the file: all frames as one stream.
            let stream = zstd::stream::decode_all(File::open(&path).unwrap()).unwrap();
            assert_eq!(String::from_utf8(stream).unwrap().lines().count(), 4, "cut at {cut}");
            assert_eq!(said(&Session::open(&root, &s.id).unwrap().1), ["before", "after", "last"], "cut at {cut}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_record_in_the_middle_of_a_file_hides_none_behind_it() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let path = root.join(&s.id).join(FILE);
        let mut frame = |write: &dyn Fn(&mut Session)| {
            let before = std::fs::read(&path).unwrap().len();
            write(&mut s);
            std::fs::read(&path).unwrap().split_off(before)
        };
        let before = [
            std::fs::read(&path).unwrap(),
            frame(&|s| {
                s.user_message("before", Source::User);
            }),
        ]
        .concat();
        // zstd keeps a short record as it is and packs a long one, and the two break in different ways.
        let torn = [
            frame(&|s| s.turn_start(1)),
            frame(&|s| {
                s.user_message(&"torn ".repeat(200), Source::User);
            }),
        ];
        let behind = [
            frame(&|s| s.turn_start(2)),
            frame(&|s| {
                s.user_message("after", Source::User);
            }),
            frame(&|s| {
                s.user_message("last", Source::User);
            }),
        ]
        .concat();
        for (record, cut) in torn.iter().flat_map(|record| (1..record.len()).map(move |cut| (record, cut))) {
            let bytes = [before.as_slice(), &record[..cut], &behind].concat();
            std::fs::write(&path, &bytes).unwrap();
            let (_, replay) = Session::open(&root, &s.id).unwrap();
            assert_eq!(said(&replay), ["before", "after", "last"], "cut at {cut} of {}", record.len());
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "a file that ends with a whole record stays as it is");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_write_that_fails_leaves_no_part_of_its_record() {
        /// A disk with room for a number of bytes.
        struct Disk {
            bytes: Vec<u8>,
            room: usize,
        }
        impl Write for Disk {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let taken = bytes.len().min(self.room - self.bytes.len());
                if taken == 0 {
                    return Err(std::io::ErrorKind::StorageFull.into());
                }
                self.bytes.extend_from_slice(&bytes[..taken]);
                Ok(taken)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let cut = |disk: &mut Disk, len: u64| {
            disk.bytes.truncate(usize::try_from(len).unwrap());
            Ok(())
        };
        let mut disk = Disk { bytes: Vec::new(), room: 10 };
        let len = append(&mut disk, 0, b"first", cut).unwrap();
        assert_eq!(len, 5);
        for frame in ["too long", "123456"] {
            assert!(append(&mut disk, len, frame.as_bytes(), cut).is_err());
            assert_eq!(disk.bytes, b"first");
        }
        assert_eq!(append(&mut disk, len, b"other", cut).unwrap(), 10);
        assert_eq!(disk.bytes, b"firstother");
        let error = append(&mut disk, 10, b"x", |_, _| Err(std::io::ErrorKind::PermissionDenied.into())).unwrap_err();
        assert!(format!("{error:#}").contains("cannot take back a part of a record"), "{error:#}");
    }

    #[test]
    fn a_session_knows_the_size_of_its_file() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        let size = |s: &Session| std::fs::metadata(root.join(&s.id).join(FILE)).unwrap().len();
        assert_eq!(s.len, size(&s));
        s.user_message("a", Source::User);
        assert_eq!(s.len, size(&s));
        let (mut again, _) = Session::open(&root, &s.id).unwrap();
        again.user_message("b", Source::User);
        assert_eq!(again.len, size(&again));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_without_one_whole_record_is_no_session_and_stays() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("s")).unwrap();
        let path = root.join("s").join(FILE);
        for bytes in [b"".as_slice(), b"no session at all", &FRAME_START] {
            std::fs::write(&path, bytes).unwrap();
            let error = Session::open(&root, "s").map(|_| ()).unwrap_err();
            assert!(format!("{error:#}").contains("holds no whole record"), "{error:#}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_record_that_a_continued_session_needs_comes_back() {
        let root = std::env::temp_dir().join(format!("crewhand-records-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        s.system_message("system");
        s.turn_start(1);
        let task = s.user_message("task", Source::User);
        s.step_start(1, 1);
        s.request_header(record::RequestConfig { provider: "p".into(), model: "m".into(), reasoning_effort: None, max_tokens: None }, &[], 1000);
        let reply = Reply { reasoning: "plan".into(), reasoning_form: Some(ReasoningForm::ReasoningContent), ..Default::default() };
        let call = Call { id: "c1".into(), name: "read".into(), arguments: "{}".into() };
        s.assistant(1, 1, &Answer { reasoning: Reasoning::of("plan", reply.reasoning_form), calls: vec![call], ..Answer::default() }, &reply, None);
        s.tool_call(1, 1, "c1", "read", "{\"file_path\": \"a");
        let long = s.tool_result(1, 1, "c1", "long", false, None);
        s.tool_result_pruned(long, "c1", "short");
        s.step_end(1, 1);
        s.todo_write(&json!([]));
        s.agent_cwd(Path::new("/w/sub"));
        s.subagent_catalog("u1", "res-a", "find", "start_researcher", Path::new("/w"));
        s.compaction_start("k", 1);
        s.compaction_summary("k", "sum", &Usage::default(), &[long], "CHECKPOINT");
        s.compaction_end("k", 1, false);
        let after = s.user_message("again", Source::RuntimeContext);
        s.turn_end(1, record::Reason::Completed);
        let (_, replay) = Session::open(&root, &s.id).unwrap();
        let shown: Vec<(String, String)> =
            replay.history.iter().map(|h| (h.message.json()["role"].as_str().unwrap().to_string(), h.message.json()["content"].to_string())).collect();
        let expected = [("user", "\"CHECKPOINT\""), ("tool", "\"short\""), ("user", "\"again\"")].map(|(role, content)| (role.to_string(), content.to_string()));
        assert_eq!(shown, expected);
        assert!(task < long && long < after);
        assert_eq!(replay.cwd.as_deref(), Some("/w/sub"));
        assert_eq!(replay.helpers[0].tool, "start_researcher");
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        for kind in ["system/message", "request/header", "request/context", "assistant/message", "tool/call", "todo/write", "compaction/prune", "turn/end"] {
            assert!(text.contains(&format!("\"type\":\"{kind}\"")), "{kind}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_line_that_the_writer_makes_is_a_record_of_the_format() {
        let root = std::env::temp_dir().join(format!("crewhand-format-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), true).unwrap();
        s.system_message("system");
        s.turn_start(1);
        s.user_message("task", Source::Notice);
        s.step_start(1, 1);
        s.request_header(
            record::RequestConfig { provider: "p".into(), model: "m".into(), reasoning_effort: Some("high".into()), max_tokens: Some(7) },
            &[json!({"name": "read"})],
            1000,
        );
        let call = Call { id: "c1".into(), name: "read".into(), arguments: "{}".into() };
        s.assistant(1, 1, &Answer { text: "t".into(), reasoning: Reasoning::of("plan", None), calls: vec![call] }, &Reply::default(), None);
        s.tool_call(1, 1, "c1", "read", "{}");
        let result = s.tool_result(1, 1, "c1", "long", true, Some(&json!({"file_path": "/y"})));
        s.tool_result_pruned(result, "c1", "short");
        s.step_end(1, 1);
        s.todo_write(&json!([{"content": "x", "status": "pending"}]));
        s.agent_cwd(Path::new("/w/sub"));
        s.subagent_catalog("u1", "res-a", "find", "start_researcher", Path::new("/w"));
        s.compaction_start("k", 1);
        s.compaction_summary("k", "sum", &Usage { input: 1, output: 2, cached: 3, reasoning: Some(4) }, &[result], "CHECKPOINT");
        s.compaction_end("k", 1, true);
        let fault = record::Fault { message: "no".into(), code: Some(record::Code::Unserved(crate::llm::Why::NoService)) };
        s.turn_end(1, record::Reason::Error { error: fault });
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        let mut lines = text.lines();
        let head: Head = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!((head.version, head.delegation_depth, head.cwd.as_str()), (record::VERSION, 1, "/w"));
        let mut kinds = Vec::new();
        for (at, line) in lines.enumerate() {
            let read: Line = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
            assert_eq!(read.seq, at as u64, "the records count from 0");
            // What was read writes the same line again: no field got lost on the way.
            assert_eq!(serde_json::to_value(&read).unwrap(), serde_json::from_str::<Value>(line).unwrap());
            kinds.push(serde_json::from_str::<Value>(line).unwrap()["type"].as_str().unwrap().to_string());
        }
        let expected = "system/message turn/start user/message step/start request/header request/context assistant/message tool/call tool/result compaction/prune tool/result \
                        step/end todo/write agent/cwd subagent/catalog compaction/start compaction/summary compaction/end turn/end";
        assert_eq!(kinds, expected.split_whitespace().collect::<Vec<_>>());
        assert!(text.contains(r#""error":{"code":"NO_SERVICE","message":"no"}"#), "{text}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_head_of_the_session_of_a_worker_holds_the_labels_of_the_config() {
        let root = std::env::temp_dir().join(format!("crewhand-labels-{}", uuid::Uuid::new_v4().simple()));
        let labels: BTreeMap<String, String> = [("role", "reviewer"), ("run", "r 7")].map(|(name, text)| (name.to_string(), text.to_string())).into();
        let head = |session: &Session| serde_json::from_str::<Value>(read_text(&root.join(&session.id).join(FILE)).unwrap().lines().next().unwrap()).unwrap();
        let worker = Session::create_labeled(&root, Path::new("/w"), &labels).unwrap();
        assert_eq!(head(&worker)["labels"], json!({"role": "reviewer", "run": "r 7"}));
        let plain = Session::create_labeled(&root, Path::new("/w"), &BTreeMap::new()).unwrap();
        let helper = Session::create(&root, Path::new("/w"), true).unwrap();
        assert_eq!((head(&plain).get("labels"), head(&helper).get("labels")), (None, None), "no labels, no field");
        // A session with labels is read like any other.
        let (again, replay) = Session::open(&root, &worker.id).unwrap();
        assert_eq!((again.id.as_str(), replay.next_seq), (worker.id.as_str(), 0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_record_that_this_version_cannot_read_is_left_out_and_keeps_its_number() {
        let lines = [
            r#"{"type":"session","version":4,"id":"session-1"}"#,
            r#"{"type":"user/message","seq":1,"data":{"content":"one text"}}"#,
            r#"{"type":"future/kind","seq":2,"data":{"anything":true}}"#,
            r#"{"type":"user/message","seq":3,"data":{"content":7}}"#,
            r#"{"type":"tool/result","seq":"4","data":{"message":{"toolCallId":"c1"}}}"#,
            r#"{"type":"assistant/message","seq":5,"data":{"message":{"content":[{"type":"text","text":"a"},{"type":"future-part","x":1},{"type":"text"}]},"new":"field"}}"#,
            r#"{"seq":9}"#,
            r#"[1, 2]"#,
        ];
        let replay = Replay::of(&lines.join("\n"));
        let texts: Vec<Value> = replay.history.iter().map(|h| h.message.json()["content"].clone()).collect();
        assert_eq!(texts, [json!("one text"), json!("a")], "a text as one piece counts, and a part of an unknown kind loses only itself");
        assert_eq!(replay.next_seq, 10, "the number of a record counts also when the record does not");
    }

    #[test]
    fn a_shorter_result_replaces_the_newer_of_two_records_with_one_number() {
        let result = |call: &str, text: &str, replaces: Option<u64>| {
            json!({"type": "tool/result", "seq": 2 + replaces.map_or(0, |_| 1), "data": {"replaces": replaces, "message": {"toolCallId": call, "content": [{"type": "text", "text": text}]}}}).to_string()
        };
        let calls = r#"{"type":"assistant/message","seq":1,"data":{"message":{"content":[{"type":"tool-call","id":"a","name":"read","arguments":"{}"},{"type":"tool-call","id":"b","name":"read","arguments":"{}"}]}}}"#;
        let lines = [calls.to_string(), result("a", "first", None), result("b", "second", None), result("b", "short", Some(2))];
        let replay = Replay::of(&lines.join("\n"));
        let texts: Vec<Value> = replay.history.iter().map(|h| h.message.json()).filter(|m| m["role"] == "tool").map(|m| m["content"].clone()).collect();
        assert_eq!(texts, [json!("first"), json!("short")]);
    }

    #[test]
    fn a_replay_keeps_the_history_after_a_compaction_and_closes_open_calls() {
        let lines = [
            r#"{"type":"session","id":"session-1"}"#,
            r#"{"type":"user/message","seq":1,"data":{"content":[{"type":"text","text":"task"}]}}"#,
            r#"{"type":"assistant/message","seq":2,"data":{"message":{"content":[{"type":"text","text":"a"}]},"usage":{"inputTokens":5}}}"#,
            r#"{"type":"user/message","seq":3,"data":{"content":[{"type":"text","text":"more"}]}}"#,
            r#"{"type":"compaction/summary","seq":4,"data":{"keptSeqs":[1],"insertAfter":1,"checkpoint":"summary"}}"#,
            r#"{"type":"assistant/message","seq":6,"data":{"reasoningField":"reasoning","message":{"content":[{"type":"reasoning","text":"plan"},{"type":"tool-call","id":"c1","name":"bash","arguments":"{}"}]},"usage":{"inputTokens":9,"cacheReadTokens":1}}}"#,
            r#"{"type":"tool/result","seq":7,"data":{"message":{"toolCallId":"c1","content":[{"type":"text","text":"long"}]}}}"#,
            r#"{"type":"tool/result","seq":8,"data":{"replaces":7,"message":{"toolCallId":"c1","content":[{"type":"text","text":"short"}]}}}"#,
            r#"{"type":"subagent/catalog","seq":9,"data":{"name":"res-a","childId":"u1"}}"#,
            r#"{"type":"assistant/mess"#,
        ];
        let replay = Replay::of(&lines.join("\n"));
        let messages: Vec<Value> = replay.history.iter().map(|h| h.message.json()).collect();
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "user", "assistant", "tool"]);
        assert_eq!(messages[1]["content"], "summary");
        assert_eq!(messages[2]["reasoning"], "plan", "the reasoning goes back in its field");
        assert_eq!(messages[3]["tool_call_id"], "c1");
        assert_eq!(messages[3]["content"], "short", "the pruned result");
        assert_eq!(replay.helpers[0].name, "res-a");
        assert_eq!(replay.next_seq, 10);
        assert_eq!(replay.last_prompt, 10);
    }
}
