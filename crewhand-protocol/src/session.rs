//! The records of a session file as types. This module owns the format of each record kind: the
//! writer and the replay of crewhand use these types, and so can each other reader of a session
//! file. `docs/sessions.md` of crewhand describes the format.
//!
//! A reader takes a missing field as its default. A record of a kind that this version does not
//! know, or with a field in another form, does not parse, and a reader leaves it out.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::ReplayVerdict;
use crate::{Lenient, ReasoningForm, Why};

/// The version of the format that `Head::version` names.
pub const VERSION: u32 = 4;

/// Where a message in the user role comes from. The words are those of the session records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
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

/// The first line of a session file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Head {
    #[serde(rename = "type")]
    pub kind: HeadKind,
    pub version: u32,
    pub id: String,
    pub created_at: u64,
    pub cwd: String,
    pub is_seeded: bool,
    /// 0 for the session of a worker, 1 for that of a helper.
    pub delegation_depth: u8,
    /// The labels that the config gave to the session of the worker. A helper has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// The word that marks the head of a session file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeadKind {
    Session,
}

/// Each line after the head: one record with its number and its time in milliseconds since 1970.
#[derive(Debug, Serialize, Deserialize)]
pub struct Line {
    pub seq: u64,
    #[serde(default)]
    pub time: u64,
    #[serde(flatten)]
    pub record: Record,
}

/// The number of a line whose record does not parse. The next record still gets a higher number.
#[derive(Debug, Deserialize)]
pub struct Numbered {
    #[serde(default)]
    pub seq: Lenient<u64>,
}

/// One record of a session file. Its serde name is the `type` of the line, and its fields are the `data`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Record {
    #[serde(rename = "system/message")]
    SystemMessage(At<Text>),
    #[serde(rename = "user/message")]
    UserMessage(User),
    #[serde(rename = "turn/start")]
    TurnStart { turn: u64 },
    #[serde(rename = "turn/end")]
    TurnEnd { turn: u64, reason: Reason },
    #[serde(rename = "step/start")]
    StepStart { turn: u64, step: u64 },
    #[serde(rename = "step/end")]
    StepEnd { turn: u64, step: u64 },
    #[serde(rename = "request/header")]
    RequestHeader { header: Header },
    #[serde(rename = "request/context")]
    RequestContext(Context),
    #[serde(rename = "assistant/message")]
    AssistantMessage(Box<Assistant>),
    #[serde(rename = "tool/call")]
    ToolCall(Called),
    #[serde(rename = "tool/result")]
    ToolResult(ToolResult),
    #[serde(rename = "compaction/prune")]
    CompactionPrune(Pruned),
    #[serde(rename = "compaction/start")]
    CompactionStart(Compaction),
    #[serde(rename = "compaction/end")]
    CompactionEnd(CompactionEnd),
    #[serde(rename = "compaction/summary")]
    CompactionSummary(Summary),
    #[serde(rename = "todo/write")]
    TodoWrite { todos: Value },
    #[serde(rename = "agent/cwd")]
    AgentCwd { cwd: PathBuf },
    #[serde(rename = "subagent/catalog")]
    SubagentCatalog(Helper),
}

/// The role of a message, in the words of the chat API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

/// The text of a message: a list of parts as this harness writes it, or one text.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Parts(Vec<TextPart>),
    Plain(String),
}

impl Default for Content {
    fn default() -> Content {
        Content::Parts(Vec::new())
    }
}

impl Content {
    pub fn of(text: &str) -> Content {
        Content::Parts(vec![TextPart { kind: "text".into(), text: text.to_string() }])
    }

    /// The text of the parts of type `text`, joined.
    pub fn text(&self) -> String {
        match self {
            Content::Plain(text) => text.clone(),
            Content::Parts(parts) => parts.iter().filter(|part| part.kind == "text").map(|part| part.text.as_str()).collect(),
        }
    }
}

/// One part of the content of a message. Only a part of the type `text` holds text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TextPart {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: String,
}

/// A record of a message with the turn and the step that it belongs to.
#[derive(Debug, Serialize, Deserialize)]
pub struct At<M> {
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub step: u64,
    pub message: M,
}

/// A message of the system role.
#[derive(Debug, Serialize, Deserialize)]
pub struct Text {
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub content: Content,
}

/// A message in the user role, with where it comes from.
#[derive(Debug, Serialize, Deserialize)]
pub struct User {
    #[serde(default)]
    pub content: Content,
    #[serde(default)]
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceOf>,
}

/// Where a user message comes from, as the field `source` holds it.
#[derive(Debug, Serialize, Deserialize)]
pub struct SourceOf {
    pub kind: Source,
}

