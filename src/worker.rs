//! The start of one worker: from a resolved setup and a task or a session to continue, to one
//! turn of the main agent and its outcome.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};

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
    replay: Mutex<Option<ReplaySummary>>,
}

impl Progress {
    /// Names the session of the worker. The first name stays.
    pub fn set_session(&self, id: &str) {
        #[expect(clippy::let_underscore_must_use, reason = "a second name would only repeat the first: the worker has one session")]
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

    /// Keeps the verdicts on the replay of reasoning of the main agent so far.
    pub fn set_reasoning_replay(&self, replay: Option<ReplaySummary>) {
        *crate::lock(&self.replay) = replay;
    }

    /// The verdicts on the replay of reasoning of the main agent so far.
    pub fn reasoning_replay(&self) -> Option<ReplaySummary> {
        crate::lock(&self.replay).clone()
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

pub use crewhand_protocol::run::{Exit, Outcome, ReplaySummary, Status};

/// The outcome of a worker that could not start its turn.
pub fn not_started(error: &anyhow::Error) -> Outcome {
    Outcome {
        status: Status::Failed,
        report: String::new(),
        report_cut: false,
        error: Some(format!("{error:#}")),
        session_id: None,
        usage: Totals::default(),
        server: None,
        reasoning_replay: None,
    }
}

/// The outcome of a worker that a signal stopped, with its session and tokens so far.
pub fn stopped(progress: &Progress) -> Outcome {
    let error = Some("stopped by a signal".to_string());
    Outcome {
        status: Status::Stopped,
        report: String::new(),
        report_cut: false,
        error,
        session_id: progress.session(),
        usage: progress.usage(),
        server: None,
        reasoning_replay: progress.reasoning_replay(),
    }
}

pub(crate) enum Begin {
    New(String),
    Resume(Box<(Session, crate::session::Replay)>, String),
}

/// The top folder of the repository of `cwd`. A repository can name any folder as its top, so
/// only a folder that holds `cwd` counts.
fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = crate::process::git(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(String::from_utf8_lossy(&out).trim());
    cwd.canonicalize().ok()?.starts_with(root.canonicalize().ok()?).then_some(root)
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
            Begin::Resume(Box::new(opened), input)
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
        gates: crate::agent::gate::Gates::of(&config),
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
        Begin::Resume(opened, input) => {
            let (session, replay) = *opened;
            let mut agent = Agent::new(shared.clone(), Profile::main(&shared.config), session, replay.history);
            agent.set_last_prompt(replay.last_prompt, replay.sent_len);
            agent.goes_on();
            agent.resume_rest(replay.rest);
            agent.resume_replay(replay.reasoning_replay.as_ref(), replay.turns_to_not_counted);
            if let Some(folder) = &replay.cwd {
                agent.set_cwd(folder);
            }
            agent.restore_helpers(&replay.helpers);
            (agent, Some(input))
        }
        Begin::New(task) => {
            let mut agent = Agent::new(shared.clone(), Profile::main(&shared.config), Session::create_labeled(sessions, cwd, &shared.config.sessions.labels)?, Vec::new());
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
    agent.run_end(&crate::hooks::Ended { status: outcome.status, text: &outcome.report, cut_at_limit: outcome.report_cut, error: outcome.error.as_deref() }).await;
    outcome
}

async fn turn_outcome(agent: &mut Agent, limit: Option<u64>, input: Option<String>) -> Outcome {
    let result = match limit {
        Some(secs) => tokio::time::timeout(Duration::from_secs(secs), agent.run_turn(input)).await.ok(),
        None => Some(agent.run_turn(input).await),
    };
    let ended = |status, error| Outcome {
        status,
        report: String::new(),
        report_cut: false,
        error,
        session_id: Some(agent.session.id.clone()),
        usage: agent.usage.clone(),
        server: None,
        reasoning_replay: agent.reasoning_replay(),
    };
    match result {
        None => ended(Status::TimedOut, Some(format!("the turn reached its time limit of {} s", limit.unwrap_or_default()))),
        Some(Ok(report)) => Outcome { report: report.text, report_cut: report.cut, ..ended(Status::Completed, None) },
        Some(Err(Stop::Malformed(why))) => ended(Status::Malformed, Some(why)),
        Some(Err(Stop::Failed(e))) => {
            let unserved = e.downcast_ref::<Unserved>();
            let status = match unserved.map(|s| s.why) {
                Some(Why::NoService) => Status::NoService,
                Some(Why::Refused) => Status::Refused,
                None => Status::Failed,
            };
            Outcome { server: unserved.map(Unserved::server), ..ended(status, Some(format!("{e:#}"))) }
        }
    }
}

pub const INTERRUPTED: i32 = Exit::Interrupted.code();
pub const TERMINATED: i32 = Exit::Terminated.code();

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
            return Ending::Done(Exit::Failed.code());
        }
    };
    let status = runtime.block_on(async move {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(term) => term,
            Err(e) => {
                eprintln!("crewhand: cannot handle signals: {e}");
                return Ending::Done(Exit::Failed.code());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_top_folder_of_a_repository_counts_only_if_it_holds_the_work_folder() {
        let dir = crate::testing::Folder::new();
        let git = |folder: &Path, args: &[&str]| {
            let mut command = std::process::Command::new("git");
            command.args(args).current_dir(folder).stdout(std::process::Stdio::null()).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
            assert!(command.status().unwrap().success(), "{args:?}");
        };
        let (repository, below, other) = (dir.join("repository"), dir.join("repository/a/b"), dir.join("other"));
        for folder in [&below, &other] {
            std::fs::create_dir_all(folder).unwrap();
        }
        assert_eq!(git_root(&other), None, "no repository");
        git(&repository, &["init", "-q"]);
        assert_eq!(git_root(&repository), Some(repository.clone()));
        assert_eq!(git_root(&below), Some(repository.clone()), "a folder of the repository");
        // A repository can name any folder as its top, also one that the sandbox hides.
        git(&repository, &["config", "core.worktree", &other.display().to_string()]);
        assert_eq!(git_root(&repository), None, "a top folder that does not hold the work folder");
    }
}
