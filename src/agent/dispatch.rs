//! The dispatch of tool calls: a call that only reads runs on a shared reference, so that
//! several run at once, and a call that changes something runs alone. Each kind of tool has one
//! arm here. The file tools run on the blocking pool.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use serde_json::{Value, json};

use super::Agent;
use crate::hooks::Call;
use crate::tools::kind::{Builtin, LongOutput, Tool};
use crate::tools::{self, bash, fs};
use crate::wire::Message;

/// Runs a file tool on a thread of the blocking pool, so that the agents, the timers and the
/// signal handler go on while it reads, and several reads of one answer run at the same time.
pub(super) async fn blocking<T: Send + 'static>(work: impl FnOnce(Value) -> anyhow::Result<T> + Send + 'static, args: &Value) -> anyhow::Result<T> {
    let args = args.clone();
    tools::on_blocking_pool(move || work(args), " Use a smaller path or a narrower pattern.").await
}

/// A long output with its file kept, on a thread of the blocking pool, as the file can hold up to
/// `file_bytes`. A short output stays as it is and touches no disk, and so does an output of a tool
/// that limits its answers itself.
async fn kept(store: &Arc<tools::output::Store>, tool: &str, text: String) -> String {
    if text.len() <= store.inline_bytes_of(tool) {
        return text;
    }
    let store = store.clone();
    tools::on_blocking_pool(move || Ok(store.keep(text)), "").await.unwrap_or_else(|e| format!("Error: the long output was lost: {e:#}"))
}

#[derive(Clone, Debug, Default)]
pub(super) struct Output {
    pub text: String,
    pub is_error: bool,
    /// False for a call that the harness or a hook refused before the tool ran.
    pub ran: bool,
    /// The arguments that the call ran with, if a hook changed them.
    pub changed: Option<Value>,
}

impl Output {
    pub(super) fn refused(text: String) -> Output {
        Output { text, is_error: true, ran: false, changed: None }
    }
}

impl Agent {
    /// The result of a tool that ran, as a digest if it is long and the tool has no limit of its
    /// own, with its /tmp folder shown as /tmp.
    async fn outcome(&self, tool: &Tool, result: anyhow::Result<String>) -> Output {
        let (text, is_error) = match result {
            Ok(text) => (text, false),
            Err(e) => (format!("Error: {e:#}"), true),
        };
        let text = if tool.long_output() == LongOutput::Digest { kept(&self.shared.output, &tool.name(), text).await } else { text };
        Output { text: self.shared.tmp.show(&text), is_error, ran: true, changed: None }
    }

    /// The arguments that the `before_tool` hooks changed the call to, or their refusal.
    async fn guard(&self, tool: &Tool, args: &Value) -> Result<Option<Value>, Output> {
        let name = tool.name();
        let call = Call { name: &name, tool: Some(tool), args, cwd: &self.cwd, session_id: &self.session.id };
        let check = |args: &Value| match self.schema_of(tool) {
            Some(schema) => super::check_call(tool, schema, args),
            None => Err(format!("there is no tool \"{name}\"")),
        };
        self.hooks.before_tool(&call, check).await.map_err(|reason| Output::refused(self.shared.tmp.show(&format!("Error: {reason}"))))
    }

