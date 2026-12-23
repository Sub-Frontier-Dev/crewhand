//! The command line of crewhand. `crewhand run` starts a worker from the native config, and `crewhand help` and
//! `crewhand --version` say what they say. Any other command line is a usage error.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::config::{Config, Permission};
use crate::tools::tmp::TmpView;
use crate::worker::{self, Outcome, Progress, Setup, Start, Status};

/// The turn completed.
pub const COMPLETED: i32 = 0;
/// The model server refused the request itself or the harness failed, or the worker could not start.
pub const FAILED: i32 = 1;
/// The command line or the config is wrong.
pub const USAGE: i32 = 2;
/// The model wrote tool calls that are not JSON too often in a row. A resume can go on.
pub const MALFORMED: i32 = 3;
/// The model server gave no answer in all tries. A resume can go on when it serves again.
pub const NO_SERVICE: i32 = 4;
/// The model server refused the request for reasons of the account: 401, 402 or 403. A resume
/// can go on after a change of the key, the credit or the plan.
pub const REFUSED: i32 = 5;
/// The turn reached its time limit, as `timeout` gives it. A resume can go on.
pub const TIMED_OUT: i32 = 124;

const HELP: &str = "crewhand: a small headless worker harness for LLM agents

Usage:
  crewhand run [options]        Run one turn of a worker. The task comes from standard input.
  crewhand help                 Show this text.
  crewhand --version            Show the version.

Options of crewhand run:
  -c, --config FILE        A config file in YAML or JSON. Several files merge in their order.
                           Its relative paths start in the folder where crewhand run starts,
                           but skills.project is relative to the project, and own_places
                           must be full paths.
      --model ID           The model of the agent, in place of agent.model.
      --effort LEVEL       The thinking level of the agent, in place of agent.effort.
      --cwd DIR            The work folder. Default: the current folder.
      --read-only          Commands and file tools cannot change files.
      --resume ID          Continue the session ID. The input is the next message.
      --task FILE          Read the task from FILE, not from standard input.
      --output text|json   text: the report on standard output (default).
                           json: one JSON object with status, report, error, session_id, usage
                           and server.

Exit status: 0 completed, 1 failed, 2 wrong command line or config, 3 malformed tool calls,
4 no answer of the model server in all tries, 5 a refusal of the model server for reasons of the
account (401, 402, 403), 124 the time limit of the turn (limits.turn_timeout_secs), 130 and 143 a stop by SIGINT or
SIGTERM. With --output json, a turn that ran, did not start or stopped prints one outcome.
";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Output {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Default, PartialEq)]
struct RunArgs {
    configs: Vec<PathBuf>,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<PathBuf>,
    read_only: bool,
    resume: Option<String>,
    task: Option<PathBuf>,
    output: Output,
}

fn parse_run(args: &[String]) -> Result<RunArgs> {
    let mut out = RunArgs::default();
    let mut at = 0;
    while let Some(flag) = args.get(at) {
        let flag = flag.as_str();
        let mut value = || -> Result<String> {
            at += 1;
            args.get(at).cloned().with_context(|| format!("{flag} needs a value"))
        };
        match flag {
            "-c" | "--config" => out.configs.push(value()?.into()),
            "--model" => out.model = Some(value()?),
            "--effort" => out.effort = Some(value()?),
            "--cwd" => out.cwd = Some(value()?.into()),
            "--read-only" => out.read_only = true,
            "--resume" => out.resume = Some(value()?),
            "--task" => out.task = Some(value()?.into()),
            "--output" => {
                out.output = match value()?.as_str() {
                    "text" => Output::Text,
                    "json" => Output::Json,
                    other => bail!("unknown output {other}: use text or json"),
                }
            }
            "-" => {}
            other => bail!("unknown option {other} of crewhand run. crewhand help lists the options"),
        }
        at += 1;
    }
    Ok(out)
}

fn config(args: &RunArgs) -> Result<Config> {
    let mut config = Config::read(&args.configs)?;
    if let Some(model) = &args.model {
        config.agent.model = model.clone();
    }
    if let Some(effort) = &args.effort {
        config.agent.effort = Some(effort.clone());
    }
    if args.read_only {
        config.permission = Permission::ReadOnly;
    }
    config.check()?;
    Ok(config)
}

fn task(args: &RunArgs) -> Result<String> {
    let text = match &args.task {
        Some(file) => std::fs::read_to_string(file).with_context(|| format!("cannot read the task {}", file.display()))?,
        None => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).context("cannot read the task from standard input")?;
            text
        }
    };
    if text.trim().is_empty() {
        bail!("the task is empty: give it on standard input or with --task FILE");
    }
    Ok(text)
}

fn setup(config: Config, cwd: PathBuf, progress: Arc<Progress>) -> Result<Setup> {
    let runner = config.sandbox.runner.resolve()?;
    let sandboxed = runner.as_ref().is_some_and(|r| !r.is_empty());
    let tmp = TmpView::from_config(&config.sandbox, sandboxed, &cwd);
    Ok(Setup { sessions: config.sessions.folder(), writable: config.permission == Permission::WorkspaceWrite, config, cwd, runner, tmp, extensions: Vec::new(), progress })
}

