//! The native settings of a worker: one typed structure, read from YAML or JSON files. It owns
//! every default of the harness and the rules that check a config before a worker starts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::wire::{ReasoningForm, Wire};

pub const DEFAULT_CONTEXT_WINDOW: u64 = 131_072;
/// More requests at once than a worker with the default number of helpers sends, so that none waits.
pub const DEFAULT_PARALLEL: usize = 16;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub endpoint: Endpoint,
    pub endpoints: Vec<Endpoint>,
    pub models: Vec<Model>,
    pub agent: AgentSpec,
    pub permission: Permission,
    pub helpers: Helpers,
    pub mcp: Vec<McpServer>,
    pub sandbox: Sandbox,
    pub skills: SkillFolders,
    pub instructions: InstructionFiles,
    pub sessions: Sessions,
    pub notes: Notes,
    pub limits: Limits,
    pub tool_output: ToolOutput,
    pub hooks: Vec<HookSpec>,
    pub tools: Vec<ToolSpec>,
    pub prompts: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Endpoint {
    pub name: String,
    /// The URL before `/chat/completions`, such as `http://127.0.0.1:8000/v1`.
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub idle_timeout_ms: u64,
    /// The requests that the server serves at once. When more agents of a worker run, they take
    /// turns by whole turns (`agent::gate`), so that each keeps its prompt cache.
    pub parallel: usize,
    pub retry: Retry,
    /// A field of the request that gets a token budget for each thinking level.
    pub thinking_budget: Option<ThinkingBudget>,
    pub extra_body: Map<String, Value>,
    /// Whether each request says `"store": false`, so that the server keeps no copy of the conversation.
    /// Off for a server that refuses a field that it does not know. Without it, the wire format decides.
    pub send_store: Option<bool>,
    /// A header that gets the id of the session of each request, for servers that route by
    /// session, so that the requests of one agent find its prompt cache.
    pub session_header: Option<String>,
    /// The family of the server, which decides the form of each request body and answer. It is a
    /// setting of the endpoint, because the server software, not the model, decides the form.
    pub wire: Wire,
}

impl Endpoint {
    const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;
}

impl Default for Endpoint {
    fn default() -> Endpoint {
        Endpoint {
            name: "default".into(),
            base_url: String::new(),
            api_key_env: None,
            headers: BTreeMap::new(),
            idle_timeout_ms: Endpoint::DEFAULT_IDLE_TIMEOUT_MS,
            parallel: DEFAULT_PARALLEL,
            retry: Retry::default(),
            thinking_budget: None,
            extra_body: Map::new(),
            send_store: None,
            session_header: None,
            wire: Wire::default(),
        }
    }
}

/// Retries of a request that failed in a way that can pass: no connection, 429 or 5xx.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retry {
    pub max: u32,
    pub first_delay_ms: u64,
    pub max_delay_ms: u64,
    /// The longest wait that a server may ask for with `Retry-After`. A longer one ends the tries
    /// at once, and the outcome names it.
    pub max_server_wait_ms: u64,
}

/// The default of `retry.max_server_wait_ms`.
pub const DEFAULT_MAX_SERVER_WAIT_MS: u64 = 300_000;

impl Retry {
    const DEFAULT_MAX: u32 = 3;
    const DEFAULT_FIRST_DELAY_MS: u64 = 1000;
    const DEFAULT_MAX_DELAY_MS: u64 = 30_000;
}

