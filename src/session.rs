//! The session file of a worker: the writer of each record and the reader that continues a
//! session. Other programs read the records too, such as an orchestrator, so a field must keep its
//! meaning. `docs/sessions.md` describes the format.
//!
//! Each record is a zstd frame of its own. The frames of a file decode as one text, and a reader
//! sees each record at once.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::wire::{Answer, Call, Lenient, Message, Reasoning, ReasoningForm, Reply, Usage};

pub(crate) const FILE: &str = "session.v4.jsonl.zstd";

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Where a message in the user role comes from. The words are those of the session records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Source {
    /// The task, a message of the caller, or a message of a hook that makes the agent go on.
    User,
    Instructions,
    /// The facts of the session.
    RuntimeContext,
    SkillCatalog,
    /// A notice of a job, a helper or the repeat guard.
    Notice,
    Image,
}

pub(crate) struct Session {
    pub id: String,
    file: File,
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
        let uuid = uuid::Uuid::new_v4().to_string();
        let id = if helper { uuid.clone() } else { format!("session-{uuid}") };
        let dir = sessions.join(&id);
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot make the session folder {}", dir.display()))?;
        let file = OpenOptions::new().create(true).append(true).open(dir.join(FILE))?;
        let mut session = Session { id: id.clone(), file, seq: 0 };
        session.line(&json!({"type": "session", "version": 4, "id": id, "createdAt": now_ms(), "cwd": cwd.to_string_lossy(),
                             "isSeeded": false, "delegationDepth": u8::from(helper)}))?;
        Ok(session)
    }

    pub(crate) fn open(sessions: &Path, id: &str) -> Result<(Session, Replay)> {
        let dir = sessions.join(id);
        let path = dir.join(FILE);
        let text = read_text(&path).with_context(|| format!("no session {id} in {}", sessions.display()))?;
        let replay = Replay::of(&text);
        let file = OpenOptions::new().append(true).open(&path)?;
        Ok((Session { id: id.to_string(), file, seq: replay.next_seq }, replay))
    }

    fn line(&mut self, value: &Value) -> Result<()> {
        let mut text = serde_json::to_string(value)?;
        text.push('\n');
        // One frame and one write for each record, so a reader never sees half of two records.
        self.file.write_all(&zstd::bulk::compress(text.as_bytes(), 1)?)?;
        Ok(())
    }

    /// Writes one record and gives its number. The typed methods below are the only callers, so
    /// that the record format lives in this module, next to its reader.
    fn record(&mut self, kind: &str, data: Value) -> u64 {
        let seq = self.seq;
        self.seq += 1;
        if let Err(e) = self.line(&json!({"type": kind, "seq": seq, "time": now_ms(), "data": data})) {
            eprintln!("crewhand: cannot write the session: {e}");
        }
        seq
    }
}

