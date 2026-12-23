//! What crewhand and a program that it runs as a hook or as a tool send each other: one JSON object
//! on the standard input of the program, and its answer on the standard output. This module owns
//! the form of both. `docs/hooks.md` of crewhand describes each event.
//!
//! crewhand writes an input from borrowed data (`Input`, `ToolInput`), and a program reads it into
//! the owned twin (`Heard`, `ToolCall`). A twin takes a missing field as its default and passes
//! over a field that it does not know, so a program reads the input of a newer crewhand. An answer
//! refuses a field that crewhand does not know, because a hook that guards must not be misread.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::run::Status;

/// The point of the loop that a hook acts at.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Right before a tool call runs. The hook allows or denies it.
    BeforeTool,
    /// After a tool call. The hook can add a note to the result.
    AfterTool,
    /// After an answer without tool calls. The hook can send a message, and the agent goes on.
    AfterAnswer,
    /// Before the first request of a run of the main agent. The hook only hears of it.
    RunStart,
    /// After the turn of the main agent ended, with its status and its final text.
    RunEnd,
    /// Before a summary replaces the older messages. The hook can add instructions for the summary.
    BeforeCompact,
    /// After a summary replaced the older messages. The hook can add a message after it.
    AfterCompact,
}

impl Event {
    /// The event concerns one tool call, so its input names the tool, and a list of tools can choose the calls of a hook.
    pub fn has_tool(self) -> bool {
        match self {
            Event::BeforeTool | Event::AfterTool => true,
            Event::AfterAnswer | Event::RunStart | Event::RunEnd | Event::BeforeCompact | Event::AfterCompact => false,
        }
    }
}

/// The input of a hook, as crewhand writes it. An event leaves out the fields that it does not have.
#[derive(Serialize)]
pub struct Input<'a> {
    pub event: Event,
    pub session_id: &'a str,
    pub cwd: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ran: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut_at_limit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<&'a str>,
}

/// The input of a hook, as a program reads it: the owned twin of `Input`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Heard {
    pub event: Event,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: PathBuf,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub arguments: Option<Value>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub is_error: Option<bool>,
    #[serde(default)]
    pub ran: Option<bool>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub cut_at_limit: Option<bool>,
    #[serde(default)]
    pub status: Option<Status>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

/// The input of a tool that a program runs, as crewhand writes it.
#[derive(Serialize)]
pub struct ToolInput<'a> {
    pub tool: &'a str,
    pub arguments: &'a Value,
    pub cwd: &'a Path,
    pub session_id: &'a str,
}

/// The input of a tool that a program runs, as the program reads it: the owned twin of `ToolInput`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub cwd: PathBuf,
    #[serde(default)]
    pub session_id: String,
}

/// The answer of a `before_tool` hook. An empty output allows the call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub decision: Verdict,
    /// Why the call is denied: the model reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The arguments that an allowed call runs with in place of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Deny,
}

/// The answer of an `after_tool` hook. An empty output adds nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The answer of an `after_answer` hook. An empty output sends nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Next {
    #[serde(default, rename = "continue", skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The answer of a `before_compact` hook. An empty output adds nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// The answer of an `after_compact` hook. An empty output adds nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AfterSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The answer of a hook that only hears of an event: an empty output or `{}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nothing {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_reads_each_field_that_crewhand_writes() {
        let arguments = serde_json::json!({"command": "ls"});
        let written = Input {
            event: Event::RunEnd,
            session_id: "s-1",
            cwd: Path::new("/w"),
            tool: Some("bash"),
            arguments: Some(&arguments),
            result: Some("out"),
            is_error: Some(false),
            ran: Some(true),
            text: Some("the answer"),
            cut_at_limit: Some(false),
            status: Some(Status::Completed),
            error: Some("e"),
            summary: Some("short"),
        };
        let text = serde_json::to_string(&written).unwrap();
        let heard: Heard = serde_json::from_str(&text).unwrap();
        let want = Heard {
            event: Event::RunEnd,
            session_id: "s-1".into(),
            cwd: "/w".into(),
            tool: Some("bash".into()),
            arguments: Some(arguments.clone()),
            result: Some("out".into()),
            is_error: Some(false),
            ran: Some(true),
            text: Some("the answer".into()),
            cut_at_limit: Some(false),
            status: Some(Status::Completed),
            error: Some("e".into()),
            summary: Some("short".into()),
        };
        assert_eq!(heard, want);
        let fields = serde_json::from_str::<Map<String, Value>>(&text).unwrap().len();
        assert_eq!(fields, 13, "a new field of the input needs its twin in Heard and in this test");

        let call = serde_json::to_string(&ToolInput { tool: "ask", arguments: &arguments, cwd: Path::new("/w"), session_id: "s-1" }).unwrap();
        assert_eq!(serde_json::from_str::<ToolCall>(&call).unwrap(), ToolCall { tool: "ask".into(), arguments, cwd: "/w".into(), session_id: "s-1".into() });
    }

    #[test]
    fn a_program_reads_the_input_of_a_newer_crewhand_and_an_answer_refuses_what_it_does_not_know() {
        let newer: Heard = serde_json::from_str(r#"{"event":"before_tool","session_id":"s","cwd":"/w","tool":"read","later":1,"status":"paused"}"#).unwrap();
        assert_eq!((newer.tool.as_deref(), newer.status, newer.result), (Some("read"), Some(Status::Unknown), None));
        assert!(serde_json::from_str::<Heard>(r#"{"session_id":"s"}"#).is_err(), "an input without its event");
        assert!(serde_json::from_str::<Decision>(r#"{"decision":"allow","later":1}"#).is_err());
        assert!(serde_json::from_str::<Decision>(r#"{"decision":"maybe"}"#).is_err());
        assert!(serde_json::from_str::<Note>(r#"{"note":"n","later":1}"#).is_err());
        let deny = Decision { decision: Verdict::Deny, reason: Some("not /x".into()), arguments: None };
        assert_eq!(serde_json::to_string(&deny).unwrap(), r#"{"decision":"deny","reason":"not /x"}"#);
        assert_eq!(serde_json::from_str::<Decision>(r#"{"decision":"deny","reason":"not /x"}"#).unwrap(), deny);
        assert_eq!(serde_json::to_string(&Next { message: Some("go on".into()) }).unwrap(), r#"{"continue":"go on"}"#);
        assert_eq!(serde_json::from_str::<Nothing>("{}").unwrap(), Nothing {});
    }
}
