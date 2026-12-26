//! The settings of a worker as types: the form of a config file of crewhand, with each default.
//! This module owns the names of the settings, their words and their defaults. `docs/config.md`
//! of crewhand describes them. The checks of a config and the reading of its files are in
//! `crewhand::config`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::ReasoningForm;
pub use crate::hooks::Event as HookEvent;

/// The family of a model server: the form of its request body and of its answers.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    /// The chat completions API of OpenAI, which most servers speak.
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    /// The API of Mistral: no field `store`, and reasoning only as thinking parts.
    Mistral,
    /// DeepSeek: the reasoning of earlier answers in `reasoning_content`.
    DeepSeek,
    /// The Qwen models.
    Qwen,
    /// The GLM models of Z.ai.
    Glm,
}

pub const DEFAULT_CONTEXT_WINDOW: u64 = 131_072;
/// The `parallel` of the main endpoint: more requests at once than a worker with the default number
/// of helpers sends, so that none waits.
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
    /// The requests that the server serves at once. When more agents of a worker run on it, they take
    /// turns by whole turns (`agent::gate`), so that each keeps its prompt cache. Without it, the
    /// main endpoint has DEFAULT_PARALLEL, and one of `endpoints` has no limit.
    pub parallel: Option<usize>,
    pub retry: Retry,
    /// A field of the request that gets a token budget for each thinking level.
    pub thinking_budget: Option<ThinkingBudget>,
    pub extra_body: Map<String, Value>,
    /// Whether each request says `"store": false`, so that the server keeps no copy of the conversation.
    /// Off for a server that refuses a field that it does not know. Without it, the wire format decides.
    pub send_store: Option<bool>,
    /// Headers that get the id of the session of each request, for servers that route by session,
    /// so that the requests of one agent find its prompt cache. One name or a list.
    pub session_header: Option<OneOrMany<String>>,
    /// Fields of the request body that get the same id, for servers that read it there, such as a
    /// cache key.
    pub session_body_fields: Vec<String>,
    /// Whose session id the requests of a helper carry.
    pub session_scope: SessionScope,
    /// Headers of each answer that the session records beside the answer, such as the id that a
    /// gateway gives a request, so that a reader can find out what served it.
    pub record_headers: Vec<String>,
    /// The family of the server, which decides the form of each request body and answer. It is a
    /// setting of the endpoint, because the server software, not the model, decides the form.
    pub wire: Wire,
}

impl Endpoint {
    pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;
}

impl Default for Endpoint {
    fn default() -> Endpoint {
        Endpoint {
            name: "default".into(),
            base_url: String::new(),
            api_key_env: None,
            headers: BTreeMap::new(),
            idle_timeout_ms: Endpoint::DEFAULT_IDLE_TIMEOUT_MS,
            parallel: None,
            retry: Retry::default(),
            thinking_budget: None,
            extra_body: Map::new(),
            send_store: None,
            session_header: None,
            session_body_fields: Vec::new(),
            session_scope: SessionScope::default(),
            record_headers: Vec::new(),
            wire: Wire::default(),
        }
    }
}

/// Whose session id the requests of an agent carry in `session_header` and `session_body_fields`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    /// Each agent sends its own id.
    #[default]
    Own,
    /// A helper sends the id of the session of the agent that started it, so that a router keeps
    /// the whole worker together.
    Root,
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
    pub const DEFAULT_MAX: u32 = 3;
    pub const DEFAULT_FIRST_DELAY_MS: u64 = 1000;
    pub const DEFAULT_MAX_DELAY_MS: u64 = 30_000;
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
    /// The model name that the server knows.
    pub id: String,
    /// The name that an agent or a helper role uses for this entry. Without it, the `id`. Two
    /// entries with one `id` and two names give two uses of one model, each with its own limits.
    pub name: Option<String>,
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
    /// that the chat template of the model does not read. A list sends it in each of its fields.
    pub reasoning_field: Option<ReasoningFields>,
    /// The request field that carries `max_tokens`. Without it, the field that the servers of the
    /// wire format of the endpoint read.
    pub max_tokens_field: Option<MaxTokensField>,
    /// The name of the server of the model, one of `endpoints`. Empty: the main `endpoint`.
    pub endpoint: String,
}

impl Model {
    /// The name that finds this entry.
    pub fn key(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

impl Default for Model {
    fn default() -> Model {
        Model {
            id: String::new(),
            name: None,
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_tokens: None,
            efforts: None,
            images: false,
            compaction: None,
            reasoning_history: ReasoningHistory::default(),
            reasoning_field: None,
            max_tokens_field: None,
            endpoint: String::new(),
        }
    }
}

/// The forms of `reasoning_field`: one word, or a list of words for a gateway whose backends read
/// different fields.
pub type ReasoningFields = OneOrMany<ReasoningForm>;

/// A setting that takes one value or a list of values. It is written in the shape that it was read
/// in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OneOrMany<T> {
    One(T),
    Several(Vec<T>),
}

impl<T> OneOrMany<T> {
    pub fn as_slice(&self) -> &[T] {
        match self {
            OneOrMany::One(value) => std::slice::from_ref(value),
            OneOrMany::Several(values) => values,
        }
    }
}

impl<T> From<T> for OneOrMany<T> {
    fn from(value: T) -> OneOrMany<T> {
        OneOrMany::One(value)
    }
}

impl<T: Serialize> Serialize for OneOrMany<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            OneOrMany::One(value) => value.serialize(serializer),
            OneOrMany::Several(values) => values.serialize(serializer),
        }
    }
}