/// The text of a session file. A frame that a crash cut off ends the text, and the records before
/// it stay.
pub(crate) fn read_text(path: &Path) -> Result<String> {
    use std::io::Read;
    let file = File::open(path)?;
    let mut decoder = zstd::stream::read::Decoder::new(file)?;
    let mut bytes = Vec::new();
    #[expect(clippy::let_underscore_must_use, reason = "a file that ends inside a record still gives the records in front of it")]
    let _ = decoder.read_to_end(&mut bytes);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn text_part(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

/// `reasoningTokens` is there only when the server reported it, so a reader can tell a count of
/// zero from no count.
fn usage_json(usage: &Usage) -> Value {
    let mut json = json!({"inputTokens": usage.input, "outputTokens": usage.output, "cacheReadTokens": usage.cached});
    if let Some(reasoning) = usage.reasoning {
        json["reasoningTokens"] = json!(reasoning);
    }
    json
}

/// One writer for each record kind. The fields are those that the readers of the format use.
impl Session {
    pub(crate) fn system_message(&mut self, text: &str) {
        self.record("system/message", json!({"turn": 1, "step": 1, "message": {"role": "system", "content": text_part(text)}}));
    }

    pub(crate) fn user_message(&mut self, text: &str, source: Source) -> u64 {
        self.record("user/message", json!({"content": text_part(text), "role": "user", "source": {"kind": source}}))
    }

    pub(crate) fn turn_start(&mut self, turn: u64) {
        self.record("turn/start", json!({"turn": turn}));
    }

    pub(crate) fn turn_end(&mut self, turn: u64, reason: Value) {
        self.record("turn/end", json!({"turn": turn, "reason": reason}));
    }

    pub(crate) fn step_start(&mut self, turn: u64, step: u64) {
        self.record("step/start", json!({"turn": turn, "step": step}));
    }

    pub(crate) fn step_end(&mut self, turn: u64, step: u64) {
        self.record("step/end", json!({"turn": turn, "step": step}));
    }

    pub(crate) fn request_header(&mut self, config: Value, tools: &[Value], window: u64) {
        let (provider, model) = (config["provider"].clone(), config["model"].clone());
        self.record("request/header", json!({"header": {"config": config, "tools": tools}}));
        self.record("request/context", json!({"provider": provider, "model": model, "contextWindow": window}));
    }

    /// An answer of the model, with the arguments of each call as they go back to the server, and
    /// the facts of its `reply`. A replay reads the same answer back.
    pub(crate) fn assistant(&mut self, turn: u64, step: u64, answer: &Answer, reply: &Reply) -> u64 {
        let form = reply.reasoning_form.map_or(json!(""), |form| json!(form));
        let mut data = json!({"turn": turn, "step": step, "message": {"role": "assistant", "content": Part::all(answer)}, "usage": usage_json(&reply.usage),
                              "finishReason": reply.finish, "reasoningField": form});
        // Only what the server named, so that a reader can tell a name from no name.
        for (field, name) in [("servedModel", &reply.served.model), ("servedProvider", &reply.served.provider)] {
            if let Some(name) = name {
                data[field] = json!(name);
            }
        }
        self.record("assistant/message", data)
    }

    /// A tool call with its raw arguments, as the model wrote them. No replay reads it.
    pub(crate) fn tool_call(&mut self, turn: u64, step: u64, id: &str, name: &str, arguments: &str) {
        self.record("tool/call", json!({"turn": turn, "step": step, "callId": id, "name": name, "arguments": arguments}));
    }

    /// The result of a call. `changed` are the arguments that it ran with, if they are not those
    /// of the call.
    pub(crate) fn tool_result(&mut self, turn: u64, step: u64, call_id: &str, text: &str, is_error: bool, changed: Option<&Value>) -> u64 {
        let mut data = json!({"turn": turn, "step": step, "message": {"role": "tool", "toolCallId": call_id, "isError": is_error, "content": text_part(text)}});
        if let Some(arguments) = changed {
            data["arguments"] = arguments.clone();
        }
        self.record("tool/result", data)
    }

    pub(crate) fn tool_result_pruned(&mut self, old: u64, call_id: &str, text: &str) {
        self.record("compaction/prune", json!({"shadowedRange": {"start": old, "end": old}, "shadowedSeqs": [old]}));
        self.record(
            "tool/result",
            json!({"replaces": old, "surfaceOp": {"op": "replace", "startSeq": old, "endSeq": old},
                   "message": {"role": "tool", "toolCallId": call_id, "isError": false, "content": text_part(text)}}),
        );
    }

    pub(crate) fn compaction_start(&mut self, id: &str, turn: u64) {
        self.record("compaction/start", json!({"compactionId": id, "turn": turn}));
    }

    pub(crate) fn compaction_end(&mut self, id: &str, turn: u64, failed: bool) {
        self.record("compaction/end", json!({"compactionId": id, "turn": turn, "failed": failed}));
    }

    /// The summary of a compaction. The history keeps the records `kept`, after the checkpoint.
    pub(crate) fn compaction_summary(&mut self, id: &str, summary: &str, usage: &Usage, kept: &[u64], checkpoint: &str) -> u64 {
        self.record(
            "compaction/summary",
            json!({"compactionId": id, "summary": text_part(summary), "usage": usage_json(usage), "keptSeqs": kept, "insertAfter": null, "checkpoint": checkpoint}),
        )
    }

    pub(crate) fn todo_write(&mut self, todos: &Value) {
        self.record("todo/write", json!({"todos": todos}));
    }

    pub(crate) fn agent_cwd(&mut self, cwd: &Path) {
        self.record("agent/cwd", json!({"cwd": cwd}));
    }

    pub(crate) fn subagent_catalog(&mut self, child: &str, name: &str, label: &str, tool: &str, cwd: &Path) {
        self.record("subagent/catalog", json!({"version": 3, "childId": child, "name": name, "label": label, "mode": "continuable", "tool": tool, "cwd": cwd}));
    }
}

#[derive(Default, Debug)]
pub(crate) struct Replay {
    pub history: Vec<Held>,
    pub next_seq: u64,
    pub last_prompt: u64,
    pub helpers: Vec<Value>,
    pub cwd: Option<String>,
}

fn text_parts(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => String::new(),
    }
}

/// A part of the content of an assistant record.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Part {
    Reasoning { text: String },
    Text { text: String },
    ToolCall { id: String, name: String, arguments: String },
}

