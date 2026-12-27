//! The extension points of the agent loop: `before_tool` allows, corrects or denies a call,
//! `after_tool` adds a note to a result, and `after_answer` sends a message so that the agent goes on.
//! `before_compact` adds instructions for a summary of the history, and `after_compact` a message
//! after it. `run_start` and `run_end` hear of the life of a run of the main agent. An extension
//! also adds tools.
//!
//! Each agent gets its own hooks from the extensions. The loop calls `Hooks`, which asks each hook
//! in order.

pub mod command;
pub mod notes;

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::config::Config;
use crate::tools::kind::Tool;
use crate::worker::Status;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A tool call as a hook sees it.
#[derive(Clone, Copy)]
pub struct Call<'a> {
    pub name: &'a str,
    /// The kind of the name, or None for a name of no kind.
    pub tool: Option<&'a Tool>,
    pub args: &'a Value,
    pub cwd: &'a Path,
    pub session_id: &'a str,
}

/// The answer of a hook before a call.
#[derive(Debug, PartialEq)]
pub enum ToolVerdict {
    Allow,
    /// The call may run with these arguments in place of its own.
    Change(Value),
    /// Why the call must not run.
    Deny(String),
}

/// The most changes of the arguments of one call, so that hooks that keep changing each other's
/// arguments end with a denial.
pub const MOST_CHANGES: usize = 8;

/// The result of a tool call.
pub struct Done<'a> {
    pub text: &'a str,
    pub is_error: bool,
    /// False for a call that the harness or a hook refused before the tool ran.
    pub ran: bool,
}

/// What a note after a call needs to know of the agent.
pub struct Facts {
    pub last_prompt: u64,
    pub window: u64,
    pub elapsed: Duration,
}

/// An answer of the model.
pub struct Answer<'a> {
    /// The report that the turn would end with, or the text of an answer with calls.
    pub text: &'a str,
    /// The length limit of the model cut the text, and its rest did not arrive.
    pub cut_at_limit: bool,
    /// The answer has tool calls, so the loop goes on anyway and a message is not used.
    pub has_calls: bool,
    pub cwd: &'a Path,
    pub session_id: &'a str,
}

/// A summary of the history: the one that comes in `before_compact`, the one made in `after_compact`.
pub struct Compaction<'a> {
    pub cwd: &'a Path,
    pub session_id: &'a str,
    pub summary: Option<&'a str>,
}

/// The main agent of a run, at its start and at its end.
pub struct Run<'a> {
    pub cwd: &'a Path,
    pub session_id: &'a str,
}

/// How the turn of a run ended.
pub struct Ended<'a> {
    pub status: Status,
    /// The report, empty unless the turn completed.
    pub text: &'a str,
    /// The length limit of the model cut the report, and its rest did not arrive.
    pub cut_at_limit: bool,
    pub error: Option<&'a str>,
}

/// What an extension knows of the agent that it makes hooks for.
pub struct AgentFacts<'a> {
    pub work: &'a Path,
    pub helper: bool,
    /// The file tools see the /tmp of the commands.
    pub tmp_mapped: bool,
}

/// One hook. Each method has a default that does nothing.
pub trait Hook: Send + Sync {
    fn before_tool<'a>(&'a self, _call: &'a Call<'a>) -> Pending<'a, ToolVerdict> {
        Box::pin(async { ToolVerdict::Allow })
    }

    fn after_tool<'a>(&'a mut self, _call: &'a Call<'a>, _done: &'a Done<'a>, _facts: &'a Facts) -> Pending<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn after_answer<'a>(&'a mut self, _answer: &'a Answer<'a>) -> Pending<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// Instructions for the summary, which go after the request for it.
    fn before_compact<'a>(&'a mut self, _compaction: &'a Compaction<'a>) -> Pending<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// A message that the model reads after the summary and the facts of the session.
    fn after_compact<'a>(&'a mut self, _compaction: &'a Compaction<'a>) -> Pending<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn run_start<'a>(&'a mut self, _run: &'a Run<'a>) -> Pending<'a, ()> {
        Box::pin(async {})
    }

    fn run_end<'a>(&'a mut self, _run: &'a Run<'a>, _ended: &'a Ended<'a>) -> Pending<'a, ()> {
        Box::pin(async {})
    }
}