impl Default for Retry {
    fn default() -> Retry {
        Retry { max: Retry::DEFAULT_MAX, first_delay_ms: Retry::DEFAULT_FIRST_DELAY_MS, max_delay_ms: Retry::DEFAULT_MAX_DELAY_MS, max_server_wait_ms: DEFAULT_MAX_SERVER_WAIT_MS }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ThinkingBudget {
    pub field: String,
    pub by_effort: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Model {
    pub id: String,
    pub context_window: u64,
    pub max_tokens: Option<u64>,
    /// Thinking level to the `reasoning_effort` word that the server knows. A level without a
    /// word sends none. Without a table, the level goes as it is.
    pub efforts: Option<BTreeMap<String, Option<String>>>,
    pub images: bool,
    pub compaction: Option<Compaction>,
    pub reasoning_history: ReasoningHistory,
    /// The form that the reasoning of each earlier answer goes back in: a field, or thinking parts.
    /// Without it, the form that the server used for it. A router can send the reasoning in a field
    /// that the chat template of the model does not read.
    pub reasoning_field: Option<ReasoningForm>,
    /// The name of the server of the model, one of `endpoints`. Empty: the main `endpoint`.
    pub endpoint: String,
}

impl Default for Model {
    fn default() -> Model {
        Model {
            id: String::new(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_tokens: None,
            efforts: None,
            images: false,
            compaction: None,
            reasoning_history: ReasoningHistory::default(),
            reasoning_field: None,
            endpoint: String::new(),
        }
    }
}

/// Whether the history of a request holds the reasoning of the earlier answers. Some APIs ask for
/// it back when the request has tools, and fail or reason worse without it. The chat templates of
/// other models drop it, and the server then still counts its tokens as input.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningHistory {
    #[default]
    Keep,
    Drop,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Compaction {
    /// Tokens that stay free below the window, besides the answer.
    pub headroom_tokens: u64,
    pub summary_max_tokens: u64,
    /// At the end of a turn, a history of more tokens is compacted while the prompt cache of the
    /// server still holds it. Set it for a turn that a long pause follows, such as a review. The
    /// cache is empty after the pause, and a small history is cheaper to read than a large one.
    #[serde(default)]
    pub end_above_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentSpec {
    pub model: String,
    pub effort: Option<String>,
    pub persona: String,
    pub skill_dirs: Vec<PathBuf>,
    pub write: bool,
    pub edit: bool,
}

impl Default for AgentSpec {
    fn default() -> AgentSpec {
        AgentSpec { model: String::new(), effort: None, persona: String::new(), skill_dirs: Vec::new(), write: true, edit: true }
    }
}

impl AgentSpec {
    pub fn choice(&self) -> Choice {
        Choice { model: self.model.clone(), effort: self.effort.clone() }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    #[default]
    WorkspaceWrite,
    ReadOnly,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Helpers {
    pub max_active: usize,
    pub control_tools: bool,
    pub roles: Vec<Role>,
}

impl Helpers {
    const DEFAULT_MAX_ACTIVE: usize = 4;
}

impl Default for Helpers {
    fn default() -> Helpers {
        Helpers { max_active: Helpers::DEFAULT_MAX_ACTIVE, control_tools: true, roles: Vec::new() }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Role {
    /// The start tool, such as `start_researcher`. It must begin with `start_`.
    pub tool: String,
    /// The model of the helper. Without one, the helper takes the model and level of its lead.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The persona of the helper. Without one, it takes the persona of the main agent.
    pub persona: Option<String>,
    pub hide_tools: Vec<String>,
    pub skill_dirs: Vec<PathBuf>,
}

impl Role {
    pub fn choice(&self, lead: &Choice) -> Choice {
        match &self.model {
            Some(model) if !model.is_empty() => Choice { model: model.clone(), effort: self.effort.clone() },
            _ => lead.clone(),
        }
    }
}

/// An MCP server: over streamable HTTP with `url`, or over stdio with `command`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct McpServer {
    pub name: String,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// The variable that holds a token for the header `Authorization: Bearer TOKEN`, so that the
    /// token stays out of the config file. An unset or empty variable sends no such header.
    pub bearer_env: Option<String>,
    pub command: Vec<String>,
    pub timeout_ms: u64,
}

impl McpServer {
    const DEFAULT_TIMEOUT_MS: u64 = 120_000;
}

impl Default for McpServer {
    fn default() -> McpServer {
        McpServer { name: String::new(), url: None, headers: BTreeMap::new(), bearer_env: None, command: Vec::new(), timeout_ms: McpServer::DEFAULT_TIMEOUT_MS }
    }
}

#[derive(Clone, Debug)]
pub enum Transport {
    Http { url: String, headers: Vec<(String, String)> },
    Stdio { command: String, args: Vec<String> },
}

impl Endpoint {
    pub fn bearer(&self) -> Option<String> {
        self.api_key_env.as_deref().and_then(bearer_token)
    }

    pub fn with_session(&self, id: &str) -> std::borrow::Cow<'_, Endpoint> {
        match &self.session_header {
            Some(name) => {
                let mut endpoint = self.clone();
                endpoint.headers.insert(name.clone(), id.to_string());
                std::borrow::Cow::Owned(endpoint)
            }
            None => std::borrow::Cow::Borrowed(self),
        }
    }
}

impl McpServer {
    /// The transport of the server. `Config::check` refuses a server without one.
    pub fn transport(&self) -> Transport {
        match (&self.url, self.command.split_first()) {
            (Some(url), _) => {
                let mut headers: Vec<(String, String)> = self.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                if let Some(token) = self.bearer_env.as_deref().and_then(bearer_token) {
                    headers.push(("Authorization".into(), format!("Bearer {token}")));
                }
                Transport::Http { url: url.clone(), headers }
            }
            (None, Some((command, args))) => Transport::Stdio { command: command.clone(), args: args.to_vec() },
            (None, None) => Transport::Stdio { command: String::new(), args: Vec::new() },
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sandbox {
    pub runner: Runner,
    /// Texts in the output of a command that mean that the sandbox, not the command, failed.
    pub failure_signatures: Vec<String>,
    /// The folder that the commands see as /tmp, if the runner binds one. The file tools then
    /// map /tmp to it, so that both see the same files.
    pub tmp_dir: Option<PathBuf>,
    pub var_tmp_dir: Option<PathBuf>,
    /// Folders under /tmp or /var/tmp that the commands see at their own place.
    pub own_places: Vec<PathBuf>,
    /// Folders that the sandbox of the commands hides, which the file tools neither open nor
    /// search either. Full paths.
    pub hidden: Vec<PathBuf>,
    /// Folders in hidden ones that the sandbox shows, which the file tools may open. Full paths.
    pub shown: Vec<PathBuf>,
}

impl Sandbox {
    /// The own places under /tmp that the profile of a built-in runner binds back over the empty
    /// /tmp of each command, so that the commands see them, as `own_places` says. A runner program
    /// shows the folders itself, and gets none.
    pub fn places_to_bind(&self) -> Vec<PathBuf> {
        match self.runner {
            Runner::Named(RunnerName::Auto | RunnerName::Bwrap) => self.own_places.iter().filter(|p| p.starts_with("/tmp")).cloned().collect(),
            Runner::Named(RunnerName::Unsandboxed) | Runner::Command(_) => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged, try_from = "RunnerText")]
pub enum Runner {
    Named(RunnerName),
    Command(Vec<String>),
}

/// The runner as the config writes it. A name that is none of `RunnerName` gets an error that says
/// what fits, which the untagged enum alone cannot give.
#[derive(Deserialize)]
#[serde(untagged)]
enum RunnerText {
    Name(String),
    Command(Vec<String>),
    Other(Value),
}

impl TryFrom<RunnerText> for Runner {
    type Error = String;

    fn try_from(text: RunnerText) -> Result<Runner, String> {
        let wrong = |value: &dyn std::fmt::Display| format!("sandbox.runner is {value}, but it must be auto, bwrap, unsandboxed or a list of a program and its arguments");
        match text {
            RunnerText::Command(argv) => Ok(Runner::Command(argv)),
            RunnerText::Name(name) => serde_json::from_value(Value::String(name.clone())).map(Runner::Named).map_err(|_unknown_name| wrong(&format!("{name:?}"))),
            RunnerText::Other(value) => Err(wrong(&value)),
        }
    }
}

impl Default for Runner {
    fn default() -> Runner {
        Runner::Named(RunnerName::Auto)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerName {
    /// bwrap if it works on this computer. Without it, no command runs.
    Auto,
    Bwrap,
    /// No sandbox: each command runs as `bash -c` with all rights of the harness.
    Unsandboxed,
}

/// The program prefix of the commands: None if no command may run, an empty list for no sandbox.
pub type ResolvedRunner = Option<Vec<String>>;

/// How long the test run of bwrap may take. A bwrap that does not end in this time does not work.
const BWRAP_PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

fn bwrap_works() -> bool {
    let mut probe = std::process::Command::new("bwrap");
    probe.args(["--ro-bind", "/", "/", "true"]);
    matches!(crate::process::run_blocking(probe, BWRAP_PROBE_LIMIT, 0), Ok(crate::process::Blocking::Ended { code: Some(0), .. }))
}

impl Runner {
    pub fn resolve(&self) -> Result<ResolvedRunner> {
        Ok(match self {
            Runner::Named(RunnerName::Auto) => bwrap_works().then(|| vec!["bwrap".to_string()]),
            Runner::Named(RunnerName::Bwrap) => {
                if !bwrap_works() {
                    bail!("the sandbox runner bwrap does not work on this computer. Install it, or set sandbox.runner to another runner");
                }
                Some(vec!["bwrap".to_string()])
            }
            Runner::Named(RunnerName::Unsandboxed) => Some(Vec::new()),
            Runner::Command(argv) => {
                self.check()?;
                Some(argv.clone())
            }
        })
    }

    /// Refuses an empty program: it would mean no sandbox, which only the name unsandboxed may
    /// ask for.
    pub fn check(&self) -> Result<()> {
        if *self == Runner::Command(Vec::new()) {
            bail!("sandbox.runner is an empty list. Name a program, or the runner unsandboxed");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SkillFolders {
    pub project: Vec<PathBuf>,
    pub global: Vec<PathBuf>,
}

impl Default for SkillFolders {
    fn default() -> SkillFolders {
        SkillFolders { project: vec![".agents/skills".into()], global: vec!["~/.agents/skills".into()] }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct InstructionFiles {
    pub global: Vec<PathBuf>,
    pub names: Vec<String>,
}

impl Default for InstructionFiles {
    fn default() -> InstructionFiles {
        InstructionFiles { global: vec!["~/.agents/AGENTS.md".into()], names: ["AGENTS.md", "CLAUDE.md", "AGENTS.local.md", "CLAUDE.local.md"].map(String::from).to_vec() }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sessions {
    /// The folder of the sessions. Default: `$XDG_STATE_HOME/crewhand/sessions`, else
    /// `~/.local/state/crewhand/sessions`.
    pub dir: Option<PathBuf>,
    /// Names with a text each, which the program that starts the worker gives to its session. They
    /// stand in the head of the session file as they are, for the readers of the file. crewhand
    /// does not read them.
    pub labels: BTreeMap<String, String>,
}

impl Sessions {
    pub fn folder(&self) -> PathBuf {
        if let Some(dir) = &self.dir {
            return expand_home(dir);
        }
        let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".local/state"));
        state.join("crewhand/sessions")
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Notes {
    pub time_after_secs: Option<u64>,
    pub context: bool,
    pub continue_after_limit: Option<ContinueAfterLimit>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct ContinueAfterLimit {
    /// The most times in a row without a whole answer in between.
    pub row: u32,
    pub times: u32,
}

impl ContinueAfterLimit {
    const DEFAULT_ROW: u32 = 2;
    const DEFAULT_TIMES: u32 = 8;
}

impl Default for ContinueAfterLimit {
    fn default() -> ContinueAfterLimit {
        ContinueAfterLimit { row: ContinueAfterLimit::DEFAULT_ROW, times: ContinueAfterLimit::DEFAULT_TIMES }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Answers in a row with a tool call that is not JSON, before the turn ends. Each one is
    /// answered with a tool error first. 0 ends the turn at the first one.
    pub malformed_in_row: u32,
    /// The most seconds of one turn. When they pass, the turn stops as at SIGTERM: the session
    /// stays, and the status is `timed_out`. None: no limit of crewhand, as the caller holds one.
    pub turn_timeout_secs: Option<u64>,
    /// The most milliseconds that a call of `bash` waits for its command, whatever the call asks
    /// for. A command that passes them goes on as a background job, so a lower value gives a model
    /// the control back sooner when a command hangs. From `FEWEST_COMMAND_WAIT_MS` to
    /// `tools::bash::MAX_TIMEOUT_MS`.
    pub command_wait_ms: u64,
}

/// A shorter wait would move most commands to the background before they print a line.
pub const FEWEST_COMMAND_WAIT_MS: u64 = 1000;

impl Limits {
    const DEFAULT_MALFORMED_IN_ROW: u32 = 3;
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { malformed_in_row: Limits::DEFAULT_MALFORMED_IN_ROW, turn_timeout_secs: None, command_wait_ms: crate::tools::bash::MAX_TIMEOUT_MS }
    }
}

impl Limits {
    fn check(&self) -> Result<()> {
        let most = crate::tools::bash::MAX_TIMEOUT_MS;
        if !(FEWEST_COMMAND_WAIT_MS..=most).contains(&self.command_wait_ms) {
            bail!("limits.command_wait_ms is {}, but it must be from {FEWEST_COMMAND_WAIT_MS} to {most}", self.command_wait_ms);
        }
        Ok(())
    }
}

/// The most bytes of tool output that reach the model as they are: what a command keeps in memory.
pub const MOST_INLINE_BYTES: usize = 64_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ToolOutput {
    /// Output up to this many bytes reaches the model as it is. Longer output of a command, an MCP
    /// tool, a command tool, grep or glob is kept whole in a file of the worker's /tmp, and the model
    /// gets a digest and the path. From `FEWEST_INLINE_BYTES` to `MOST_INLINE_BYTES`.
    pub inline_bytes: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub match_lines: usize,
    /// Regular expressions, without case, of the lines that a digest shows from the middle.
    pub match_patterns: Vec<String>,
    pub line_chars: usize,
    /// Tools that limit their answers themselves, by their full names, such as `mcp__docs__search`.
    /// Their output reaches the model as it is up to `MOST_INLINE_BYTES`, also above `inline_bytes`.
    pub own_limit: Vec<String>,
    /// The most bytes of one kept file. Output after them is not kept, and the digest says so.
    pub file_bytes: usize,
    /// A `read` without `limit` gives the lines of the first this many bytes, so that a long file is
    /// read in parts. `whole` reads it all. 0 reads up to the line limit of the tool.
    pub read_bytes: usize,
    /// The most bytes of the answer of one `read` call, for a call that names several files. 0 keeps
    /// the limit of the tool.
    pub read_call_bytes: usize,
    /// A `read` that would give the same text as an earlier answer that the conversation still holds
    /// gets a note in its place. The same call once more gives the text.
    pub note_repeated_reads: bool,
}

impl ToolOutput {
    const DEFAULT_HEAD_LINES: usize = 25;
    const DEFAULT_TAIL_LINES: usize = 25;
    const DEFAULT_MATCH_LINES: usize = 20;
    const DEFAULT_LINE_CHARS: usize = 240;
    const DEFAULT_FILE_BYTES: usize = 32 << 20;
    const FEWEST_INLINE_BYTES: usize = 1024;
    const FEWEST_LINE_CHARS: usize = 40;
}

impl Default for ToolOutput {
    fn default() -> ToolOutput {
        let patterns = ["error", "fail", "fatal", "panic", "exception", "traceback", "assert"];
        ToolOutput {
            inline_bytes: MOST_INLINE_BYTES,
            own_limit: Vec::new(),
            head_lines: ToolOutput::DEFAULT_HEAD_LINES,
            tail_lines: ToolOutput::DEFAULT_TAIL_LINES,
            match_lines: ToolOutput::DEFAULT_MATCH_LINES,
            match_patterns: patterns.map(String::from).to_vec(),
            line_chars: ToolOutput::DEFAULT_LINE_CHARS,
            file_bytes: ToolOutput::DEFAULT_FILE_BYTES,
            read_bytes: 0,
            read_call_bytes: 0,
            note_repeated_reads: true,
        }
    }
}

impl ToolOutput {
    fn check(&self) -> Result<()> {
        let fewest = ToolOutput::FEWEST_INLINE_BYTES;
        if !(fewest..=MOST_INLINE_BYTES).contains(&self.inline_bytes) {
            bail!("tool_output.inline_bytes is {}, but it must be from {fewest} to {MOST_INLINE_BYTES}", self.inline_bytes);
        }
        if self.head_lines + self.tail_lines == 0 {
            bail!("tool_output.head_lines and tool_output.tail_lines are both 0, so a digest would show nothing");
        }
        if self.line_chars < ToolOutput::FEWEST_LINE_CHARS {
            bail!("tool_output.line_chars is {}, but a line of a digest needs at least {} characters", self.line_chars, ToolOutput::FEWEST_LINE_CHARS);
        }
        if self.file_bytes < self.inline_bytes {
            bail!("tool_output.file_bytes is smaller than tool_output.inline_bytes, so a kept file could not hold the output");
        }
        regex::RegexSetBuilder::new(&self.match_patterns)
            .case_insensitive(true)
            .build()
            .context("tool_output.match_patterns holds a pattern that is not a valid regular expression")?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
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

impl HookEvent {
    /// The event concerns one tool call, so that a list of tools can choose the calls of a hook.
    pub fn has_tool(self) -> bool {
        match self {
            HookEvent::BeforeTool | HookEvent::AfterTool => true,
            HookEvent::AfterAnswer | HookEvent::RunStart | HookEvent::RunEnd | HookEvent::BeforeCompact | HookEvent::AfterCompact => false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HookSpec {
    pub event: HookEvent,
    /// The program and its arguments. No shell runs it.
    pub command: Vec<String>,
    /// Glob patterns of the tool names that the hook sees, such as `mcp__*`. Empty: all.
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "HookSpec::default_timeout")]
    pub timeout_secs: u64,
    /// The hook runs for helpers too.
    #[serde(default = "yes")]
    pub helpers: bool,
}

impl HookSpec {
    pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

    fn default_timeout() -> u64 {
        Self::DEFAULT_TIMEOUT_SECS
    }
}

/// A tool that a program runs. `docs/hooks.md` gives its input and output.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    #[serde(default = "ToolSpec::no_parameters")]
    pub parameters: Value,
    pub command: Vec<String>,
    #[serde(default = "ToolSpec::default_timeout")]
    pub timeout_secs: u64,
    /// Helpers get the tool too.
    #[serde(default = "yes")]
    pub helpers: bool,
}

impl ToolSpec {
    pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

    fn default_timeout() -> u64 {
        Self::DEFAULT_TIMEOUT_SECS
    }

    fn no_parameters() -> Value {
        serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
    }
}

fn yes() -> bool {
    true
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn expand_home(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// The token in the variable `name` of `bearer_env` or `api_key_env`. An empty value counts as
/// unset.
fn bearer_token(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|t| !t.is_empty())
}

fn check_headers(place: &str, headers: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in headers {
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() || reqwest::header::HeaderValue::from_str(value).is_err() {
            bail!("{place} has the header {name:?}, which HTTP does not allow in a name or a value");
        }
    }
    Ok(())
}

/// Merges `from` into `into`: maps key by key, every other value replaces.
pub fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in b {
                merge(a.entry(key).or_insert(Value::Null), value);
            }
        }
        (slot, value) => *slot = value,
    }
}

impl Config {
    pub fn secret_names(&self) -> Vec<String> {
        let endpoints = std::iter::once(&self.endpoint).chain(&self.endpoints).filter_map(|e| e.api_key_env.clone());
        endpoints.chain(self.mcp.iter().filter_map(|m| m.bearer_env.clone())).filter(|name| !name.is_empty()).collect()
    }

    pub fn load(files: &[PathBuf]) -> Result<Config> {
        let config = Config::read(files)?;
        config.check()?;
        Ok(config)
    }

    /// The config of several files, merged in their order, before the check: the command line can
    /// still change it.
    pub fn read(files: &[PathBuf]) -> Result<Config> {
        let mut merged = Value::Object(Map::new());
        for file in files {
            let text = std::fs::read_to_string(file).with_context(|| format!("cannot read the config {}", file.display()))?;
            let value: Value = serde_norway::from_str(&text).with_context(|| format!("cannot parse the config {}", file.display()))?;
            if !value.is_null() {
                merge(&mut merged, value);
            }
        }
        serde_json::from_value(merged).context("the config is not valid")
    }

    /// Makes each path of the config a full path: `~/` names the home folder, and a relative path
    /// starts in `base`, the folder where crewhand started, so that it means the same after the change
    /// into the work folder. A program path counts if it holds a `/`. `skills.project` stays
    /// relative to the project, and `sandbox.own_places` are places as the commands see them.
    pub fn resolve_paths(&mut self, base: &Path) {
        // Without HOME, a path in the home folder stays relative, and then starts in base too.
        let full = |p: &Path| base.join(if p.starts_with("~") { expand_home(p) } else { p.to_path_buf() });
        let path = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = full(p);
            }
        };
        let program = |argv: &mut Vec<String>| {
            if let Some(first) = argv.first_mut()
                && first.contains('/')
                && Path::new(first.as_str()).is_relative()
            {
                *first = full(Path::new(first.as_str())).display().to_string();
            }
        };
        self.sessions.dir.iter_mut().for_each(path);
        self.sandbox.tmp_dir.iter_mut().for_each(path);
        self.sandbox.var_tmp_dir.iter_mut().for_each(path);
        self.skills.global.iter_mut().for_each(path);
        self.instructions.global.iter_mut().for_each(path);
        self.agent.skill_dirs.iter_mut().for_each(path);
        self.helpers.roles.iter_mut().flat_map(|r| r.skill_dirs.iter_mut()).for_each(path);
        if let Runner::Command(argv) = &mut self.sandbox.runner {
            program(argv);
        }
        self.mcp.iter_mut().for_each(|s| program(&mut s.command));
        self.hooks.iter_mut().for_each(|h| program(&mut h.command));
        self.tools.iter_mut().for_each(|t| program(&mut t.command));
    }

    pub fn model(&self, id: &str) -> Model {
        self.models.iter().find(|m| m.id == id).cloned().unwrap_or(Model { id: id.into(), ..Model::default() })
    }

    pub fn endpoint_for(&self, id: &str) -> &Endpoint {
        let name = self.models.iter().find(|m| m.id == id).map_or("", |m| m.endpoint.as_str());
        self.endpoints.iter().find(|e| !name.is_empty() && e.name == name).unwrap_or(&self.endpoint)
    }

    pub fn role(&self, tool: &str) -> Option<&Role> {
        self.helpers.roles.iter().find(|r| r.tool == tool)
    }

    pub fn check(&self) -> Result<()> {
        self.check_endpoint()?;
        self.check_sandbox()?;
        self.tool_output.check()?;
        self.limits.check()?;
        self.check_tool_names()?;
        if self.sessions.labels.keys().any(|name| name.trim().is_empty()) {
            bail!("sessions.labels has a label without a name. Give each label a name");
        }
        for hook in &self.hooks {
            if hook.command.is_empty() {
                bail!("a hook of {:?} has no command", hook.event);
            }
            if hook.timeout_secs == 0 {
                bail!("a hook of {:?} has timeout_secs 0, so it could never end in time. Give it at least 1", hook.event);
            }
            // An event without a tool would never match the list, so the hook would never run.
            if !hook.event.has_tool() && !hook.tools.is_empty() {
                bail!("a hook of {:?} has tools, but that event has no tool call. Remove the list", hook.event);
            }
            for pattern in &hook.tools {
                globset::Glob::new(pattern).with_context(|| format!("the tool pattern {pattern} of a hook is not valid"))?;
            }
        }
        crate::prompts::Prompts::check(&self.prompts)
    }

    fn check_endpoint(&self) -> Result<()> {
        if self.agent.model.trim().is_empty() {
            bail!("agent.model is empty: name the model of the agent");
        }
        check_server("endpoint", &self.endpoint)?;
        for server in &self.endpoints {
            if server.name == self.endpoint.name {
                bail!("endpoints holds a server named {}, the name of the main endpoint. Give it another name", server.name);
            }
            check_server(&format!("endpoints.{}", server.name), server)?;
        }
        if let Some(name) = first_twice(self.endpoints.iter().map(|e| e.name.as_str())) {
            bail!("two servers of endpoints have the name {name}");
        }
        for model in self.models.iter().filter(|m| !m.endpoint.is_empty()) {
            if !self.endpoints.iter().any(|e| e.name == model.endpoint) {
                bail!("model {} names the endpoint {}, which endpoints does not hold", model.id, model.endpoint);
            }
        }
        for model in &self.models {
            let server = self.endpoint_for(&model.id);
            server.wire.check_reasoning_field(model.reasoning_field).with_context(|| format!("model {} of the endpoint {}", model.id, server.name))?;
        }
        Ok(())
    }

    fn check_sandbox(&self) -> Result<()> {
        self.sandbox.runner.check()?;
        if let Some(place) = self.sandbox.own_places.iter().find(|p| p.is_relative()) {
            bail!("sandbox.own_places holds {}, but each own place is a full path, as the commands see it", place.display());
        }
        for (field, list) in [("hidden", &self.sandbox.hidden), ("shown", &self.sandbox.shown)] {
            if let Some(folder) = list.iter().find(|p| p.is_relative()) {
                bail!("sandbox.{field} holds {}, but each folder is a full path", folder.display());
            }
        }
        // The bwrap profile of crewhand shows the whole computer read only, so with a named runner the
        // commands could read what the file tools hide.
        if !self.sandbox.hidden.is_empty() && !matches!(self.sandbox.runner, Runner::Command(_)) {
            bail!("sandbox.hidden needs a runner that hides these folders from the commands too: a program in sandbox.runner");
        }
        Ok(())
    }

    fn check_tool_names(&self) -> Result<()> {
        if let Some(name) = first_twice(self.mcp.iter().map(|s| s.name.as_str())) {
            bail!("two MCP servers have the name {name}");
        }
        if let Some(tool) = first_twice(self.helpers.roles.iter().map(|r| r.tool.as_str())) {
            bail!("two helper roles have the tool {tool}");
        }
        if let Some(name) = first_twice(self.tools.iter().map(|t| t.name.as_str())) {
            bail!("two tools have the name {name}");
        }
        for server in &self.mcp {
            if server.name.is_empty() || server.name.contains("__") {
                bail!("the MCP server \"{}\" needs a name without \"__\"", server.name);
            }
            if server.url.is_some() == !server.command.is_empty() {
                bail!("the MCP server {} needs either url or command", server.name);
            }
            check_headers(&format!("the headers of the MCP server {}", server.name), &server.headers)?;
            if let Some(name) = &server.bearer_env {
                if server.url.is_none() {
                    bail!("the MCP server {} has bearer_env, so it needs a url", server.name);
                }
                check_bearer(&format!("the MCP server {}", server.name), name, &server.headers)?;
            }
        }
        for role in &self.helpers.roles {
            if !role.tool.starts_with("start_") || role.tool.len() == "start_".len() {
                bail!("the helper role {} needs a tool name that starts with start_", role.tool);
            }
        }
        for tool in &self.tools {
            if !crate::tools::kind::Tool::is_custom(&tool.name) {
                bail!("the tool name {} is taken by a built-in, MCP or helper tool", tool.name);
            }
            if tool.command.is_empty() {
                bail!("the tool {} has no command", tool.name);
            }
            if tool.timeout_secs == 0 {
                bail!("the tool {} has timeout_secs 0, so it could never end in time. Give it at least 1", tool.name);
            }
        }
        Ok(())
    }
}

fn first_twice<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut seen = std::collections::HashSet::new();
    names.into_iter().find(|name| !seen.insert(*name))
}

fn check_server(field: &str, server: &Endpoint) -> Result<()> {
    if server.base_url.trim().is_empty() {
        bail!("{field}.base_url is empty: name the URL of the model server, such as http://127.0.0.1:8000/v1");
    }
    if server.parallel == 0 {
        bail!("{field}.parallel is 0: give the number of requests that the model server serves at once, at least 1");
    }
    check_headers(&format!("{field}.headers"), &server.headers)?;
    server.wire.check_send_store(server.send_store).with_context(|| format!("{field}.send_store"))?;
    if let Some(name) = &server.session_header {
        check_headers(&format!("{field}.session_header"), &BTreeMap::from([(name.clone(), "session".to_string())]))?;
    }
    match &server.api_key_env {
        Some(name) => check_bearer(&format!("the server {field}"), name, &server.headers),
        None => Ok(()),
    }
}

/// The one rule of a token from the variable `name`, for the key of the endpoint and the token of
/// an MCP server: it is named in one place, not also in an Authorization header, and HTTP can send
/// it.
fn check_bearer(owner: &str, name: &str, headers: &BTreeMap<String, String>) -> Result<()> {
    if headers.keys().any(|k| k.eq_ignore_ascii_case("authorization")) {
        bail!("{owner} has its token in {name} and an Authorization header: name it in one place");
    }
    match bearer_token(name) {
        Some(token) => check_headers(&format!("the token in {name} of {owner}"), &BTreeMap::from([("Authorization".into(), format!("Bearer {token}"))])),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