impl Part {
    fn all(answer: &Answer) -> Vec<Part> {
        let reasoning = answer.reasoning.iter().filter(|r| !r.text.is_empty()).map(|r| Part::Reasoning { text: r.text.clone() });
        let text = (!answer.text.is_empty()).then(|| Part::Text { text: answer.text.clone() });
        let calls = answer.calls.iter().map(|c| Part::ToolCall { id: c.id.clone(), name: c.name.clone(), arguments: c.arguments.clone() });
        reasoning.chain(text).chain(calls).collect()
    }
}

/// The message of an assistant record. Its reasoning keeps the form that the server used: a model
/// that sees earlier turns without their reasoning stops to reason. A record without a form has
/// the default form.
pub(crate) fn assistant_message(content: &Value, reasoning_field: &str) -> Message {
    // A Lenient value takes any JSON, so this never fails.
    let parts: Lenient<Vec<Lenient<Part>>> = Lenient::deserialize(content).unwrap_or_default();
    let mut answer = Answer::default();
    let mut reasoning = String::new();
    for part in parts.0.into_iter().flatten().filter_map(|part| part.0) {
        match part {
            Part::Reasoning { text } => reasoning.push_str(&text),
            Part::Text { text } => answer.text.push_str(&text),
            Part::ToolCall { id, name, arguments } => answer.calls.push(Call { id, name, arguments }),
        }
    }
    answer.reasoning = Reasoning::of(&reasoning, ReasoningForm::parse(reasoning_field));
    Message::Assistant(answer)
}