/// A tool that an extension adds.
pub trait ToolHandler: Send + Sync {
    /// The schema of the tool for the model: name, description and parameters.
    fn schema(&self) -> Value;

    /// Runs one call. An error becomes a tool error for the model.
    fn call<'a>(&'a mut self, call: &'a Call<'a>) -> Pending<'a, anyhow::Result<String>>;
}

/// A source of hooks and tools, asked once for each agent.
pub trait Extension: Send + Sync {
    fn hooks(&self, agent: &AgentFacts) -> Vec<Box<dyn Hook>>;

    fn tools(&self, _agent: &AgentFacts) -> Vec<Box<dyn ToolHandler>> {
        Vec::new()
    }
}

/// The hooks and the tools that the config names: the command hooks, the command tools, and the
/// built-in notes, in this order.
pub struct FromConfig {
    config: Config,
}

impl FromConfig {
    pub fn new(config: &Config) -> FromConfig {
        FromConfig { config: config.clone() }
    }
}

impl Extension for FromConfig {
    fn hooks(&self, agent: &AgentFacts) -> Vec<Box<dyn Hook>> {
        let mut hooks: Vec<Box<dyn Hook>> = Vec::new();
        for spec in self.config.hooks.iter().filter(|h| h.helpers || !agent.helper) {
            hooks.push(Box::new(command::CommandHook::new(spec, agent.work, self.config.tool_output.file_bytes)));
        }
        hooks.extend(notes::from_config(&self.config.notes, &crate::prompts::Prompts::new(&self.config.prompts)));
        hooks
    }

    fn tools(&self, agent: &AgentFacts) -> Vec<Box<dyn ToolHandler>> {
        self.config
            .tools
            .iter()
            .filter(|t| t.helpers || !agent.helper)
            .map(|t| Box::new(command::CommandTool::new(t, agent.work, self.config.tool_output.file_bytes)) as Box<dyn ToolHandler>)
            .collect()
    }
}

pub struct Hooks {
    hooks: Vec<Box<dyn Hook>>,
    tools: Vec<Added>,
}

/// A tool of an extension with the name that its schema gave, read once.
struct Added {
    name: String,
    handler: Box<dyn ToolHandler>,
}

impl Hooks {
    /// The hooks and tools of the extensions for one agent, in the order of the extensions.
    /// A tool whose name an earlier extension took is left out, with a warning, because the model
    /// must see each name once. So is a tool whose name is no name of an added tool, such as that
    /// of a built-in tool, because its calls would go to the other tool.
    pub fn new(extensions: &[Arc<dyn Extension>], agent: &AgentFacts) -> Hooks {
        let mut tools: Vec<Added> = Vec::new();
        for handler in extensions.iter().flat_map(|e| e.tools(agent)) {
            let name = handler.schema().get("name").cloned().unwrap_or_default();
            let Some(name) = name.as_str().filter(|name| Tool::is_custom(name)).map(String::from) else {
                eprintln!("crewhand: an extension adds a tool with the name {name}, which a built-in, MCP or helper tool has, or no name. It is left out.");
                continue;
            };
            if tools.iter().any(|t| t.name == name) {
                eprintln!("crewhand: two extensions add the tool {name:?}. The first one stays.");
                continue;
            }
            tools.push(Added { name, handler });
        }
        Hooks { hooks: extensions.iter().flat_map(|e| e.hooks(agent)).collect(), tools }
    }

    pub fn tool_schemas(&self) -> Vec<Value> {
        self.tools.iter().map(|t| t.handler.schema()).collect()
    }

