//! The loop of one agent: ask the model, run its tool calls, repeat until it answers without a
//! call. The worker is one agent. Its helpers are more agents in the same process, each with its
//! own session, persona, folder and history.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::compact;
use crate::config::{Choice, Config};
use crate::hooks::{self, AgentFacts, Answer, Extension, Facts, Hooks};
use crate::llm::{self, Totals};
use crate::prompts::{Prompts, Text};
use crate::repeat;
use crate::replay;
use crate::session::record::{Code, Fault, Reason, ReplayCheck, RequestConfig};
use crate::session::{Held, Session, Source};
use crate::tools::kind::{Access, Builtin, Tool, fix_names};
use crate::tools::{self, Skill, bash, mcp};
use crate::wire::{self, Call, Message, Reply};

mod cut;
mod dispatch;
pub(crate) mod gate;
mod helpers;
mod prompt;

pub(crate) use cut::{Report, Rest};
use dispatch::Output;
use prompt::instructions;

pub(crate) struct Shared {
    pub config: Config,
    pub client: reqwest::Client,
    pub mcp: Vec<Arc<mcp::Client>>,
    /// The work folder of the worker: the root of the sandbox and of its writes.
    pub cwd: PathBuf,
    pub git_root: Option<PathBuf>,
    pub sessions: PathBuf,
    pub writable: bool,
    pub runner: Option<Vec<String>>,
    pub started: Instant,
    pub tmp: tools::tmp::TmpView,
    pub view: Arc<tools::fs::View>,
    pub output: Arc<tools::output::Store>,
    /// The sources of the hooks and added tools of each agent, in the order that they run.
    pub extensions: Vec<Arc<dyn Extension>>,
    pub prompts: Prompts,
    pub gates: gate::Gates,
}

/// One call of an answer on its way through `run_calls`.
struct Planned {
    /// The arguments that the call runs with: as written, or with their names put right.
    args: Value,
    /// None for a call that was refused before it could run.
    kind: Option<Tool>,
    /// The note of the repeat guard.
    note: Option<String>,
    /// The harness put the names of the arguments right, so the call runs otherwise than written.
    fixed: bool,
    /// The arguments were JSON.
    parsed: bool,
    result: Option<Output>,
}

impl Planned {
    /// A call that still has to run and only reads.
    fn reads(&self) -> bool {
        self.result.is_none() && self.kind.as_ref().is_some_and(|tool| tool.access() == Access::Read)
    }
}

enum HelperWait {
    /// No wait: no helper runs, or a notice waits already.
    None,
    Heard,
    TimedOut,
}

/// What follows an answer without calls.
enum Next {
    Done(Report),
    Step,
    /// A step that does not wait for the turn of the agent at its endpoint.
    StepAtOnce,
}

type Parsed = Vec<Result<Value, serde_json::Error>>;

pub(crate) enum Stop {
    /// The model wrote tool calls whose arguments are not JSON in more answers in a row than
    /// `limits.malformed_in_row` allows. The text starts with `MALFORMED_RESPONSE`, which a caller
    /// can look for to continue the session.
    Malformed(String),
    Failed(anyhow::Error),
}

const HELPER_WAIT: Duration = Duration::from_secs(30 * 60);

struct HelperHandle {
    name: String,
    label: String,
    tx: mpsc::UnboundedSender<String>,
    running: Arc<AtomicBool>,
}

