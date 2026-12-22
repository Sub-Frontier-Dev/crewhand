//! The start of one worker: from a resolved setup and a task or a session to continue, to one
//! turn of the main agent and its outcome.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::agent::{Agent, Profile, Shared, Stop};
use crate::config::{Config, ResolvedRunner};
use crate::hooks::{Extension, FromConfig};
use crate::llm::{Totals, Unserved, Why};
use crate::session::Session;
use crate::tools::{self, tmp::TmpView};

/// Everything a worker needs, resolved.
pub struct Setup {
    pub config: Config,
    pub cwd: PathBuf,
    pub sessions: PathBuf,
    /// The commands and the file tools may write in the work folder.
    pub writable: bool,
    pub runner: ResolvedRunner,
    pub tmp: TmpView,
    /// Extensions besides those of the config. Their hooks run first.
    pub extensions: Vec<Arc<dyn Extension>>,
    /// What the caller can read of the worker while it runs, also after a stop by a signal.
    pub progress: Arc<Progress>,
}

/// The session and the tokens of a running worker, which its caller can read at any time.
#[derive(Debug, Default)]
pub struct Progress {
    session: OnceLock<String>,
    usage: Mutex<Totals>,
}

impl Progress {
    /// Names the session of the worker. The first name stays.
    pub fn set_session(&self, id: &str) {
        // A second name would only repeat the first: the worker has one session.
        let _ = self.session.set(id.to_string());
    }

    pub fn session(&self) -> Option<String> {
        self.session.get().cloned()
    }

    pub fn set_usage(&self, usage: &Totals) {
        *crate::lock(&self.usage) = usage.clone();
    }

    pub fn usage(&self) -> Totals {
        crate::lock(&self.usage).clone()
    }
}

pub enum Start {
    New(String),
    /// The next turn of a session, with this message.
    Resume {
        session_id: String,
        input: String,
    },
}

/// How the turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    /// The model wrote tool calls that are not JSON too often in a row. The session can go on.
    Malformed,
    Failed,
    /// The model server gave no answer in all tries. The session can go on when the server serves again.
    NoService,
    /// The model server refused the request for reasons of the account: the key, the credit or the
    /// plan. The session can go on after a person changed the account.
    Refused,
    /// The turn reached `limits.turn_timeout_secs`. The session can go on.
    TimedOut,
    /// A signal stopped the worker. The session can go on.
    Stopped,
}

/// The outcome of one turn.
#[derive(Debug, Serialize)]
pub struct Outcome {
    pub status: Status,
    /// The final answer of the model, empty unless the turn completed.
    pub report: String,
    pub error: Option<String>,
    /// The session of the turn. None if the worker could not start one.
    pub session_id: Option<String>,
    pub usage: Totals,
    /// What the model server said, for the statuses `no_service` and `refused`.
    pub server: Option<Unserved>,
}

impl Outcome {
    /// The outcome of a worker that could not start its turn.
    pub fn not_started(error: &anyhow::Error) -> Outcome {
        Outcome { status: Status::Failed, report: String::new(), error: Some(format!("{error:#}")), session_id: None, usage: Totals::default(), server: None }
    }

    /// The outcome of a worker that a signal stopped, with its session and tokens so far.
    pub fn stopped(progress: &Progress) -> Outcome {
        let error = Some("stopped by a signal".to_string());
        Outcome { status: Status::Stopped, report: String::new(), error, session_id: progress.session(), usage: progress.usage(), server: None }
    }

    pub fn session_text(&self) -> &str {
        self.session_id.as_deref().unwrap_or("(none)")
    }
}