    /// The arguments that a call runs with, if the hooks changed them, or why it must not run.
    /// The first denial wins. A hook sees the arguments as the hooks before it left them. Each
    /// change goes through `check`, and then every other hook is asked again, so that each hook
    /// that allows a call has seen the arguments that run, whatever its place in the order.
    pub async fn before_tool(&self, call: &Call<'_>, check: impl Fn(&Value) -> Result<(), String>) -> Result<Option<Value>, String> {
        let mut changed: Option<Value> = None;
        let (mut allowed, mut changes) = (0, 0);
        // The hooks in a ring, until each of them in a row allowed the same arguments.
        let mut ring = self.hooks.iter().cycle();
        while allowed < self.hooks.len() {
            let Some(hook) = ring.next() else { break };
            let now = Call { args: changed.as_ref().unwrap_or(call.args), ..*call };
            match hook.before_tool(&now).await {
                ToolVerdict::Deny(reason) => return Err(reason),
                ToolVerdict::Change(args) if args != *now.args => {
                    changes += 1;
                    if changes > MOST_CHANGES {
                        return Err(format!("the hooks changed the arguments of this call more than {MOST_CHANGES} times, so it does not run"));
                    }
                    check(&args).map_err(|problem| format!("a hook changed this call into one that is not valid ({problem}), so it does not run"))?;
                    changed = Some(args);
                    allowed = 1;
                }
                ToolVerdict::Allow | ToolVerdict::Change(_) => allowed += 1,
            }
        }
        Ok(changed)
    }

    /// The result of a call with the note of each hook after it.
    pub async fn after_tool(&mut self, call: &Call<'_>, mut text: String, is_error: bool, ran: bool, facts: &Facts) -> String {
        for hook in &mut self.hooks {
            let done = Done { text: &text, is_error, ran };
            if let Some(note) = hook.after_tool(call, &done, facts).await {
                text = format!("{text}\n\n{note}");
            }
        }
        text
    }

    pub async fn after_answer(&mut self, answer: &Answer<'_>) -> Option<String> {
        let mut first = None;
        for hook in &mut self.hooks {
            let message = hook.after_answer(answer).await;
            if first.is_none() {
                first = message;
            }
        }
        first
    }

    /// The instructions of all hooks, in order, each in a paragraph of its own.
    pub async fn before_compact(&mut self, compaction: &Compaction<'_>) -> Option<String> {
        let mut texts = Vec::new();
        for hook in &mut self.hooks {
            texts.extend(hook.before_compact(compaction).await);
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// The messages of all hooks, in order, as one message.
    pub async fn after_compact(&mut self, compaction: &Compaction<'_>) -> Option<String> {
        let mut texts = Vec::new();
        for hook in &mut self.hooks {
            texts.extend(hook.after_compact(compaction).await);
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// Each hook hears of the start, in order. None can stop it.
    pub async fn run_start(&mut self, run: &Run<'_>) {
        for hook in &mut self.hooks {
            hook.run_start(run).await;
        }
    }

    /// Each hook hears of the end, in order. None can change it.
    pub async fn run_end(&mut self, run: &Run<'_>, ended: &Ended<'_>) {
        for hook in &mut self.hooks {
            hook.run_end(run, ended).await;
        }
    }

    pub async fn call_tool(&mut self, call: &Call<'_>) -> Option<anyhow::Result<String>> {
        let tool = self.tools.iter_mut().find(|t| t.name == call.name)?;
        Some(tool.handler.call(call).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Deny(&'static str);
    impl Hook for Deny {
        fn before_tool<'a>(&'a self, call: &'a Call<'a>) -> Pending<'a, ToolVerdict> {
            Box::pin(async move { if call.name == self.0 { ToolVerdict::Deny(format!("no {}", self.0)) } else { ToolVerdict::Allow } })
        }
        fn after_tool<'a>(&'a mut self, _: &'a Call<'a>, done: &'a Done<'a>, _: &'a Facts) -> Pending<'a, Option<String>> {
            Box::pin(async move { Some(format!("{} saw {}", self.0, done.text.len())) })
        }
        fn after_answer<'a>(&'a mut self, _: &'a Answer<'a>) -> Pending<'a, Option<String>> {
            Box::pin(async move { Some(self.0.to_string()) })
        }
    }

    struct Both;
    impl Extension for Both {
        fn hooks(&self, agent: &AgentFacts) -> Vec<Box<dyn Hook>> {
            if agent.helper { vec![Box::new(Deny("write"))] } else { vec![Box::new(Deny("write")), Box::new(Deny("bash"))] }
        }
    }

    struct Named(&'static str, &'static str);
    impl ToolHandler for Named {
        fn schema(&self) -> Value {
            serde_json::json!({"name": self.0, "description": self.1})
        }
        fn call<'a>(&'a mut self, _: &'a Call<'a>) -> Pending<'a, anyhow::Result<String>> {
            Box::pin(async move { Ok(self.1.to_string()) })
        }
    }
    struct Gives(&'static str);
    impl Extension for Gives {
        fn hooks(&self, _: &AgentFacts) -> Vec<Box<dyn Hook>> {
            Vec::new()
        }
        fn tools(&self, _: &AgentFacts) -> Vec<Box<dyn ToolHandler>> {
            vec![Box::new(Named("ask", self.0))]
        }
    }
    struct GivesNamed(&'static [&'static str]);
    impl Extension for GivesNamed {
        fn hooks(&self, _: &AgentFacts) -> Vec<Box<dyn Hook>> {
            Vec::new()
        }
        fn tools(&self, _: &AgentFacts) -> Vec<Box<dyn ToolHandler>> {
            self.0.iter().map(|name| Box::new(Named(name, name)) as Box<dyn ToolHandler>).collect()
        }
    }

    /// Denies a call whose path contains its word.
    struct Guard(&'static str);
    impl Hook for Guard {
        fn before_tool<'a>(&'a self, call: &'a Call<'a>) -> Pending<'a, ToolVerdict> {
            let path = call.args["file_path"].as_str().unwrap_or_default();
            Box::pin(async move { if path.contains(self.0) { ToolVerdict::Deny(format!("not {path}")) } else { ToolVerdict::Allow } })
        }
    }