impl Replay {
    pub(crate) fn of(text: &str) -> Replay {
        let mut replay = Replay::default();
        for line in text.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
            let seq = record["seq"].as_u64().unwrap_or(0);
            if record["seq"].is_u64() {
                replay.next_seq = replay.next_seq.max(seq + 1);
            }
            let data = &record["data"];
            let held = |message| Held { seq, message };
            match record["type"].as_str().unwrap_or("") {
                "user/message" => replay.history.push(held(Message::user(text_parts(&data["content"])))),
                "assistant/message" => {
                    replay.history.push(held(assistant_message(&data["message"]["content"], data["reasoningField"].as_str().unwrap_or(""))));
                    let usage = &data["usage"];
                    replay.last_prompt = usage["inputTokens"].as_u64().unwrap_or(0) + usage["cacheReadTokens"].as_u64().unwrap_or(0);
                }
                "tool/result" if data["replaces"].is_u64() => {
                    // A pruned result takes the place of the full one.
                    let old = data["replaces"].as_u64();
                    if let Some(Held { message: Message::Tool { text, .. }, .. }) = replay.history.iter_mut().find(|h| Some(h.seq) == old) {
                        *text = text_parts(&data["message"]["content"]);
                    }
                }
                "subagent/catalog" => replay.helpers.push(data.clone()),
                "agent/cwd" => replay.cwd = data["cwd"].as_str().map(str::to_string),
                "tool/result" => {
                    let m = &data["message"];
                    let call_id = m["toolCallId"].as_str().unwrap_or_default().to_string();
                    replay.history.push(held(Message::Tool { call_id, text: text_parts(&m["content"]) }));
                }
                "compaction/summary" => {
                    let kept: Vec<u64> = data["keptSeqs"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
                    replay.history.retain(|h| kept.contains(&h.seq));
                    // The summary stands after the task, before the newest messages that stay.
                    let after = data["insertAfter"].as_u64();
                    let at = replay.history.iter().position(|h| Some(h.seq) == after).map_or(0, |i| i + 1);
                    let text = data["checkpoint"].as_str().unwrap_or("").to_string();
                    replay.history.insert(at, held(Message::user(text)));
                    replay.last_prompt = 0;
                }
                _ => {}
            }
        }
        replay.close_open_calls();
        replay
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
    use super::*;
    use crate::wire::Served;

    #[test]
    fn the_reasoning_of_a_record_goes_back_in_the_form_of_its_server() {
        let parts = json!([{"type": "reasoning", "text": "why"}, {"type": "text", "text": "answer"}, {"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"}]);
        let calls = json!([{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}]);
        let thinking = json!({"type": "thinking", "thinking": [{"type": "text", "text": "why"}]});
        assert_eq!(assistant_message(&parts, "thinking").json(), json!({"role": "assistant", "content": [thinking, {"type": "text", "text": "answer"}], "tool_calls": calls}));
        assert_eq!(assistant_message(&parts, "reasoning").json(), json!({"role": "assistant", "content": "answer", "reasoning": "why", "tool_calls": calls}));
        assert_eq!(assistant_message(&parts, "").json(), json!({"role": "assistant", "content": "answer", "reasoning_content": "why", "tool_calls": calls}));
        let only_call = json!([{"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"}]);
        assert_eq!(assistant_message(&only_call, "thinking").json(), json!({"role": "assistant", "content": null, "tool_calls": calls}));
        assert_eq!(
            assistant_message(&json!([{"type": "reasoning", "text": "why"}]), "reasoning_content").json(),
            json!({"role": "assistant", "content": "", "reasoning_content": "why"})
        );
    }

    #[test]
    fn an_answer_without_a_call_has_a_text_even_if_it_is_empty() {
        let thought = json!({"type": "reasoning", "text": "PLAN-1"});
        let call = json!({"type": "tool-call", "id": "c1", "name": "read", "arguments": "{}"});
        assert_eq!(assistant_message(&json!([thought]), "reasoning").json(), json!({"role": "assistant", "content": "", "reasoning": "PLAN-1"}));
        assert_eq!(assistant_message(&json!([]), "").json(), json!({"role": "assistant", "content": ""}));
        assert_eq!(assistant_message(&json!([thought, call]), "").json()["content"], Value::Null);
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
            s.assistant(1, 1, answer, &reply);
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
            s.assistant(1, 1, &answer, &Reply { usage, ..Default::default() });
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
        let served = |model: Option<&str>, provider: Option<&str>| Served { model: model.map(str::to_string), provider: provider.map(str::to_string) };
        for named in [served(Some("deepseek/deepseek-chat"), Some("DeepInfra")), served(Some("gpt-4o-mini-2024-07-18"), None), served(None, None)] {
            s.assistant(1, 1, &answer, &Reply { served: named, ..Default::default() });
        }
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        let records: Vec<Value> = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|r| r["type"] == "assistant/message").map(|r| r["data"].clone()).collect();
        let names = |r: &Value| (r.get("servedModel").cloned(), r.get("servedProvider").cloned());
        assert_eq!(names(&records[0]), (Some(json!("deepseek/deepseek-chat")), Some(json!("DeepInfra"))));
        assert_eq!(names(&records[1]), (Some(json!("gpt-4o-mini-2024-07-18")), None), "a server that names no provider");
        assert_eq!(names(&records[2]), (None, None), "no name, no field");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_are_zstd_frames_that_zstd_reads_as_one_text() {
        let root = std::env::temp_dir().join(format!("crewhand-session-{}", uuid::Uuid::new_v4().simple()));
        let mut s = Session::create(&root, Path::new("/w"), false).unwrap();
        s.record("user/message", json!({"content": [{"type": "text", "text": "<!-- mark -->"}]}));
        let path = root.join(&s.id).join(FILE);
        let text = read_text(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("<!-- mark -->"));
        // A frame cut off by a crash.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&zstd::bulk::compress(b"{\"type\":\"x\"}\n", 1).unwrap()[..6]);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_text(&path).unwrap().lines().count(), 2);
        let (_, replay) = Session::open(&root, &s.id).unwrap();
        assert_eq!(replay.history.len(), 1);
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
        s.request_header(json!({"model": "m"}), &[], 1000);
        let reply = Reply { reasoning: "plan".into(), reasoning_form: Some(ReasoningForm::ReasoningContent), ..Default::default() };
        let call = Call { id: "c1".into(), name: "read".into(), arguments: "{}".into() };
        s.assistant(1, 1, &Answer { reasoning: Reasoning::of("plan", reply.reasoning_form), calls: vec![call], ..Answer::default() }, &reply);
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
        s.turn_end(1, json!({"kind": "completed"}));
        let (_, replay) = Session::open(&root, &s.id).unwrap();
        let shown: Vec<(String, String)> =
            replay.history.iter().map(|h| (h.message.json()["role"].as_str().unwrap().to_string(), h.message.json()["content"].to_string())).collect();
        let expected = [("user", "\"CHECKPOINT\""), ("tool", "\"short\""), ("user", "\"again\"")].map(|(role, content)| (role.to_string(), content.to_string()));
        assert_eq!(shown, expected);
        assert!(task < long && long < after);
        assert_eq!(replay.cwd.as_deref(), Some("/w/sub"));
        assert_eq!(replay.helpers[0]["tool"], "start_researcher");
        let text = read_text(&root.join(&s.id).join(FILE)).unwrap();
        for kind in ["system/message", "request/header", "request/context", "assistant/message", "tool/call", "todo/write", "compaction/prune", "turn/end"] {
            assert!(text.contains(&format!("\"type\":\"{kind}\"")), "{kind}");
        }
        std::fs::remove_dir_all(root).unwrap();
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
        assert_eq!(replay.helpers[0]["name"], "res-a");
        assert_eq!(replay.next_seq, 10);
        assert_eq!(replay.last_prompt, 10);
    }
}