pub(crate) enum Begin {
    New(String),
    Resume((Session, crate::session::Replay), String),
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git").args(["rev-parse", "--show-toplevel"]).current_dir(cwd).stderr(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Runs one turn of the main agent. An error means that the worker could not start, for example
/// because the session to continue does not exist.
pub async fn run(setup: Setup, start: Start) -> Result<Outcome> {
    let Setup { config, cwd, sessions, writable, runner, tmp, mut extensions, progress } = setup;
    // A session to continue is opened before the MCP servers start, which can take long: a wrong
    // id fails at once, and a stop during their start names the session.
    let begin = match start {
        Start::Resume { session_id, input } => {
            let opened = Session::open(&sessions, &session_id)?;
            progress.set_session(&session_id);
            Begin::Resume(opened, input)
        }
        Start::New(task) => Begin::New(task),
    };
    std::fs::create_dir_all(&sessions).with_context(|| format!("cannot make the sessions folder {}", sessions.display()))?;
    let mcp = tools::mcp::connect_all(&config.mcp).await;
    extensions.push(Arc::new(FromConfig::new(&config)));
    let prompts = crate::prompts::Prompts::new(&config.prompts);
    let output = Arc::new(tools::output::Store::new(&config.tool_output, &tmp, prompts.clone()));
    let view = Arc::new(tools::fs::View::of(&config.sandbox));
    let shared = Arc::new(Shared {
        gate: Arc::new(crate::agent::gate::Gate::new(config.endpoint.parallel)),
        runner,
        client: reqwest::Client::builder().no_proxy().build()?,
        git_root: git_root(&cwd),
        config,
        mcp,
        cwd: cwd.clone(),
        sessions: sessions.clone(),
        writable,
        started: std::time::Instant::now(),
        tmp,
        view,
        output,
        extensions,
        prompts,
    });
    let (mut agent, input) = agent_for(&shared, begin, &sessions, &cwd)?;
    progress.set_session(&agent.session.id);
    agent.report_to(progress.clone());
    Ok(timed_turn(&mut agent, shared.config.limits.turn_timeout_secs, input).await)
}

pub(crate) fn agent_for(shared: &Arc<Shared>, begin: Begin, sessions: &Path, cwd: &Path) -> Result<(Agent, Option<String>)> {
    Ok(match begin {
        Begin::Resume((session, replay), input) => {
            let mut agent = Agent::new(shared.clone(), Profile::main(&shared.config), session, replay.history);
            agent.set_last_prompt(replay.last_prompt);
            if let Some(folder) = &replay.cwd {
                agent.set_cwd(folder);
            }
            agent.restore_helpers(&replay.helpers);
            (agent, Some(input))
        }
        Begin::New(task) => {
            let mut agent = Agent::new(shared.clone(), Profile::main(&shared.config), Session::create(sessions, cwd, false)?, Vec::new());
            agent.open(task);
            (agent, None)
        }
    })
}

/// The turn between the hooks of the start and the end of the run. Their time limits are their own,
/// outside that of the turn.
async fn timed_turn(agent: &mut Agent, limit: Option<u64>, input: Option<String>) -> Outcome {
    agent.run_start().await;
    let outcome = turn_outcome(agent, limit, input).await;
    agent.run_end(&crate::hooks::Ended { status: outcome.status, text: &outcome.report, error: outcome.error.as_deref() }).await;
    outcome
}

async fn turn_outcome(agent: &mut Agent, limit: Option<u64>, input: Option<String>) -> Outcome {
    let result = match limit {
        Some(secs) => tokio::time::timeout(Duration::from_secs(secs), agent.run_turn(input)).await.ok(),
        None => Some(agent.run_turn(input).await),
    };
    let session_id = Some(agent.session.id.clone());
    let usage = agent.usage.clone();
    let Some(result) = result else {
        let error = format!("the turn reached its time limit of {} s", limit.unwrap_or_default());
        return Outcome { status: Status::TimedOut, report: String::new(), error: Some(error), session_id, usage, server: None };
    };
    match result {
        Ok(report) => Outcome { status: Status::Completed, report, error: None, session_id, usage, server: None },
        Err(Stop::Malformed(why)) => Outcome { status: Status::Malformed, report: String::new(), error: Some(why), session_id, usage, server: None },
        Err(Stop::Failed(e)) => {
            let server = e.downcast_ref::<Unserved>().cloned();
            let status = match server.as_ref().map(|s| s.why) {
                Some(Why::NoService) => Status::NoService,
                Some(Why::Refused) => Status::Refused,
                None => Status::Failed,
            };
            Outcome { status, report: String::new(), error: Some(format!("{e:#}")), session_id, usage, server }
        }
    }
}

pub const INTERRUPTED: i32 = 130;
pub const TERMINATED: i32 = 143;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    Done(i32),
    Signal(i32),
}

impl Ending {
    pub fn status(self) -> i32 {
        match self {
            Ending::Done(status) | Ending::Signal(status) => status,
        }
    }
}

/// Runs the work of a front door on a runtime of one thread, stops it at SIGTERM or SIGINT, and
/// stops every child process group before it says how the work ended.
pub fn drive(work: impl Future<Output = i32>) -> Ending {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("crewhand: cannot start the runtime: {e}");
            return Ending::Done(1);
        }
    };
    let status = runtime.block_on(async move {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(term) => term,
            Err(e) => {
                eprintln!("crewhand: cannot handle signals: {e}");
                return Ending::Done(1);
            }
        };
        tokio::select! {
            done = work => Ending::Done(done),
            _ = term.recv() => {
                eprintln!("crewhand: stopped by a signal. The session stays.");
                Ending::Signal(TERMINATED)
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("crewhand: stopped by a signal. The session stays.");
                Ending::Signal(INTERRUPTED)
            }
        }
    });
    // A blocking file tool may still run: the drop of the runtime must not wait for it.
    runtime.shutdown_background();
    // The binary exits right after this, and exit runs no destructor, so the groups of the hooks,
    // the MCP servers, the helpers and the background jobs are stopped here, and the private
    // folders of long outputs go. bwrap also has --die-with-parent.
    crate::process::stop_all();
    crate::tools::output::remove_private_folders();
    status
}