    pub(super) async fn run_reading(&self, tool: &Tool, args: &Value) -> Output {
        // One /tmp for the file tools and the commands, before the fence judges the path.
        let mapped = match self.shared.tmp.map_args(tool, args) {
            Ok(mapped) => mapped,
            Err(e) => return Output::refused(format!("Error: {e}")),
        };
        let changed = match self.guard(tool, &mapped).await {
            Ok(changed) => changed,
            Err(refused) => return refused,
        };
        let args = changed.as_ref().unwrap_or(&mapped);
        let (cwd, view) = (self.cwd.clone(), self.shared.view.clone());
        let result = match tool {
            Tool::Builtin(Builtin::Read) => {
                let (budget, call_budget) = (self.shared.output.read_bytes(), self.shared.output.read_call_bytes());
                blocking(move |a| fs::read(&cwd, &view, &a, budget, call_budget), args).await
            }
            Tool::Builtin(Builtin::Glob) => blocking(move |a| fs::glob(&cwd, &view, &a), args).await,
            Tool::Builtin(Builtin::Grep) => blocking(move |a| crate::tools::grep::grep(&cwd, &view, &a), args).await,
            Tool::Builtin(Builtin::Skill) => tools::load_skill(&self.skills, args["name"].as_str().unwrap_or("")).map_err(|e| anyhow!(e)),
            Tool::Builtin(Builtin::JobOutput) => bash::job_output(&self.jobs, args).await,
            Tool::Builtin(Builtin::JobList) => Ok(bash::job_list(&self.jobs)),
            Tool::Builtin(Builtin::ListMcpResources) => self.resources(args, "resources/list", None).await,
            Tool::Builtin(Builtin::ListMcpResourceTemplates) => self.resources(args, "resources/templates/list", None).await,
            Tool::Builtin(Builtin::ReadMcpResource) => self.resources(args, "resources/read", Some(&args["uri"])).await,
            Tool::Mcp { server, tool: name } => match self.shared.mcp.iter().find(|c| c.name == *server) {
                Some(client) => {
                    let (text, is_error) = client.call(name, args.clone()).await;
                    if is_error { Err(anyhow!("{}", text.trim_start_matches("Error: "))) } else { Ok(text) }
                }
                None => Err(anyhow!("there is no tool \"{}\"", tool.name())),
            },
            // `execute` runs these one by one, because they change something.
            Tool::Builtin(
                Builtin::Bash
                | Builtin::JobKill
                | Builtin::Write
                | Builtin::Edit
                | Builtin::ReadImage
                | Builtin::WorkingDirectory
                | Builtin::TodoWrite
                | Builtin::WaitAgent
                | Builtin::ListAgents
                | Builtin::SendMessage,
            )
            | Tool::StartHelper(_)
            | Tool::Custom(_) => Err(anyhow!("there is no tool \"{}\"", tool.name())),
        };
        Output { changed, ..self.outcome(tool, result).await }
    }

    /// One request about the resources of the MCP server that the call names.
    async fn resources(&self, args: &Value, method: &str, uri: Option<&Value>) -> anyhow::Result<String> {
        let wanted = args["server"].as_str().unwrap_or("");
        let client = self.shared.mcp.iter().find(|c| c.name == wanted).ok_or_else(|| anyhow!("no MCP server \"{wanted}\""))?;
        let mut params = serde_json::Map::new();
        if let Some(cursor) = args["cursor"].as_str() {
            params.insert("cursor".into(), json!(cursor));
        }
        if let Some(uri) = uri {
            params.insert("uri".into(), uri.clone());
        }
        client.resource_request(method, Value::Object(params)).await
    }

    pub(super) async fn run_changing(&mut self, tool: &Tool, args: &Value) -> Output {
        let mapped = match self.shared.tmp.map_args(tool, args) {
            Ok(mapped) => mapped,
            Err(e) => return Output::refused(format!("Error: {e}")),
        };
        let changed = match self.guard(tool, &mapped).await {
            Ok(changed) => changed,
            Err(refused) => return refused,
        };
        let args = changed.clone().unwrap_or(mapped);
        if tool.is(Builtin::Bash)
            && let Err(e) = self.sandbox()
        {
            return Output::refused(format!("Error: {e:#}"));
        }
        let result = self.execute(tool, &args).await;
        Output { changed, ..self.outcome(tool, result).await }
    }

    fn sandbox(&self) -> anyhow::Result<bash::Sandbox> {
        let runner = self.shared.runner.clone().ok_or_else(|| anyhow!("no sandbox is available for commands (no runner and no bwrap), so the command does not run"))?;
        let failures = self.shared.config.sandbox.failure_signatures.clone();
        let writable = self.shared.writable;
        let kept = self.shared.output.place_for_commands(writable);
        let own = self.shared.config.sandbox.places_to_bind();
        Ok(bash::Sandbox { runner, failures, writable, cwd: self.shared.cwd.clone(), start: self.cwd.clone(), kept, own })
    }

