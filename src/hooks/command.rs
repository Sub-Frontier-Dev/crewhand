//! Hooks and tools that a program runs, as the config names them. The program gets one JSON
//! object on its standard input and answers on its standard output. `docs/hooks.md` gives the
//! format of each event, which the structs here define.
//!
//! A `before_tool` hook guards, so it fails closed: a program that cannot start, fails, passes its
//! time limit or answers something else denies the call. Its allow can carry corrected arguments. The hooks of the other events only add
//! text or hear of an event, so they fail open: such a failure is a warning, and the loop goes on.

use std::path::{Path, PathBuf};
use std::time::Duration;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Answer, Call, Compaction, Done, Ended, Facts, Hook, Pending, Run, ToolHandler, ToolVerdict};
use crate::config::{HookEvent, HookSpec, ToolSpec};
use crate::worker::Status;

#[derive(Serialize)]
struct Input<'a> {
    event: HookEvent,
    session_id: &'a str,
    cwd: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ran: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cut_at_limit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
}

/// The answer of a `before_tool` hook. An empty output allows the call.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Decision {
    decision: Verdict,
    /// Why the call is denied: the model reads it.
    reason: Option<String>,
    /// The arguments that an allowed call runs with in place of its own.
    arguments: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Allow,
    Deny,
}

/// The answer of an `after_tool` hook. An empty output adds nothing.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Note {
    note: Option<String>,
}

/// The answer of an `after_answer` hook. An empty output sends nothing.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Next {
    #[serde(rename = "continue")]
    message: Option<String>,
}

/// The answer of a `before_compact` hook. An empty output adds nothing.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct ForSummary {
    instructions: Option<String>,
}

/// The answer of an `after_compact` hook. An empty output adds nothing.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct AfterSummary {
    message: Option<String>,
}

/// The answer of a hook that only hears of an event: an empty output or `{}`.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Heard {}

/// What a program gave: its output if it ended with status 0, else why it failed. An output over
/// `most` bytes is a failure too: crewhand keeps no more of any output.
async fn run(argv: &[String], cwd: &Path, input: String, limit: Duration, most: usize) -> Result<String, String> {
    let Some((program, args)) = argv.split_first() else { return Err("the hook has no command".into()) };
    let mut command = tokio::process::Command::new(program);
    command.args(args).current_dir(cwd);
    match crate::process::run(command, Some(input.into_bytes()), limit, most).await {
        Err(e) => Err(format!("{program} cannot start: {e}")),
        Ok(out) if out.timed_out => Err(format!("{program} did not end within {} s", limit.as_secs())),
        Ok(out) if out.cut => Err(format!("{program} printed more than {most} bytes, the most that crewhand reads")),
        Ok(out) if out.success() => Ok(out.stdout),
        Ok(out) => {
            let lines: Vec<&str> = out.stderr.trim().lines().collect();
            let tail = lines[lines.len().saturating_sub(3)..].join(" ");
            Err(format!("{program} failed with status {}: {tail}", out.code.map_or("none".into(), |c| c.to_string())))
        }
    }
}

fn parse<T: for<'de> Deserialize<'de>>(out: &str) -> Result<Option<T>, String> {
    if out.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(out.trim()).map(Some).map_err(|e| format!("its answer is not valid: {e}"))
}

/// The tools that a hook sees: None for every tool. A list with a pattern that is not valid also
/// sees every tool, so that a guard checks each call instead of none. The config check refuses
/// such a pattern first.
fn tool_set(patterns: &[String]) -> Option<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(Glob::new(pattern).ok()?);
    }
    set.build().ok().filter(|_| !patterns.is_empty())
}

pub struct CommandHook {
    spec: HookSpec,
    tools: Option<GlobSet>,
    work: PathBuf,
    most: usize,
}

impl CommandHook {
    pub fn new(spec: &HookSpec, work: &Path, most: usize) -> CommandHook {
        CommandHook { spec: spec.clone(), tools: tool_set(&spec.tools), work: work.to_path_buf(), most }
    }

    fn sees(&self, event: HookEvent, tool: Option<&str>) -> bool {
        self.spec.event == event
            && match (&self.tools, tool) {
                (None, _) => true,
                (Some(set), Some(name)) => set.is_match(name),
                (Some(_), None) => false,
            }
    }