    /// Sets the path of a call to its own, or appends to it each time with `grow`.
    struct SetPath(&'static str, bool);
    impl Hook for SetPath {
        fn before_tool<'a>(&'a self, call: &'a Call<'a>) -> Pending<'a, ToolVerdict> {
            let path = if self.1 { format!("{}{}", call.args["file_path"].as_str().unwrap_or_default(), self.0) } else { self.0.to_string() };
            Box::pin(async move { ToolVerdict::Change(serde_json::json!({"file_path": path})) })
        }
    }

    struct List(Vec<fn() -> Box<dyn Hook>>);
    impl Extension for List {
        fn hooks(&self, _: &AgentFacts) -> Vec<Box<dyn Hook>> {
            self.0.iter().map(|make| make()).collect()
        }
    }

    #[tokio::test]
    async fn a_hook_can_correct_a_call_and_each_guard_sees_the_arguments_that_run() {
        let facts = AgentFacts { work: Path::new("/"), helper: false, tmp_mapped: false };
        let args = serde_json::json!({"file_path": "notes.txt"});
        let call = Call { name: "read", tool: None, args: &args, cwd: Path::new("/"), session_id: "s" };
        let valid = |a: &Value| if a["file_path"].as_str().is_some_and(|p| !p.is_empty()) { Ok(()) } else { Err("file_path is empty".to_string()) };
        let chain = |hooks: Vec<fn() -> Box<dyn Hook>>| Hooks::new(&[Arc::new(List(hooks)) as Arc<dyn Extension>], &facts);
        let to_secret: fn() -> Box<dyn Hook> = || Box::new(SetPath("/secret/key", false));
        let to_plain: fn() -> Box<dyn Hook> = || Box::new(SetPath("a.txt", false));
        let guard: fn() -> Box<dyn Hook> = || Box::new(Guard("secret"));
        let ok = serde_json::json!({"file_path": "a.txt"});
        assert_eq!(chain(vec![to_plain, guard]).before_tool(&call, valid).await, Ok(Some(ok.clone())), "the guard after the change sees it");
        // A change after the guard brings the guard back, so it cannot slip a denied path past it.
        assert_eq!(chain(vec![guard, to_secret]).before_tool(&call, valid).await, Err("not /secret/key".into()));
        assert_eq!(chain(vec![to_secret, guard]).before_tool(&call, valid).await, Err("not /secret/key".into()));
        let secret = serde_json::json!({"file_path": "/secret/key"});
        let asks_secret = Call { args: &secret, ..call };
        assert_eq!(chain(vec![guard, to_plain]).before_tool(&asks_secret, valid).await, Err("not /secret/key".into()), "the first denial wins");
        assert_eq!(chain(vec![to_plain, guard]).before_tool(&asks_secret, valid).await, Ok(Some(ok.clone())), "a correction that the guard then sees");
        let to_empty: fn() -> Box<dyn Hook> = || Box::new(SetPath("", false));
        let invalid = chain(vec![to_empty, guard]).before_tool(&call, valid).await.unwrap_err();
        assert!(invalid.contains("not valid (file_path is empty)"), "{invalid}");
        let to_other: fn() -> Box<dyn Hook> = || Box::new(SetPath("b.txt", false));
        assert!(chain(vec![to_plain, to_other, guard]).before_tool(&call, valid).await.unwrap_err().contains("more than 8 times"), "two hooks that never agree");
        let grows: fn() -> Box<dyn Hook> = || Box::new(SetPath("x", true));
        let once = serde_json::json!({"file_path": "notes.txtx"});
        assert_eq!(chain(vec![grows, guard]).before_tool(&call, valid).await, Ok(Some(once)), "a hook is not asked again about its own change");
        let same: fn() -> Box<dyn Hook> = || Box::new(SetPath("notes.txt", false));
        assert_eq!(chain(vec![same, guard]).before_tool(&call, valid).await, Ok(None), "the same arguments are no change");
        assert_eq!(chain(vec![to_plain, to_plain, guard]).before_tool(&call, valid).await, Ok(Some(ok)), "two hooks that agree end");
    }

    #[test]
    fn a_tool_with_the_name_of_another_kind_of_tool_is_left_out() {
        let facts = AgentFacts { work: Path::new("/"), helper: false, tmp_mapped: false };
        let names: &[&str] = &["bash", "", "mcp__x", "mcp__web__search", "start_coder", "ask", "read", "check"];
        let hooks = Hooks::new(&[Arc::new(GivesNamed(names)) as Arc<dyn Extension>], &facts);
        let kept: Vec<Value> = hooks.tool_schemas().iter().map(|s| s["name"].clone()).collect();
        assert_eq!(kept, [serde_json::json!("ask"), serde_json::json!("check")]);
    }

    #[tokio::test]
    async fn a_tool_name_that_an_earlier_extension_took_is_left_out() {
        let facts = AgentFacts { work: Path::new("/"), helper: false, tmp_mapped: false };
        let mut hooks = Hooks::new(&[Arc::new(Gives("first")) as Arc<dyn Extension>, Arc::new(Gives("second"))], &facts);
        assert_eq!(hooks.tool_schemas().len(), 1);
        let call = Call { name: "ask", tool: None, args: &Value::Null, cwd: Path::new("/"), session_id: "s" };
        assert_eq!(hooks.call_tool(&call).await.unwrap().unwrap(), "first");
    }

    #[tokio::test]
    async fn hooks_run_in_order_and_the_first_denial_wins() {
        let facts = AgentFacts { work: Path::new("/"), helper: false, tmp_mapped: false };
        let mut hooks = Hooks::new(&[Arc::new(Both) as Arc<dyn Extension>], &facts);
        let call = |name| Call { name, tool: None, args: &Value::Null, cwd: Path::new("/"), session_id: "s" };
        assert_eq!(hooks.before_tool(&call("bash"), |_| Ok(())).await, Err("no bash".into()));
        assert_eq!(hooks.before_tool(&call("read"), |_| Ok(())).await, Ok(None));
        let facts_now = Facts { last_prompt: 0, window: 1, elapsed: Duration::ZERO };
        // Each hook sees the text with the notes before it.
        assert_eq!(hooks.after_tool(&call("read"), "ab".into(), false, true, &facts_now).await, "ab\n\nwrite saw 2\n\nbash saw 15");
        let answer = Answer { text: "", cut_at_limit: false, has_calls: false, cwd: Path::new("/"), session_id: "s" };
        assert_eq!(hooks.after_answer(&answer).await.as_deref(), Some("write"));
        let helper = Hooks::new(&[Arc::new(Both) as Arc<dyn Extension>], &AgentFacts { helper: true, ..facts });
        assert_eq!(helper.before_tool(&call("bash"), |_| Ok(())).await, Ok(None));
        assert!(hooks.call_tool(&call("nosuch")).await.is_none());
        assert!(hooks.tool_schemas().is_empty());
    }
}