/// Why a turn ended. A reader must still see the end of the turn in a record of a newer writer, so
/// a kind that this version does not know reads as `Other`. No writer writes `Other`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Reason {
    Completed,
    Error {
        error: Fault,
    },
    #[serde(other)]
    Other,
}

/// The error that ended a turn.
#[derive(Debug, Serialize, Deserialize)]
pub struct Fault {
    pub message: String,
    /// A code that this version does not know reads as no code, and the end of the turn stays.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::lenient")]
    pub code: Option<Code>,
}

/// The kind of an error that ended a turn, for a caller that acts by it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Code {
    MalformedResponse,
    /// The model server did not serve the request, with the word of the reason.
    #[serde(untagged)]
    Unserved(Why),
}

/// What the requests of a session send, written when it changes.
#[derive(Debug, Serialize, Deserialize)]
pub struct Header {
    pub config: RequestConfig,
    #[serde(default)]
    pub tools: Vec<Value>,
}

/// The provider, the model and the limits that the requests of a session name.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestConfig {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

/// The model of the next requests and the size of its context window.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    pub provider: String,
    pub model: String,
    pub context_window: u64,
}

/// An answer of the model with the facts of its reply.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assistant {
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub step: u64,
    pub message: Answered,
    #[serde(default)]
    pub usage: Tokens,
    #[serde(default)]
    pub finish_reason: String,
    /// The form that the server used for the reasoning. An empty word names none.
    #[serde(default, with = "form_word")]
    pub reasoning_field: Option<ReasoningForm>,
    /// Only what the server named, so that a reader can tell a name from no name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_provider: Option<String>,
    /// The headers of the answer that `endpoint.record_headers` names, under the names that the
    /// config gives them. A header that the answer did not have is not there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub served_headers: BTreeMap<String, String>,
    /// What the request of this answer showed about the reasoning of the answer before it. There
    /// only when the request allowed a verdict.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::lenient")]
    pub reasoning_replay: Option<ReplayCheck>,
}

/// One verdict on the reasoning of an answer that went back to the server, and the verdict of the
/// session after it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayCheck {
    /// The step of the answer whose reasoning went back.
    pub step: u64,
    /// `counted` or `not-counted`.
    pub verdict: ReplayVerdict,
    /// The reasoning tokens of that answer.
    pub reasoning_tokens: u64,
    /// The growth of the prompt that the measure gives to that reasoning. Near `reasoningTokens`
    /// when the server counted it, near 0 when it did not. It can be below 0.
    pub counted_tokens: i64,
    /// The bytes of a request body per prompt token, from the first request of the agent that held
    /// no reasoning. The measure turns the bytes that crewhand sent into tokens with it.
    pub bytes_per_token: f64,
    /// The verdict of the session after this step. It turns when the last steps with a verdict agree.
    pub session: ReplayVerdict,
    /// The steps of the session with each verdict so far.
    pub counted_steps: u64,
    pub not_counted_steps: u64,
    /// The verdict of the session turned with this step.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turned: bool,
}

/// The message of an answer: its parts in the order reasoning, text, tool calls.
#[derive(Debug, Serialize, Deserialize)]
pub struct Answered {
    #[serde(default)]
    pub role: Role,
    /// A part of a kind that this version does not know is left out, and the others stay.
    #[serde(default)]
    pub content: Vec<Lenient<Part>>,
}

/// A part of the content of an assistant record.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Part {
    Reasoning { text: String },
    Text { text: String },
    ToolCall { id: String, name: String, arguments: String },
}

/// `reasoningTokens` is there only when the server reported it, so a reader can tell a count of
/// zero from no count.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

/// A tool call with its raw arguments, as the model wrote them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Called {
    pub turn: u64,
    pub step: u64,
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

/// The result of a call, or the pruned text that takes the place of an earlier result.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u64>,
    pub message: ToolMessage,
    /// The arguments that the call ran with, if they are not those of the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    /// The number of the record whose text this one replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_op: Option<SurfaceOp>,
}

/// The message of a tool result.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolMessage {
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub tool_call_id: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub content: Content,
}

/// How a record changes the records in front of it. Only `replace` is written.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceOp {
    pub op: String,
    pub start_seq: u64,
    pub end_seq: u64,
}

/// The records whose text a prune took out of the history.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pruned {
    pub shadowed_range: Span,
    pub shadowed_seqs: Vec<u64>,
}

/// A range of record numbers, with both ends in it.
#[derive(Debug, Serialize, Deserialize)]
pub struct Span {
    pub start: u64,
    pub end: u64,
}

/// The start of a compaction, in a turn.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Compaction {
    pub compaction_id: String,
    pub turn: u64,
}