    fn limit(&self) -> Duration {
        Duration::from_secs(self.spec.timeout_secs)
    }

    fn input(&self, base: Input) -> String {
        serde_json::to_string(&base).expect("a hook input is plain JSON")
    }

    fn name(&self) -> &str {
        self.spec.command.first().map_or("", String::as_str)
    }

    /// Runs a hook that adds a text, and gives the text. A failure is a warning.
    async fn ask_text<T: for<'de> Deserialize<'de>>(&self, input: Input<'_>, text: impl FnOnce(T) -> Option<String>) -> Option<String> {
        if !self.sees(input.event, None) {
            return None;
        }
        let event = input.event;
        match run(&self.spec.command, &self.work, self.input(input), self.limit(), self.most).await.and_then(|out| parse::<T>(&out)) {
            Ok(answer) => answer.and_then(text).filter(|t| !t.trim().is_empty()),
            Err(why) => {
                eprintln!("crewhand: the hook {} of {event:?} added nothing: {why}", self.name());
                None
            }
        }
    }

    /// Runs a hook that only hears of an event. A failure is a warning.
    async fn tell(&self, input: Input<'_>) {
        if !self.sees(input.event, None) {
            return;
        }
        let event = input.event;
        if let Err(why) = run(&self.spec.command, &self.work, self.input(input), self.limit(), self.most).await.and_then(|out| parse::<Heard>(&out)) {
            eprintln!("crewhand: the hook {} of {event:?} failed: {why}", self.name());
        }
    }
}

fn base<'a>(event: HookEvent, session_id: &'a str, cwd: &'a Path) -> Input<'a> {
    Input { event, session_id, cwd, tool: None, arguments: None, result: None, is_error: None, ran: None, text: None, cut_at_limit: None, status: None, error: None, summary: None }
}

impl Hook for CommandHook {
    fn before_tool<'a>(&'a self, call: &'a Call<'a>) -> Pending<'a, ToolVerdict> {
        Box::pin(async move {
            if !self.sees(HookEvent::BeforeTool, Some(call.name)) {
                return ToolVerdict::Allow;
            }
            let input = self.input(Input { tool: Some(call.name), arguments: Some(call.args), ..base(HookEvent::BeforeTool, call.session_id, call.cwd) });
            let failed = |why: String| ToolVerdict::Deny(format!("the hook {} cannot check this call ({why}), so it does not run", self.name()));
            match run(&self.spec.command, &self.work, input, self.limit(), self.most).await {
                Err(why) => failed(why),
                Ok(out) => match parse::<Decision>(&out) {
                    Ok(None) | Ok(Some(Decision { decision: Verdict::Allow, arguments: None, .. })) => ToolVerdict::Allow,
                    Ok(Some(Decision { decision: Verdict::Allow, arguments: Some(arguments), .. })) => ToolVerdict::Change(Value::Object(arguments)),
                    Ok(Some(Decision { decision: Verdict::Deny, reason, .. })) => {
                        ToolVerdict::Deny(reason.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| format!("the hook {} denies this call", self.name())))
                    }
                    Err(why) => failed(why),
                },
            }
        })
    }

    fn after_tool<'a>(&'a mut self, call: &'a Call<'a>, done: &'a Done<'a>, _: &'a Facts) -> Pending<'a, Option<String>> {
        Box::pin(async move {
            if !self.sees(HookEvent::AfterTool, Some(call.name)) {
                return None;
            }
            let input = self.input(Input {
                tool: Some(call.name),
                arguments: Some(call.args),
                result: Some(done.text),
                is_error: Some(done.is_error),
                ran: Some(done.ran),
                ..base(HookEvent::AfterTool, call.session_id, call.cwd)
            });
            match run(&self.spec.command, &self.work, input, self.limit(), self.most).await.and_then(|out| parse::<Note>(&out)) {
                Ok(answer) => answer.and_then(|a| a.note).filter(|n| !n.trim().is_empty()),
                Err(why) => {
                    eprintln!("crewhand: the hook {} after a tool gave no note: {why}", self.name());
                    None
                }
            }
        })
    }

    fn after_answer<'a>(&'a mut self, answer: &'a Answer<'a>) -> Pending<'a, Option<String>> {
        Box::pin(async move {
            // After an answer with calls the loop goes on anyway, so the program is not asked.
            if answer.has_calls || !self.sees(HookEvent::AfterAnswer, None) {
                return None;
            }
            let input = self.input(Input { text: Some(answer.text), cut_at_limit: Some(answer.cut_at_limit), ..base(HookEvent::AfterAnswer, answer.session_id, answer.cwd) });
            match run(&self.spec.command, &self.work, input, self.limit(), self.most).await.and_then(|out| parse::<Next>(&out)) {
                Ok(next) => next.and_then(|n| n.message).filter(|m| !m.trim().is_empty()),
                Err(why) => {
                    eprintln!("crewhand: the hook {} after an answer sent nothing: {why}", self.name());
                    None
                }
            }
        })
    }

    fn before_compact<'a>(&'a mut self, c: &'a Compaction<'a>) -> Pending<'a, Option<String>> {
        Box::pin(self.ask_text(base(HookEvent::BeforeCompact, c.session_id, c.cwd), |a: ForSummary| a.instructions))
    }

    fn after_compact<'a>(&'a mut self, c: &'a Compaction<'a>) -> Pending<'a, Option<String>> {
        Box::pin(self.ask_text(Input { summary: c.summary, ..base(HookEvent::AfterCompact, c.session_id, c.cwd) }, |a: AfterSummary| a.message))
    }

    fn run_start<'a>(&'a mut self, run: &'a Run<'a>) -> Pending<'a, ()> {
        Box::pin(self.tell(base(HookEvent::RunStart, run.session_id, run.cwd)))
    }

    fn run_end<'a>(&'a mut self, run: &'a Run<'a>, ended: &'a Ended<'a>) -> Pending<'a, ()> {
        Box::pin(self.tell(Input { status: Some(ended.status), text: Some(ended.text), error: ended.error, ..base(HookEvent::RunEnd, run.session_id, run.cwd) }))
    }
}