    async fn execute(&mut self, tool: &Tool, args: &Value) -> anyhow::Result<String> {
        let (cwd, view) = (self.cwd.clone(), self.shared.view.clone());
        let root = self.shared.cwd.clone();
        match tool {
            Tool::Builtin(Builtin::Bash) => bash::bash(&self.jobs, &self.sandbox()?, args, self.shared.config.limits.command_wait_ms).await,
            Tool::Builtin(Builtin::JobKill) => bash::job_kill(&self.jobs, args),
            Tool::Builtin(Builtin::Write) => {
                let (writable, own) = (self.shared.writable, self.shared.tmp.own.clone());
                blocking(move |a| fs::write(&cwd, &fs::Places { work: &root, tmp: own.as_deref(), writable, view: &view }, &a), args).await
            }
            Tool::Builtin(Builtin::Edit) => {
                let (writable, own) = (self.shared.writable, self.shared.tmp.own.clone());
                blocking(move |a| fs::edit(&cwd, &fs::Places { work: &root, tmp: own.as_deref(), writable, view: &view }, &a), args).await
            }
            Tool::Builtin(Builtin::ReadImage) => {
                let (text, url) = blocking(move |a| fs::read_image(&cwd, &view, &a), args).await?;
                self.images.push(Message::User { text: "The image of read_image:".into(), images: vec![url] });
                Ok(text)
            }
            Tool::Builtin(Builtin::WorkingDirectory) => self.working_directory(args),
            Tool::Builtin(Builtin::TodoWrite) => {
                let todos = args["todos"].as_array().cloned().unwrap_or_default();
                self.session.todo_write(&Value::Array(todos.clone()));
                let count = |s: &str| todos.iter().filter(|t| t["status"] == s).count();
                Ok(format!("Updated todo list: {} pending, {} in progress, {} completed.", count("pending"), count("in_progress"), count("completed")))
            }
            Tool::Custom(name) => {
                let call = Call { name, tool: Some(tool), args, cwd: &cwd, session_id: &self.session.id };
                self.hooks.call_tool(&call).await.unwrap_or_else(|| Err(anyhow!("there is no tool \"{name}\"")))
            }
            Tool::Builtin(Builtin::WaitAgent) => Ok(self.wait_agent(args).await),
            Tool::Builtin(Builtin::ListAgents) => Ok(self.list_agents()),
            Tool::Builtin(Builtin::SendMessage) => self.send_message(args),
            Tool::StartHelper(name) => self.start_helper(name, args),
            // `run_reading` runs these, several at once.
            Tool::Builtin(
                Builtin::Read
                | Builtin::Glob
                | Builtin::Grep
                | Builtin::Skill
                | Builtin::JobOutput
                | Builtin::JobList
                | Builtin::ListMcpResources
                | Builtin::ListMcpResourceTemplates
                | Builtin::ReadMcpResource,
            )
            | Tool::Mcp { .. } => Err(anyhow!("there is no tool \"{}\"", tool.name())),
        }
    }

    fn list_agents(&self) -> String {
        let mut lines = vec!["lead [running] - root agent".to_string()];
        for h in &self.helpers {
            let state = if h.running.load(Ordering::SeqCst) { "running" } else { "inactive" };
            lines.push(format!("{} [{state}] - {}", h.name, h.label));
        }
        lines.join("\n")
    }

    fn send_message(&self, args: &Value) -> anyhow::Result<String> {
        let to = args["agent"].as_str().unwrap_or("");
        let message = args["message"].as_str().unwrap_or("").to_string();
        let helper = self.helpers.iter().find(|h| h.name == to).ok_or_else(|| anyhow!("no agent {to}. list_agents shows them."))?;
        helper.tx.send(message).map_err(|_unsent| anyhow!("the agent {to} has ended"))?;
        // Only after a good send: the lead waits for each helper that runs.
        helper.running.store(true, Ordering::SeqCst);
        Ok(format!("message delivered to agent {to}"))
    }

    async fn wait_agent(&mut self, args: &Value) -> String {
        let limit = args["timeout_ms"].as_u64().unwrap_or(30_000).clamp(10_000, 3_600_000);
        let mut got = !self.pending.is_empty();
        while let Ok(n) = self.notices.try_recv() {
            self.pending.push(n);
            got = true;
        }
        if !got && let Ok(Some(n)) = tokio::time::timeout(Duration::from_millis(limit), self.notices.recv()).await {
            self.pending.push(n);
            got = true;
        }
        json!({"timedOut": !got}).to_string()
    }

    fn working_directory(&mut self, args: &Value) -> anyhow::Result<String> {
        let Some(target) = args["cd"].as_str() else { return Ok(format!("Current folder: {}", self.cwd.display())) };
        let path = fs::resolve(&self.cwd, target).canonicalize().map_err(|e| anyhow!("cannot enter \"{target}\": {e}"))?;
        if !path.is_dir() {
            return Err(anyhow!("\"{}\" is not a folder", path.display()));
        }
        if !path.starts_with(&self.shared.cwd) {
            return Err(anyhow!("\"{}\" is outside the work folder {}. Use paths for other folders instead.", path.display(), self.shared.cwd.display()));
        }
        self.cwd = path;
        self.session.agent_cwd(&self.cwd);
        Ok(format!("Current folder: {}", self.cwd.display()))
    }
}