async fn run(args: &RunArgs, mut config: Config, input: String, progress: Arc<Progress>) -> i32 {
    let cwd = match args.cwd.clone().map_or_else(std::env::current_dir, Ok).and_then(|d| d.canonicalize()) {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("crewhand: cannot use the work folder: {e}");
            return USAGE;
        }
    };
    match std::env::current_dir() {
        Ok(start) => config.resolve_paths(&start),
        Err(e) => {
            eprintln!("crewhand: cannot read the current folder: {e}");
            return USAGE;
        }
    }
    // Hooks, MCP servers and commands start in the work folder.
    if let Err(e) = std::env::set_current_dir(&cwd) {
        eprintln!("crewhand: cannot enter the work folder {}: {e}", cwd.display());
        return USAGE;
    }
    let start = match args.resume.clone() {
        Some(session_id) => Start::Resume { session_id, input },
        None => Start::New(input),
    };
    let outcome = match setup(config, cwd, progress) {
        Ok(setup) => worker::run(setup, start).await,
        Err(e) => Err(e),
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("crewhand: {e:#}");
            if args.output == Output::Json {
                print_json(&Outcome::not_started(&e));
            }
            return FAILED;
        }
    };
    let status = match outcome.status {
        Status::Completed => COMPLETED,
        Status::Malformed => MALFORMED,
        Status::Failed => FAILED,
        Status::NoService => NO_SERVICE,
        Status::Refused => REFUSED,
        Status::TimedOut => TIMED_OUT,
        Status::Stopped => worker::TERMINATED,
    };
    match args.output {
        Output::Json => print_json(&outcome),
        Output::Text if outcome.status == Status::Completed => println!("{}", outcome.report),
        Output::Text => eprintln!("crewhand: {}. The session {} stays.", outcome.error.as_deref().unwrap_or_default(), outcome.session_text()),
    }
    status
}

fn print_json(outcome: &Outcome) {
    // The outcome holds only strings and numbers, so it always serializes.
    println!("{}", serde_json::to_string(outcome).expect("an outcome is plain JSON"));
}

/// Runs the command line and gives the exit status.
pub fn main(raw: &[String]) -> i32 {
    match raw.first().map(String::as_str) {
        Some("run") => {}
        Some("help" | "--help" | "-h") => {
            print!("{HELP}");
            return COMPLETED;
        }
        Some("--version" | "-V") if raw.len() == 1 => {
            println!("crewhand {}", env!("CARGO_PKG_VERSION"));
            return COMPLETED;
        }
        _ => {
            eprintln!("crewhand: unknown command line. Run crewhand help.");
            return USAGE;
        }
    }
    let prepared = parse_run(raw.get(1..).unwrap_or_default()).and_then(|args| {
        let config = config(&args)?;
        Ok((args, config))
    });
    let (args, config) = match prepared {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("crewhand: {e:#}");
            return USAGE;
        }
    };
    let input = match task(&args) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("crewhand: {e:#}");
            return USAGE;
        }
    };
    let progress: Arc<Progress> = Arc::default();
    let ending = worker::drive(run(&args, config, input, progress.clone()));
    // A signal drops the turn, and with it its outcome: the outcome of a stop takes its place.
    if let worker::Ending::Signal(_) = ending
        && args.output == Output::Json
    {
        print_json(&Outcome::stopped(&progress));
    }
    ending.status()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Vec<String> {
        text.split(' ').map(String::from).collect()
    }

    #[test]
    fn the_options_of_run() {
        let parsed = parse_run(&line("-c a.yml --config b.json --model m --effort low --cwd /w --read-only --resume s-1 --task t.md --output json")).unwrap();
        let want = RunArgs {
            configs: vec!["a.yml".into(), "b.json".into()],
            model: Some("m".into()),
            effort: Some("low".into()),
            cwd: Some("/w".into()),
            read_only: true,
            resume: Some("s-1".into()),
            task: Some("t.md".into()),
            output: Output::Json,
        };
        assert_eq!(parsed, want);
        assert!(parse_run(&line("--output yaml")).is_err());
        assert!(parse_run(&line("--model")).unwrap_err().to_string().contains("needs a value"));
        assert!(parse_run(&line("--patch x")).is_err(), "an option of the other command line");
    }

    #[test]
    fn options_change_the_config_before_the_check() {
        let dir = std::env::temp_dir().join(format!("crewhand-cli-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("c.yml"), "endpoint: {base_url: 'http://x/v1'}\n").unwrap();
        let mut args = parse_run(&line(&format!("-c {}", dir.join("c.yml").display()))).unwrap();
        assert!(config(&args).unwrap_err().to_string().contains("agent.model"));
        args.model = Some("m".into());
        args.read_only = true;
        let c = config(&args).unwrap();
        assert_eq!((c.agent.model.as_str(), c.permission), ("m", Permission::ReadOnly));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