#[derive(Serialize)]
struct ToolInput<'a> {
    tool: &'a str,
    arguments: &'a Value,
    cwd: &'a Path,
    session_id: &'a str,
}

/// A tool that a program runs. Its standard output is the result.
pub struct CommandTool {
    spec: ToolSpec,
    /// The folder where the program starts: the work folder, whatever the current folder of the
    /// agent. `crewhand run` makes a relative program path full first (`Config::resolve_paths`).
    /// Without that, as for an embedder, a relative program path is found in the work folder.
    work: PathBuf,
    most: usize,
}

impl CommandTool {
    pub fn new(spec: &ToolSpec, work: &Path, most: usize) -> CommandTool {
        CommandTool { spec: spec.clone(), work: work.to_path_buf(), most }
    }
}

impl ToolHandler for CommandTool {
    fn schema(&self) -> Value {
        crate::tools::schema(&self.spec.name, &self.spec.description, self.spec.parameters.clone())
    }

    fn call<'a>(&'a mut self, call: &'a Call<'a>) -> Pending<'a, anyhow::Result<String>> {
        Box::pin(async move {
            let input = serde_json::to_string(&ToolInput { tool: call.name, arguments: call.args, cwd: call.cwd, session_id: call.session_id })?;
            run(&self.spec.command, &self.work, input, Duration::from_secs(self.spec.timeout_secs), self.most)
                .await
                .map(|out| out.trim_end().to_string())
                .map_err(|why| anyhow::anyhow!(why))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn program(dir: &Path, name: &str, answer: &str, status: i32) -> Vec<String> {
        let script = dir.join(name);
        let seen = dir.join(format!("{name}.in"));
        std::fs::write(&script, format!("#!/bin/sh\ncat > '{}'\nprintf '%s' '{answer}'\nexit {status}\n", seen.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // A test thread that forks while the script is open for its write keeps it busy for a moment.
        for _ in 0..50 {
            match std::process::Command::new(&script).stdin(std::process::Stdio::null()).output() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(20)),
                _ => break,
            }
        }
        vec![script.display().to_string()]
    }

    fn spec(event: HookEvent, command: Vec<String>, tools: &[&str]) -> HookSpec {
        HookSpec { event, command, tools: tools.iter().map(|t| t.to_string()).collect(), timeout_secs: 5, helpers: true }
    }

    #[test]
    fn a_hook_with_a_tool_pattern_that_is_not_valid_sees_every_tool() {
        let work = Path::new("/w");
        // A guard must not let a call pass because its list of tools cannot be read.
        for tools in [&["[bash"][..], &["read", "[bash"][..], &["a{"][..]] {
            let hook = CommandHook::new(&spec(HookEvent::BeforeTool, vec!["guard".into()], tools), work, 1 << 20);
            assert!(hook.sees(HookEvent::BeforeTool, Some("bash")) && hook.sees(HookEvent::BeforeTool, Some("write")), "{tools:?}");
        }
        let only = CommandHook::new(&spec(HookEvent::BeforeTool, vec!["guard".into()], &["read"]), work, 1 << 20);
        assert!(only.sees(HookEvent::BeforeTool, Some("read")) && !only.sees(HookEvent::BeforeTool, Some("bash")));
    }

    #[tokio::test]
    async fn a_policy_hook_allows_denies_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!("crewhand-hook-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = json!({"file_path": "/x"});
        let call = |name| Call { name, tool: None, args: &args, cwd: &dir, session_id: "s-1" };
        let check = |command: Vec<String>, tools: &[&str]| CommandHook::new(&spec(HookEvent::BeforeTool, command, tools), &dir, 1 << 20);
        // A guard that prints more than crewhand reads denies: its answer cannot be read whole.
        let long = format!(r#"{{"decision": "allow", "reason": "{}"}}"#, "x".repeat(200));
        let tight = CommandHook::new(&spec(HookEvent::BeforeTool, program(&dir, "long", &long, 0), &[]), &dir, 100);
        let denied = |verdict: ToolVerdict| match verdict {
            ToolVerdict::Deny(why) => why,
            other => panic!("not denied: {other:?}"),
        };
        assert!(denied(tight.before_tool(&call("write")).await).contains("more than 100 bytes"), "a cut answer denies");
        assert_eq!(check(program(&dir, "empty", "", 0), &[]).before_tool(&call("write")).await, ToolVerdict::Allow, "empty output allows");
        assert_eq!(check(program(&dir, "allow", r#"{"decision": "allow"}"#, 0), &[]).before_tool(&call("write")).await, ToolVerdict::Allow);
        let deny = check(program(&dir, "deny", r#"{"decision": "deny", "reason": "not /x"}"#, 0), &["write", "mcp__*"]);
        assert_eq!(deny.before_tool(&call("write")).await, ToolVerdict::Deny("not /x".into()));
        assert_eq!(deny.before_tool(&call("mcp__web__fetch")).await, ToolVerdict::Deny("not /x".into()));
        assert_eq!(deny.before_tool(&call("read")).await, ToolVerdict::Allow, "a tool that the hook does not see");
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("deny.in")).unwrap()).unwrap();
        assert_eq!(seen, json!({"event": "before_tool", "session_id": "s-1", "cwd": dir, "tool": "mcp__web__fetch", "arguments": {"file_path": "/x"}}));
        for (name, command) in [
            ("status", program(&dir, "status", "", 3)),
            ("garbage", program(&dir, "garbage", "yes", 0)),
            ("unknown field", program(&dir, "extra", r#"{"decision": "allow", "why": 1}"#, 0)),
            ("no program", vec!["/no/such/program".to_string()]),
            ("arguments that are no object", program(&dir, "list", r#"{"decision": "allow", "arguments": ["/y"]}"#, 0)),
            ("arguments as text", program(&dir, "text", r#"{"decision": "allow", "arguments": "{\"file_path\": \"/y\"}"}"#, 0)),
            ("a hook that hangs", vec!["sleep".to_string(), "30".to_string()]),
        ] {
            let mut hook = check(command, &[]);
            hook.spec.timeout_secs = 1;
            let why = denied(hook.before_tool(&call("write")).await);
            assert!(why.contains("cannot check this call"), "{name}: {why}");
        }
        let fix = check(program(&dir, "fix", r#"{"decision": "allow", "arguments": {"file_path": "/y"}}"#, 0), &[]);
        assert_eq!(fix.before_tool(&call("write")).await, ToolVerdict::Change(json!({"file_path": "/y"})));
        let both = check(program(&dir, "both", r#"{"decision": "deny", "reason": "no", "arguments": {"file_path": "/y"}}"#, 0), &[]);
        assert_eq!(both.before_tool(&call("write")).await, ToolVerdict::Deny("no".into()), "a denial with arguments stays a denial");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn note_and_answer_hooks_add_text_and_fail_open() {
        let dir = std::env::temp_dir().join(format!("crewhand-hook-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = json!({});
        let call = Call { name: "bash", tool: None, args: &args, cwd: &dir, session_id: "s" };
        let facts = Facts { last_prompt: 0, window: 1, elapsed: Duration::ZERO };
        let done = Done { text: "out", is_error: true, ran: true };
        let mut note = CommandHook::new(&spec(HookEvent::AfterTool, program(&dir, "note", r#"{"note": "look here"}"#, 0), &[]), &dir, 1 << 20);
        assert_eq!(note.after_tool(&call, &done, &facts).await.as_deref(), Some("look here"));
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("note.in")).unwrap()).unwrap();
        assert_eq!((seen["result"].clone(), seen["is_error"].clone(), seen["ran"].clone()), (json!("out"), json!(true), json!(true)));
        let mut broken = CommandHook::new(&spec(HookEvent::AfterTool, program(&dir, "broken", "", 1), &[]), &dir, 1 << 20);
        assert_eq!(broken.after_tool(&call, &done, &facts).await, None);
        assert_eq!(note.before_tool(&call).await, ToolVerdict::Allow, "a hook of another event");
        let mut next = CommandHook::new(&spec(HookEvent::AfterAnswer, program(&dir, "next", r#"{"continue": "Check the tests."}"#, 0), &[]), &dir, 1 << 20);
        let answer = |has_calls| Answer { text: "done", cut_at_limit: false, has_calls, cwd: &dir, session_id: "s" };
        assert_eq!(next.after_answer(&answer(false)).await.as_deref(), Some("Check the tests."));
        assert_eq!(next.after_answer(&answer(true)).await, None, "an answer with calls goes on anyway");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_hook_of_the_end_gets_the_status_and_the_error_of_a_failed_turn() {
        let dir = std::env::temp_dir().join(format!("crewhand-hook-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut end = CommandHook::new(&spec(HookEvent::RunEnd, program(&dir, "end", "{}", 0), &[]), &dir, 1 << 20);
        let run = Run { cwd: &dir, session_id: "s-9" };
        end.run_start(&run).await;
        assert!(!dir.join("end.in").exists() || std::fs::read_to_string(dir.join("end.in")).unwrap().is_empty(), "a hook of another event does not run");
        end.run_end(&run, &Ended { status: Status::TimedOut, text: "", error: Some("the turn reached its time limit of 9 s") }).await;
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("end.in")).unwrap()).unwrap();
        assert_eq!(seen, json!({"event": "run_end", "session_id": "s-9", "cwd": dir, "status": "timed_out", "text": "", "error": "the turn reached its time limit of 9 s"}));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_command_tool_gives_its_output_or_an_error() {
        let dir = std::env::temp_dir().join(format!("crewhand-tool-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = |command| ToolSpec { name: "ask_lead".into(), description: "Ask.".into(), parameters: json!({"type": "object"}), command, timeout_secs: 5, helpers: true };
        let args = json!({"question": "why?"});
        let call = Call { name: "ask_lead", tool: None, args: &args, cwd: &dir, session_id: "s" };
        let mut ok = CommandTool::new(&spec(program(&dir, "ok", "Because.", 0)), &dir, 1 << 20);
        assert_eq!(ok.schema()["name"], "ask_lead");
        assert_eq!(ok.call(&call).await.unwrap(), "Because.");
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("ok.in")).unwrap()).unwrap();
        assert_eq!(seen, json!({"tool": "ask_lead", "arguments": {"question": "why?"}, "cwd": dir, "session_id": "s"}));
        let mut failing = CommandTool::new(&spec(program(&dir, "fails", "", 2)), &dir, 1 << 20);
        // A relative program path starts in the work folder, also when the agent is elsewhere.
        program(&dir, "rel", "relative ok", 0);
        let mut relative = CommandTool::new(&spec(vec!["./rel".into()]), &dir, 1 << 20);
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let elsewhere = Call { name: "ask_lead", tool: None, args: &args, cwd: &sub, session_id: "s" };
        assert_eq!(relative.call(&elsewhere).await.unwrap(), "relative ok");
        assert!(failing.call(&call).await.unwrap_err().to_string().contains("status 2"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