pub(crate) struct Agent {
    shared: Arc<Shared>,
    helper: bool,
    /// The session of the agent that started this helper, at the root of the worker.
    started_by: Option<String>,
    choice: Choice,
    persona: String,
    skills: Vec<Skill>,
    /// The folder of relative paths and of commands. working_directory changes it.
    cwd: PathBuf,
    pub session: Session,
    history: Vec<Held>,
    jobs: bash::Jobs,
    notices_tx: mpsc::UnboundedSender<String>,
    notices: mpsc::UnboundedReceiver<String>,
    pending: Vec<String>,
    /// Messages with an image, from read_image, for after the tool results of a step.
    images: Vec<Message>,
    helpers: Vec<HelperHandle>,
    /// The gate of the endpoint that serves the model of this agent.
    gate: Arc<gate::Gate>,
    rank: gate::Rank,
    last_prompt: u64,
    /// The next turn is the first of a run that goes on with a session of an earlier run.
    goes_on: bool,
    /// The length of the history at the last request, to estimate what came after it.
    sent_len: usize,
    turn: u64,
    step: u64,
    /// The model, the level and the number of tools of the last request header in the session.
    header: Option<(Choice, usize)>,
    malformed_row: u32,
    hooks: Hooks,
    repeats: repeat::Guard,
    cut: cut::CutAnswers,
    /// The verdicts on whether the server counted the reasoning that went back.
    replay: replay::Watch,
    pub usage: Totals,
    progress: Option<Arc<crate::worker::Progress>>,
    tools: Vec<Value>,
    /// The kind of each offered tool, in the order of `tools`.
    kinds: Vec<Tool>,
}

fn malformed_text(call: &Call, error: &serde_json::Error) -> String {
    format!("MALFORMED_RESPONSE: Tool call \"{}\": {error}\n\nReceived arguments:\n{}", call.name, call.arguments)
}

/// Whether an offered tool may run with these arguments: no wider sandbox, and the schema of a
/// tool that is not of an MCP server, which checks its arguments itself.
fn check_call(tool: &Tool, schema: &Value, args: &Value) -> Result<(), String> {
    if args.get("sandbox_permissions").is_some_and(|v| !v.is_null()) {
        return Err("approval prompts are disabled in this session, so a wider sandbox is refused. Work within the folders of your task.".into());
    }
    match tool {
        Tool::Mcp { .. } => Ok(()),
        Tool::Builtin(_) | Tool::StartHelper(_) | Tool::Custom(_) => tools::check_args(&schema["parameters"], args),
    }
}

pub(crate) struct Profile {
    pub helper: bool,
    pub choice: Choice,
    pub persona: String,
    /// Tools that the agent does not get, by the start of their names.
    pub hidden: Vec<String>,
    pub skill_dirs: Vec<PathBuf>,
}

impl Profile {
    pub(crate) fn main(config: &Config) -> Profile {
        Profile { helper: false, choice: config.agent.choice(), persona: config.agent.persona.clone(), hidden: Vec::new(), skill_dirs: config.agent.skill_dirs.clone() }
    }
}

/// The schemas of the tools that an agent offers its model, sorted by name.
fn offered_tools(shared: &Shared, hooks: &Hooks, helper: bool, model: &str, hidden: &[String]) -> Vec<Value> {
    let s = &shared.config;
    let mut list = tools::built_in(s.agent.write, s.agent.edit);
    if s.model(model).images {
        list.push(tools::read_image());
    }
    list.extend(hooks.tool_schemas());
    if !helper && !s.helpers.roles.is_empty() {
        let names: Vec<String> = s.helpers.roles.iter().map(|r| r.tool.clone()).collect();
        let mut more = tools::helper_tools(&names);
        if !s.helpers.control_tools {
            more.retain(|t| matches!(Tool::parse(t["name"].as_str().unwrap_or("")), Some(Tool::StartHelper(_))));
        }
        list.extend(more);
    }
    let with_resources: Vec<String> = shared.mcp.iter().filter(|c| c.resources).map(|c| c.name.clone()).collect();
    if !with_resources.is_empty() {
        list.extend(tools::resource_tools(&with_resources));
    }
    for client in &shared.mcp {
        list.extend(client.tools.iter().cloned());
    }
    list.retain(|t| !hidden.iter().any(|p| t["name"].as_str().unwrap_or("").starts_with(p.as_str())));
    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    list
}