/// The end of a compaction, and whether it failed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEnd {
    pub compaction_id: String,
    pub turn: u64,
    pub failed: bool,
}

/// The summary of a compaction. The history keeps the records `kept_seqs`, after the checkpoint.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    #[serde(default)]
    pub compaction_id: String,
    #[serde(default)]
    pub summary: Content,
    #[serde(default)]
    pub usage: Tokens,
    #[serde(default)]
    pub kept_seqs: Vec<u64>,
    /// The record that the checkpoint stands behind. None puts it at the start.
    #[serde(default)]
    pub insert_after: Option<u64>,
    #[serde(default)]
    pub checkpoint: String,
}

/// A helper of the session, with the session of its own that a continued session opens again.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Helper {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub child_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub mode: String,
    /// The tool that started the helper. It names the role of the helper.
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
}

/// The word of a reasoning form in a record: the word of the form, or an empty word for none.
mod form_word {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::ReasoningForm;

    pub(super) fn serialize<S: Serializer>(form: &Option<ReasoningForm>, to: S) -> Result<S::Ok, S::Error> {
        match form {
            Some(form) => form.serialize(to),
            None => to.serialize_str(""),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<ReasoningForm>, D::Error> {
        Ok(ReasoningForm::parse(&String::deserialize(from)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(reason: &str) -> Record {
        serde_json::from_str::<Line>(&format!(r#"{{"seq":7,"time":1,"type":"turn/end","data":{{"turn":1,"reason":{reason}}}}}"#)).unwrap().record
    }

    #[test]
    fn the_end_of_a_turn_reads_with_a_code_or_a_kind_that_this_version_does_not_know() {
        let codes = [r#""NEW_CODE""#, "7", r#"{"deep": true}"#, "null"];
        for code in codes {
            let Record::TurnEnd { turn: 1, reason: Reason::Error { error } } = end(&format!(r#"{{"kind":"error","error":{{"message":"no","code":{code}}}}}"#)) else {
                panic!("{code}")
            };
            assert!(error.code.is_none() && error.message == "no", "{code}");
        }
        assert!(matches!(end(r#"{"kind":"paused","until":3}"#), Record::TurnEnd { reason: Reason::Other, .. }));
        assert!(matches!(end(r#"{"kind":"completed"}"#), Record::TurnEnd { reason: Reason::Completed, .. }));
    }

    #[test]
    fn an_answer_keeps_its_record_when_its_verdict_on_the_replay_has_a_form_that_this_version_does_not_know() {
        let answer = |replay: &str| {
            let line = format!(
                r#"{{"seq":9,"type":"assistant/message","data":{{"turn":1,"step":4,"message":{{"role":"assistant","content":[]}},"usage":{{"outputTokens":5}}{replay}}}}}"#
            );
            let Record::AssistantMessage(assistant) = serde_json::from_str::<Line>(&line).unwrap().record else { panic!("{line}") };
            assistant
        };
        let known = r#","reasoningReplay":{"step":3,"verdict":"counted","reasoningTokens":900,"countedTokens":880,"bytesPerToken":3.9,"session":"cannot-tell","countedSteps":1,"notCountedSteps":0}"#;
        let check = answer(known).reasoning_replay.unwrap();
        assert_eq!((check.step, check.verdict, check.session, check.turned), (3, ReplayVerdict::Counted, ReplayVerdict::CannotTell, false));
        for odd in [r#","reasoningReplay":{"step":3,"verdict":"half"}"#, r#","reasoningReplay":7"#, ""] {
            let assistant = answer(odd);
            assert_eq!((assistant.step, assistant.usage.output_tokens, assistant.reasoning_replay), (4, 5, None), "{odd}");
        }
    }

    #[test]
    fn a_known_code_reads_and_writes_as_before() {
        for (word, code) in [("MALFORMED_RESPONSE", "MalformedResponse"), ("NO_SERVICE", "Unserved(NoService)"), ("REFUSED", "Unserved(Refused)")] {
            let text = format!(r#"{{"kind":"error","error":{{"message":"no","code":"{word}"}}}}"#);
            let reason: Reason = serde_json::from_str(&text).unwrap();
            let Reason::Error { error } = &reason else { panic!("{word}") };
            assert_eq!(format!("{:?}", error.code.as_ref().unwrap()), code);
            assert_eq!(serde_json::to_string(&reason).unwrap(), text);
        }
        let none = Reason::Error { error: Fault { message: "no".into(), code: None } };
        assert_eq!(serde_json::to_string(&none).unwrap(), r#"{"kind":"error","error":{"message":"no"}}"#);
    }
}