/// By hand, so that a wrong word gets the error of `T`, such as the list of valid words of an enum.
impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for OneOrMany<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<OneOrMany<T>, D::Error> {
        struct Values<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::de::DeserializeOwned> serde::de::Visitor<'de> for Values<T> {
            type Value = OneOrMany<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("one value or a list of values")
            }
            fn visit_str<E: serde::de::Error>(self, word: &str) -> Result<OneOrMany<T>, E> {
                T::deserialize(serde::de::value::StrDeserializer::<E>::new(word)).map(OneOrMany::One)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<OneOrMany<T>, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<T>()? {
                    values.push(value);
                }
                Ok(OneOrMany::Several(values))
            }
        }
        deserializer.deserialize_any(Values(std::marker::PhantomData))
    }
}

/// The request field that carries the most tokens of an answer. Some servers read only one of them
/// and ignore the other, so a limit in the wrong field has no effect.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// The older name, which most servers outside OpenAI read.
    MaxTokens,
    /// The current name of the API of OpenAI.
    MaxCompletionTokens,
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
    /// When a run goes on with a session, a history of more tokens is compacted before the new
    /// message. Set it for a run that follows a long pause and brings a new job, so that the
    /// summary is not made in the middle of that job. It does not count for helpers.
    #[serde(default)]
    pub start_above_tokens: Option<u64>,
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
    pub const DEFAULT_MAX_ACTIVE: usize = 4;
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
            _ => Choice { model: lead.model.clone(), effort: self.effort.clone().or_else(|| lead.effort.clone()) },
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
    pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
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
    pub const DEFAULT_ROW: u32 = 2;
    pub const DEFAULT_TIMES: u32 = 8;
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
    /// `MOST_COMMAND_WAIT_MS`.
    pub command_wait_ms: u64,
}

/// A shorter wait would move most commands to the background before they print a line.
pub const FEWEST_COMMAND_WAIT_MS: u64 = 1000;
/// The longest wait of a call of `bash` for its command, and the default of `limits.command_wait_ms`.
pub const MOST_COMMAND_WAIT_MS: u64 = 600_000;

impl Limits {
    pub const DEFAULT_MALFORMED_IN_ROW: u32 = 3;
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { malformed_in_row: Limits::DEFAULT_MALFORMED_IN_ROW, turn_timeout_secs: None, command_wait_ms: MOST_COMMAND_WAIT_MS }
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
    pub const DEFAULT_HEAD_LINES: usize = 25;
    pub const DEFAULT_TAIL_LINES: usize = 25;
    pub const DEFAULT_MATCH_LINES: usize = 20;
    pub const DEFAULT_LINE_CHARS: usize = 240;
    pub const DEFAULT_FILE_BYTES: usize = 32 << 20;
    pub const FEWEST_INLINE_BYTES: usize = 1024;
    pub const FEWEST_LINE_CHARS: usize = 40;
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

/// Joins two files of a config, as crewhand reads several files: `from` goes into `into`, a table
/// key by key, and every other value replaces. A list replaces a list. It does not grow.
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

    /// The entry that an agent means with `name`. A name that no entry has is the id of a model
    /// of the server, with the defaults.
    pub fn model(&self, name: &str) -> Model {
        self.models.iter().find(|m| m.key() == name).cloned().unwrap_or(Model { id: name.into(), ..Model::default() })
    }

    pub fn endpoint_for(&self, model: &str) -> &Endpoint {
        let name = self.models.iter().find(|m| m.key() == model).map_or("", |m| m.endpoint.as_str());
        self.endpoints.iter().find(|e| !name.is_empty() && e.name == name).unwrap_or(&self.endpoint)
    }

    pub fn role(&self, tool: &str) -> Option<&Role> {
        self.helpers.roles.iter().find(|r| r.tool == tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_parts_of_a_config_join_table_by_table_and_a_list_replaces_a_list() {
        let mut whole = serde_json::json!({"limits": {"malformed_in_row": 2}, "models": [{"id": "a"}], "permission": "read-only"});
        merge(&mut whole, serde_json::json!({"limits": {"turn_timeout_secs": 60}, "models": [{"id": "b"}], "sessions": {"labels": {"role": "coder"}}}));
        merge(&mut whole, serde_json::json!({"permission": "workspace-write"}));
        let config: Config = serde_json::from_value(whole).unwrap();
        assert_eq!((config.limits.malformed_in_row, config.limits.turn_timeout_secs), (2, Some(60)), "a table keeps the settings of both parts");
        assert_eq!(config.models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["b"], "a list of a later part replaces the list");
        assert_eq!((config.permission, config.sessions.labels.get("role").map(String::as_str)), (Permission::WorkspaceWrite, Some("coder")));
    }
}