impl Agent {
    pub(crate) fn new(shared: Arc<Shared>, profile: Profile, session: Session, history: Vec<Held>) -> Agent {
        let Profile { helper, choice, persona, hidden, skill_dirs } = profile;
        let s = &shared.config;
        let folders = tools::skill_folders(shared.git_root.as_deref().unwrap_or(&shared.cwd), &s.skills, &skill_dirs);
        let (notices_tx, notices) = mpsc::unbounded_channel();
        let hooks = Hooks::new(&shared.extensions, &AgentFacts { work: &shared.cwd, helper, tmp_mapped: shared.tmp.own.is_some() });
        let list = offered_tools(&shared, &hooks, helper, &choice.model, &hidden);
        Agent {
            skills: tools::skills(&folders, &shared.view),
            jobs: bash::Jobs::new(notices_tx.clone(), shared.output.clone(), s.secret_names()),
            notices_tx,
            notices,
            pending: Vec::new(),
            images: Vec::new(),
            helpers: Vec::new(),
            gate: shared.gates.get(&shared.config.endpoint_for(&choice.model).name),
            rank: gate::LEAD,
            last_prompt: 0,
            goes_on: false,
            sent_len: 0,
            turn: 0,
            step: 0,
            header: None,
            malformed_row: 0,
            hooks,
            repeats: repeat::Guard::default(),
            cut: cut::CutAnswers::new(shared.config.notes.continue_after_limit),
            replay: replay::Watch::default(),
            usage: Totals::default(),
            progress: None,
            kinds: list.iter().filter_map(|t| Tool::parse(t["name"].as_str().unwrap_or(""))).collect(),
            tools: list,
            cwd: shared.cwd.clone(),
            shared,
            helper,
            started_by: None,
            choice,
            persona,
            session,
            history,
        }
    }

    pub(crate) fn report_to(&mut self, progress: Arc<crate::worker::Progress>) {
        self.progress = Some(progress);
    }

    fn publish_usage(&self) {
        if let Some(progress) = &self.progress {
            progress.set_usage(&self.usage);
        }
    }

    /// The verdicts on the replay of reasoning of a continued session, from its records.
    pub(crate) fn resume_replay(&mut self, last: Option<&ReplayCheck>, turns_to_not_counted: u64) {
        self.replay = replay::Watch::resumed(last, turns_to_not_counted);
    }

    pub(crate) fn reasoning_replay(&self) -> Option<crate::worker::ReplaySummary> {
        self.replay.summary()
    }

    /// Judges the reasoning of the answer before `reply` by the prompt of its request, and warns
    /// when the verdict of the session turns.
    fn measure(&mut self, reply: &Reply, sent: wire::Sent) -> Option<ReplayCheck> {
        let visible = reply.text.len() + reply.calls.iter().map(|c| c.name.len() + c.arguments.len()).sum::<usize>();
        let reasoning = replay::reasoning_tokens(reply.usage.reasoning, reply.usage.output, reply.reasoning.len(), visible);
        let point = replay::Point { prompt: reply.usage.prompt(), plain_bytes: sent.plain_bytes, reasoning };
        let check = self.replay.observe(self.step, point, sent.reasoning)?;
        let history = self.shared.config.model(&self.choice.model).reasoning_history;
        if let Some(warning) = replay::warning(&check, &self.session.id, history, self.replay.summary().map_or(0, |s| s.turns_to_not_counted)) {
            eprintln!("{warning}");
        }
        if let Some(progress) = &self.progress {
            progress.set_reasoning_replay(self.replay.summary());
        }
        Some(check)
    }

    /// The endpoint with the session id that the requests of this agent carry: its own, or with
    /// `session_scope: root` that of the agent that started it.
    fn with_session<'a>(&self, endpoint: &'a crate::config::Endpoint) -> std::borrow::Cow<'a, crate::config::Endpoint> {
        let id = match (endpoint.session_scope, &self.started_by) {
            (crate::config::SessionScope::Root, Some(root)) => root,
            (crate::config::SessionScope::Own, _) | (crate::config::SessionScope::Root, None) => &self.session.id,
        };
        crate::config::with_session(endpoint, id)
    }

    /// The next answer brings the rest of a report that the last turn of the session asked for.
    pub(crate) fn resume_rest(&mut self, rest: Rest) {
        self.cut.resume(rest);
    }

    /// A run goes on with the session of an earlier run, which can lie a long pause back. A helper
    /// never says this: its next message comes from its parent in the same run.
    pub(crate) fn goes_on(&mut self) {
        self.goes_on = true;
    }

    /// The size of the last request of a session that goes on, and how many messages it held.
    pub(crate) fn set_last_prompt(&mut self, tokens: u64, sent_len: usize) {
        self.last_prompt = tokens;
        self.sent_len = sent_len.min(self.history.len());
    }

    /// The folder of a continued session. A folder that is gone or outside the work folder is not
    /// taken.
    pub(crate) fn set_cwd(&mut self, folder: &str) {
        // The path comes from a file: a ".." or a link must not lead out of the work folder.
        if let Ok(path) = PathBuf::from(folder).canonicalize()
            && path.is_dir()
            && path.starts_with(&self.shared.cwd)
        {
            self.cwd = path;
        }
    }

    fn push_user(&mut self, text: String, source: Source) {
        if source == Source::User {
            self.repeats.reset();
        }
        let seq = self.session.user_message(&text, source);
        self.history.push(Held { seq, message: Message::user(text) });
    }

    pub(crate) fn open(&mut self, task: String) {
        let system = self.system_prompt();
        self.session.system_message(&system);
        self.push_user(task, Source::User);
        let rules = instructions(&self.cwd, self.shared.git_root.as_deref(), &self.shared.config.instructions, &self.shared.view);
        if !rules.is_empty() {
            let text = self.shared.prompts.fill(Text::Instructions, &[("files", &rules)]);
            self.push_user(text, Source::Instructions);
        }
        let facts = self.session_facts(false);
        self.push_user(facts, Source::RuntimeContext);
        if let Some(catalog) = self.skill_catalog(false) {
            self.push_user(catalog, Source::SkillCatalog);
        }
    }

    fn hear(&mut self) {
        while let Ok(notice) = self.notices.try_recv() {
            self.pending.push(notice);
        }
    }

    /// While the rest of a report is due, the notices wait: the model would answer them in its place.
    fn deliver(&mut self) {
        if self.cut.awaits_rest() {
            return;
        }
        self.hear();
        // A notice names folders as the commands see them, as the results of tools do.
        for notice in std::mem::take(&mut self.pending) {
            let text = self.shared.tmp.show(&notice);
            self.push_user(text, Source::Notice);
        }
    }

    fn window(&self) -> u64 {
        self.shared.config.model(&self.choice.model).context_window
    }

    /// (headroom tokens, max tokens of the summary) of the compaction policy of the model.
    fn policy(&self) -> (u64, u64) {
        let entry = self.shared.config.model(&self.choice.model);
        entry.compaction.map_or(((entry.context_window / 8).clamp(6144, 65_536), 8192), |c| (c.headroom_tokens, c.summary_max_tokens))
    }

    /// At the threshold, cut long tool results first, then summarize the older messages. `force`
    /// compacts whatever the threshold, after the model server said that the request is too long.
    async fn compact(&mut self, force: bool) -> Result<(), Stop> {
        self.compact_above(force, None).await
    }

    async fn compact_above(&mut self, force: bool, end_above: Option<u64>) -> Result<(), Stop> {
        let entry = self.shared.config.model(&self.choice.model);
        let policy = self.policy();
        let shared = self.shared.clone();
        let endpoint = self.with_session(shared.config.endpoint_for(&self.choice.model));
        let choice = self.choice.clone();
        let model = compact::Model { endpoint: &endpoint, client: &shared.client, choice: &choice, entry: &entry, policy, prompts: &shared.prompts, end_above };
        let spec = model.spec();
        let Some(measure) = compact::due(&self.history, self.sent_len, self.last_prompt, &spec, force) else { return Ok(()) };
        self.replay.interrupt();
        let Some(cut) = compact::prune_or_cut(&mut self.compact_history(), &spec, measure, force) else { return Ok(()) };
        let coming = hooks::Compaction { cwd: &self.cwd, session_id: &self.session.id, summary: None };
        let instructions = self.hooks.before_compact(&coming).await;
        let (system, tools) = (self.system_prompt(), self.request_tools());
        let outcome = compact::replace_with_summary(self.compact_history(), model, cut, system, tools, instructions).await.map_err(Stop::Failed)?;
        self.publish_usage();
        if let compact::Outcome::Summarized(summary) = outcome {
            let facts = self.session_facts(true);
            self.push_user(facts, Source::RuntimeContext);
            if let Some(catalog) = self.skill_catalog(true) {
                self.push_user(catalog, Source::SkillCatalog);
            }
            let made = hooks::Compaction { cwd: &self.cwd, session_id: &self.session.id, summary: Some(&summary) };
            if let Some(message) = self.hooks.after_compact(&made).await {
                self.push_user(message, Source::Notice);
            }
        }
        Ok(())
    }

    fn compact_history(&mut self) -> compact::History<'_> {
        compact::History {
            messages: &mut self.history,
            session: &mut self.session,
            last_prompt: &mut self.last_prompt,
            sent_len: &mut self.sent_len,
            turn: self.turn,
            usage: &mut self.usage,
        }
    }

    /// A history above `end_above_tokens` of the model is compacted after the answer of a turn,
    /// while the server still holds its prompt cache. The answer is given already, so a failure
    /// only warns.
    async fn compact_at_end(&mut self) {
        let above = self.shared.config.model(&self.choice.model).compaction.and_then(|c| c.end_above_tokens);
        self.compact_between_turns(above, "at the end of the turn failed, so the next turn starts from the whole history").await;
    }

    /// When a run goes on with a session, a history above `start_above_tokens` of the model is
    /// compacted before the message of the new turn, so that the summary does not replace the
    /// reasoning of that turn while it runs. The turn can run on the whole history, so a failure
    /// only warns.
    async fn compact_at_start(&mut self) {
        if !std::mem::take(&mut self.goes_on) {
            return;
        }
        let above = self.shared.config.model(&self.choice.model).compaction.and_then(|c| c.start_above_tokens);
        self.compact_between_turns(above, "at the start of the turn failed, so the turn starts from the whole history").await;
    }

    async fn compact_between_turns(&mut self, above: Option<u64>, failure: &str) {
        let Some(above) = above else { return };
        let error = match self.compact_above(false, Some(above)).await {
            Ok(()) => return,
            Err(Stop::Failed(e)) => format!("{e:#}"),
            Err(Stop::Malformed(text)) => text,
        };
        eprintln!("crewhand: the compaction {failure}: {error}");
    }

    fn request_tools(&self) -> Vec<Value> {
        self.tools.iter().map(|t| json!({"type": "function", "function": t})).collect()
    }

    pub(crate) async fn run_turn(&mut self, input: Option<String>) -> Result<Report, Stop> {
        self.turn += 1;
        self.cut.start_turn();
        self.session.turn_start(self.turn);
        self.compact_at_start().await;
        if let Some(text) = input {
            self.push_user(text, Source::User);
        }
        let report = self.steps().await;
        if report.is_ok() {
            self.compact_at_end().await;
        }
        let failed = |message: String, code| Reason::Error { error: Fault { message, code } };
        let reason = match &report {
            Ok(_) => Reason::Completed,
            Err(Stop::Malformed(text)) => failed(text.clone(), Some(Code::MalformedResponse)),
            Err(Stop::Failed(e)) => failed(format!("{e:#}"), e.downcast_ref::<crate::llm::Unserved>().map(|unserved| Code::Unserved(unserved.why))),
        };
        self.session.turn_end(self.turn, reason);
        report
    }

    async fn request(&mut self) -> Result<(Reply, wire::Sent), Stop> {
        let mut overflowed = false;
        loop {
            self.compact(false).await?;
            let shared = self.shared.clone();
            let endpoint = self.with_session(shared.config.endpoint_for(&self.choice.model));
            let model = shared.config.model(&self.choice.model);
            let header = Some((self.choice.clone(), self.tools.len()));
            if header != self.header {
                if self.header.as_ref().is_none_or(|(before, _)| before.model != self.choice.model) {
                    self.replay.new_model();
                }
                self.header = header;
                let config = RequestConfig { provider: endpoint.name.clone(), model: model.id.clone(), reasoning_effort: self.choice.effort.clone(), max_tokens: model.max_tokens };
                self.session.request_header(config, &self.tools, model.context_window);
            }
            let mut messages = vec![Message::System(self.system_prompt())];
            messages.extend(self.history.iter().map(|h| h.message.clone()));
            let tools = self.request_tools();
            let request = wire::Request { endpoint: &endpoint, model: &model, choice: &self.choice, messages: &messages, tools: &tools, max_tokens: None };
            let body = request.body();
            let sent = request.sent(&body);
            drop(messages);
            self.sent_len = self.history.len();
            match llm::complete(&shared.client, &endpoint, &body).await {
                Ok(reply) => {
                    llm::count(&mut self.usage, &reply.usage);
                    self.publish_usage();
                    return Ok((reply, sent));
                }
                // The server says that the request is too long: compact all that can go, once.
                Err(e) if !overflowed && compact::is_overflow(&format!("{e:#}")) => {
                    overflowed = true;
                    eprintln!("crewhand: {e:#}. The history is compacted, and the request goes again.");
                    self.compact(true).await?;
                }
                Err(e) => return Err(Stop::Failed(e)),
            }
        }
    }

    async fn steps(&mut self) -> Result<Report, Stop> {
        // A lead that waited HELPER_WAIT for its helpers hears at once which ones still run.
        let mut skip_gate = false;
        loop {
            if !std::mem::take(&mut skip_gate) {
                self.gate.wait(self.rank, HELPER_WAIT).await;
            }
            self.deliver();
            self.step += 1;
            self.session.step_start(self.turn, self.step);
            let (reply, sent) = self.request().await?;
            self.last_prompt = reply.usage.prompt();
            let replay = self.measure(&reply, sent);
            let (parsed, sent) = self.parse_calls(&reply)?;
            // The session records the answer that the history holds, and a replay reads it back.
            let answer = wire::Answer::of(&reply, &sent);
            let seq = self.session.assistant(self.turn, self.step, &answer, &reply, replay.as_ref());
            self.history.push(Held { seq, message: Message::Assistant(answer) });
            if reply.calls.is_empty() {
                self.session.step_end(self.turn, self.step);
                match self.after_report(&reply).await {
                    Next::Done(report) => return Ok(report),
                    Next::Step => {}
                    Next::StepAtOnce => skip_gate = true,
                }
            } else {
                self.after_calls(&reply, parsed).await;
                self.session.step_end(self.turn, self.step);
            }
        }
    }

    /// An answer without calls ends the turn, unless a message for the model follows it.
    async fn after_report(&mut self, reply: &Reply) -> Next {
        let was_due = self.cut.awaits_rest();
        let report = self.cut.report(&reply.text, reply.cut_at_limit());
        // The request for the rest comes first: after another message, the model would not go on.
        if reply.cut_at_limit()
            && let Some(text) = self.cut.go_on(&report, &self.shared.prompts)
        {
            self.push_user(text, Source::User);
            return Next::Step;
        }
        if was_due {
            self.hear();
        }
        match self.wait_for_helpers().await {
            HelperWait::None if self.pending.is_empty() => {}
            HelperWait::None | HelperWait::Heard => return Next::Step,
            HelperWait::TimedOut => return Next::StepAtOnce,
        }
        // Only now is the answer the end of the turn, so only now do the hooks judge it.
        if let Some(text) = self.after_answer(reply, &report.text, report.cut).await {
            self.push_user(text, Source::User);
            return Next::Step;
        }
        Next::Done(self.finished(report))
    }

    async fn after_calls(&mut self, reply: &Reply, parsed: Parsed) {
        if let Some(text) = self.cut.tool_step(reply.cut_at_limit(), &self.shared.prompts) {
            self.pending.push(text);
        }
        // The hooks see an answer with calls too. None of them sends a message for it.
        let _ = self.after_answer(reply, &reply.text, reply.cut_at_limit()).await;
        self.run_calls(&reply.calls, parsed).await;
        if !self.images.is_empty() {
            self.replay.interrupt();
        }
        for image in std::mem::take(&mut self.images) {
            let seq = self.session.user_message("[an image of read_image]", Source::Image);
            self.history.push(Held { seq, message: image });
        }
    }

    fn parse_calls(&mut self, reply: &Reply) -> Result<(Parsed, Vec<String>), Stop> {
        let parsed: Parsed = reply.calls.iter().map(|c| if c.arguments.trim().is_empty() { Ok(json!({})) } else { serde_json::from_str::<Value>(&c.arguments) }).collect();
        if let Some((call, Err(error))) = reply.calls.iter().zip(&parsed).find(|(_, p)| p.is_err()) {
            self.malformed_row += 1;
            if self.malformed_row > self.shared.config.limits.malformed_in_row {
                // The answer is not kept, and the turn ends with an error.
                return Err(Stop::Malformed(malformed_text(call, error)));
            }
        } else {
            self.malformed_row = 0;
        }
        // A malformed call goes back with empty arguments, because some servers refuse a history
        // with arguments that are not JSON. The record holds the same text, so a continued session
        // sends the same history. A valid call goes back exactly as the model wrote it: the model
        // sees its own calls in its own form, not with sorted keys.
        let sent: Vec<String> = reply
            .calls
            .iter()
            .zip(&parsed)
            .map(|(call, p)| match p {
                Ok(_) if !call.arguments.trim().is_empty() => call.arguments.clone(),
                _ => "{}".to_string(),
            })
            .collect();
        Ok((parsed, sent))
    }

    async fn wait_for_helpers(&mut self) -> HelperWait {
        if self.helper || !self.helpers.iter().any(|h| h.running.load(Ordering::SeqCst)) || !self.pending.is_empty() {
            return HelperWait::None;
        }
        match tokio::time::timeout(HELPER_WAIT, self.notices.recv()).await {
            Ok(Some(notice)) => self.pending.push(notice),
            Ok(None) => {}
            Err(_) => {
                let still: Vec<&str> = self.helpers.iter().filter(|h| h.running.load(Ordering::SeqCst)).map(|h| h.name.as_str()).collect();
                let minutes = (HELPER_WAIT.as_secs() / 60).to_string();
                let text = self.shared.prompts.fill(Text::HelpersStillRun, &[("minutes", &minutes), ("names", &still.join(", "))]);
                self.pending.push(text);
                return HelperWait::TimedOut;
            }
        }
        HelperWait::Heard
    }

    /// Runs the calls of one answer. Calls that only read run at the same time, the others one
    /// after the other, in their order. The results go into the history in the order of the calls.
    async fn run_calls(&mut self, calls: &[Call], parsed: Vec<Result<Value, serde_json::Error>>) {
        let mut planned: Vec<Planned> = calls.iter().zip(parsed).map(|(call, parsed)| self.plan(call, parsed)).collect();
        // A run of calls that read is one group. Each other call is a group of its own.
        for group in planned.chunk_by_mut(|a, b| a.reads() && b.reads()) {
            match group {
                [one] if !one.reads() => {
                    if one.result.is_none() {
                        let tool = one.kind.clone().expect("a prepared call has its kind");
                        one.result = Some(self.run_changing(&tool, &one.args).await);
                    }
                }
                reading => {
                    let this = &*self;
                    let done = futures_util::future::join_all(reading.iter().map(|call| this.run_reading(call.kind.as_ref().expect("a read call has its kind"), &call.args))).await;
                    for (call, result) in reading.iter_mut().zip(done) {
                        call.result = Some(result);
                    }
                }
            }
        }
        for (call, done) in calls.iter().zip(planned) {
            self.record(call, done).await;
        }
    }

    /// Writes the call to the session and prepares it. A call that cannot run has its refusal as its result.
    fn plan(&mut self, call: &Call, parsed: Result<Value, serde_json::Error>) -> Planned {
        self.session.tool_call(self.turn, self.step, &call.id, &call.name, &call.arguments);
        let refused = |args, parsed, text| Planned { args, kind: None, note: None, fixed: false, parsed, result: Some(Output::refused(text)) };
        let args = match parsed {
            Ok(args) => args,
            Err(e) => {
                let shown: String = call.arguments.chars().take(300).collect();
                return refused(json!({}), false, self.shared.prompts.fill(Text::MalformedCall, &[("error", &e.to_string()), ("arguments", &shown)]));
            }
        };
        match self.prepare(&call.name, &args) {
            Err(text) => refused(args, true, text),
            Ok((tool, note, names)) => Planned { fixed: names.is_some(), args: names.unwrap_or(args), kind: Some(tool), note, parsed: true, result: None },
        }
    }

    /// Gives the result of a call to the hooks, the session and the history.
    async fn record(&mut self, call: &Call, mut done: Planned) {
        let mut output = done.result.take().unwrap_or_default();
        let is_error = output.is_error;
        let changed = output.changed.take().or_else(|| done.fixed.then(|| done.args.clone()));
        // The hooks see a refused call too, with ran false: they read the kind of its name.
        let text = if done.parsed { self.after(&call.name, changed.as_ref().unwrap_or(&done.args), output).await } else { output.text };
        let is_read = matches!(done.kind, Some(Tool::Builtin(Builtin::Read)));
        let text = match (is_read && !is_error && self.shared.output.note_repeated_reads()).then(|| compact::repeated_read(&self.history, &text)).flatten() {
            Some(note) => note,
            None => text,
        };
        let seq = self.session.tool_result(self.turn, self.step, &call.id, &text, is_error, changed.as_ref());
        self.history.push(Held { seq, message: Message::Tool { call_id: call.id.clone(), text } });
        // The note of the repeat guard comes as a message after the results of this step.
        if let Some(note) = done.note {
            self.pending.push(note);
        }
    }

    /// The kind of an offered tool, the note of the repeat guard, and the arguments with their
    /// names put right if any was wrong, or the refusal of the call.
    fn prepare(&mut self, name: &str, args: &Value) -> Result<(Tool, Option<String>, Option<Value>), String> {
        // Denied and unknown calls count too: a model that repeats one of them loops as well.
        let note = match self.repeats.observe(name, args, &self.shared.prompts) {
            repeat::Verdict::Refuse(text) => return Err(text),
            repeat::Verdict::RunWithNote(note) => Some(note),
            repeat::Verdict::Run => None,
        };
        let offered = Tool::parse(name).and_then(|tool| self.schema_of(&tool).map(|schema| (tool, schema)));
        let Some((tool, schema)) = offered else {
            return Err(format!("Error: there is no tool \"{name}\". The tools are listed in this request."));
        };
        let names = match tool {
            Tool::Builtin(_) => fix_names(&schema["parameters"], args),
            Tool::Mcp { .. } | Tool::StartHelper(_) | Tool::Custom(_) => None,
        };
        check_call(&tool, schema, names.as_ref().unwrap_or(args)).map_err(|problem| format!("Error: {problem}"))?;
        Ok((tool, note, names))
    }

    /// The schema of a tool that this agent offers.
    fn schema_of(&self, tool: &Tool) -> Option<&Value> {
        self.kinds.iter().zip(&self.tools).find(|(kind, _)| *kind == tool).map(|(_, schema)| schema)
    }

    async fn after(&mut self, name: &str, args: &Value, output: Output) -> String {
        let facts = Facts { last_prompt: self.last_prompt, window: self.window(), elapsed: self.shared.started.elapsed() };
        let tool = Tool::parse(name);
        let call = hooks::Call { name, tool: tool.as_ref(), args, cwd: &self.cwd, session_id: &self.session.id };
        self.hooks.after_tool(&call, output.text, output.is_error, output.ran, &facts).await
    }

    pub(crate) async fn run_start(&mut self) {
        let run = hooks::Run { cwd: &self.cwd, session_id: &self.session.id };
        self.hooks.run_start(&run).await;
    }

    pub(crate) async fn run_end(&mut self, ended: &hooks::Ended<'_>) {
        let run = hooks::Run { cwd: &self.cwd, session_id: &self.session.id };
        self.hooks.run_end(&run, ended).await;
    }

    fn finished(&self, mut report: Report) -> Report {
        if report.cut {
            eprintln!("crewhand: the length limit of the model cut the report of the session {}, so its end is missing.", self.session.id);
        }
        report.text = report.text.trim().to_string();
        report
    }

    /// The message of a hook after an answer. `text` is the report that the turn would end with.
    async fn after_answer(&mut self, reply: &Reply, text: &str, cut: bool) -> Option<String> {
        let answer = Answer { text, cut_at_limit: cut, has_calls: !reply.calls.is_empty(), cwd: &self.cwd, session_id: &self.session.id };
        self.hooks.after_answer(&answer).await
    }
}

#[cfg(test)]
mod tests;
