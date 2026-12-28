//! The `bash` tool and the background jobs: `job_output`, `job_kill`, `job_list`.
//!
//! Each command runs as `bash -c` inside the sandbox runner, in its own process group. A command
//! that passes its timeout keeps running as a background job, and the agent gets a notice when
//! it ends.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use super::output::{Kept, Store};

/// The most output of one command that the memory holds: its tail. A longer output goes whole into
/// a file of the store once it passes `tool_output.inline_bytes`, which is never more than this.
const KEEP: usize = crate::config::MOST_INLINE_BYTES;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = crate::config::MOST_COMMAND_WAIT_MS;

struct Tail {
    strip: super::ansi::Strip,
    bytes: Vec<u8>,
    total: usize,
    store: Arc<Store>,
    /// The file of a long output, or why there is none.
    file: Option<Result<(std::fs::File, PathBuf), String>>,
    written: usize,
}

impl Tail {
    fn new(store: Arc<Store>) -> Tail {
        Tail { strip: super::ansi::Strip::default(), bytes: Vec::new(), total: 0, store, file: None, written: 0 }
    }

    fn push(&mut self, data: &[u8]) {
        let data = &self.strip.filter(data);
        self.total += data.len();
        self.bytes.extend_from_slice(data);
        if self.file.is_none() && self.store.needs_file(self.total) {
            // The memory drops nothing below twice KEEP, so it still holds all output.
            self.file = Some(self.store.create().map_err(|e| format!("{e:#}")));
            let all = std::mem::take(&mut self.bytes);
            self.write(&all);
            self.bytes = all;
        } else if self.file.is_some() {
            self.write(data);
        }
        if self.bytes.len() > KEEP * 2 {
            let cut = self.bytes.len() - KEEP;
            self.bytes.drain(..cut);
        }
    }
    fn write(&mut self, data: &[u8]) {
        let room = self.store.file_bytes().saturating_sub(self.written).min(data.len());
        if let Some(Ok((file, path))) = &mut self.file
            && room > 0
        {
            match file.write_all(data.get(..room).unwrap_or(data)) {
                Ok(()) => self.written += room,
                Err(e) => self.file = Some(Err(format!("cannot write {}: {e}", path.display()))),
            }
        }
    }

    fn path(&self) -> Option<&Path> {
        match &self.file {
            Some(Ok((_, path))) => Some(path),
            _ => None,
        }
    }

    fn shown(&self) -> String {
        if !self.store.needs_file(self.total) {
            return self.since(0).0;
        }
        match &self.file {
            Some(Ok((file, path))) => {
                let mut bytes = written_part(file, self.written);
                let left_out = self.total - self.written;
                // The rest after the file, as far as the memory holds it. Where bytes are missing
                // between them, a line break keeps the lines on both sides apart.
                let (rest, gap) = self.since_bytes(self.written);
                if gap {
                    bytes.push(b'\n');
                }
                bytes.extend_from_slice(rest);
                let text = String::from_utf8_lossy(&bytes);
                self.store.shown(&text, self.total, &Kept::File { path: path.clone(), left_out }, !gap)
            }
            Some(Err(why)) => self.shown_lost(why.clone()),
            None => self.shown_lost("no file was made".into()),
        }
    }

    fn shown_lost(&self, why: String) -> String {
        let (text, cut) = self.since(0);
        self.store.shown(&text, self.total, &Kept::Lost(why), !cut)
    }

    fn so_far(&self, from: usize) -> String {
        let (text, _) = self.since(from);
        let text = tail_chars(&text, self.store.inline_bytes());
        match self.path() {
            Some(path) => format!("{text}\n[the whole output so far is kept in {}]", path.display()),
            None => text,
        }
    }

    /// The text after byte `from` of all output, at most KEEP bytes of it, and whether bytes
    /// after `from` are missing at its start.
    fn since(&self, from: usize) -> (String, bool) {
        let (bytes, cut) = self.since_bytes(from);
        (String::from_utf8_lossy(bytes).into_owned(), cut)
    }

    fn since_bytes(&self, from: usize) -> (&[u8], bool) {
        let kept_start = self.total - self.bytes.len();
        let start = from.max(kept_start).max(self.total.saturating_sub(KEEP));
        (self.bytes.get(start - kept_start..).unwrap_or_default(), start > from)
    }
}

pub struct Job {
    pub id: String,
    pub label: String,
    pgid: i32,
    out: Arc<StdMutex<Tail>>,
    ended: watch::Receiver<Option<Ended>>,
    /// The bytes of output so far, so that a wait for a line wakes at each new output.
    grown: watch::Receiver<usize>,
    background: AtomicBool,
    read: AtomicUsize,
}

impl Job {
    fn status(&self) -> Option<Ended> {
        self.ended.borrow().clone()
    }
    async fn wait(&self, limit: Duration) -> Option<Ended> {
        let mut ended = self.ended.clone();
        #[expect(clippy::let_underscore_must_use, reason = "the status below says if the command ended or the time is over")]
        let _ = tokio::time::timeout(limit, ended.wait_for(Option::is_some)).await;
        self.status()
    }
    pub fn kill(&self) {
        let group = self.pgid;
        crate::process::signal(group, libc::SIGTERM);
        tokio::spawn(async move {
            tokio::time::sleep(crate::process::GRACE).await;
            crate::process::signal(group, libc::SIGKILL);
        });
    }
}

pub struct Jobs {
    jobs: StdMutex<HashMap<String, Arc<Job>>>,
    notices: mpsc::UnboundedSender<String>,
    store: Arc<Store>,
    /// Variables that no command gets: the keys of the worker itself.
    secrets: Vec<String>,
}

/// How a command ended. Its text ends a result, in the form that the system prompt names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ended {
    Code(i32),
    Signal(i32),
    /// The command ended with no code and no signal.
    Killed,
    Error(String),
}

impl Ended {
    fn of(status: std::process::ExitStatus) -> Ended {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(code), _) => Ended::Code(code),
            (None, Some(signal)) => Ended::Signal(signal),
            (None, None) => Ended::Killed,
        }
    }

    fn success(&self) -> bool {
        *self == Ended::Code(0)
    }
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ended::Code(code) => write!(f, "exit code: {code}"),
            Ended::Signal(signal) => write!(f, "signal: {signal}"),
            Ended::Killed => write!(f, "killed before exit"),
            Ended::Error(e) => write!(f, "error: {e}"),
        }
    }
}

impl Jobs {
    pub fn new(notices: mpsc::UnboundedSender<String>, store: Arc<Store>, secrets: Vec<String>) -> Jobs {
        Jobs { jobs: StdMutex::new(HashMap::new()), notices, store, secrets }
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        crate::lock(&self.jobs).values().cloned().collect()
    }

    fn start(&self, argv: &[String], workdir: &Path, label: &str) -> Result<Arc<Job>> {
        let (reader, writer) = std::io::pipe().context("cannot make a pipe")?;
        let error_writer = writer.try_clone()?;
        let Some((program, arguments)) = argv.split_first() else { bail!("there is no program to start") };
        let mut command = tokio::process::Command::new(program);
        command.args(arguments).current_dir(workdir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::from(writer)).stderr(std::process::Stdio::from(error_writer));
        for name in &self.secrets {
            command.env_remove(name);
        }
        own_session(&mut command);
        let mut child = command.spawn().with_context(|| format!("cannot start {program}"))?;
        drop(command);
        // Without a pid, job_kill would signal group 0, the group of the harness itself.
        let Some(pid) = child.id() else { bail!("{program} started without a process id") };
        let pgid = pid as i32;
        crate::process::register(pgid);
        let out = Arc::new(StdMutex::new(Tail::new(self.store.clone())));
        let (eof_tx, eof_rx) = tokio::sync::oneshot::channel::<()>();
        let (grown_tx, grown) = watch::channel(0);
        read_output(reader, out.clone(), grown_tx, eof_tx)?;
        let (tx, rx) = watch::channel(None);
        let id = format!("bash-{}", uuid::Uuid::new_v4().simple().to_string().chars().take(16).collect::<String>());
        let job =
            Arc::new(Job { id: id.clone(), label: label.chars().take(120).collect(), pgid, out, ended: rx, grown, background: AtomicBool::new(false), read: AtomicUsize::new(0) });
        let notices = self.notices.clone();
        let watched = job.clone();
        tokio::spawn(async move {
            let status = child.wait().await.map_or_else(|e| Ended::Error(e.to_string()), Ended::of);
            crate::process::unregister(pgid);
            #[expect(clippy::let_underscore_must_use, reason = "a process that the command started in the background can keep the pipe open")]
            let _ = tokio::time::timeout(Duration::from_millis(300), eof_rx).await;
            #[expect(clippy::let_underscore_must_use, reason = "a job that nobody watches any more needs no status")]
            let _ = tx.send(Some(status.clone()));
            if watched.background.load(Ordering::SeqCst) {
                let (text, path) = {
                    let out = crate::lock(&watched.out);
                    (out.since(watched.read.load(Ordering::SeqCst)).0, out.path().map(|p| format!("\n[the whole output is kept in {}]", p.display())))
                };
                let more = if text.trim().is_empty() { "No new output.".to_string() } else { format!("New output (tail):\n{}", tail_chars(&text, 4000)) };
                let more = more + &path.unwrap_or_default();
                #[expect(clippy::let_underscore_must_use, reason = "an agent that has ended reads no notice")]
                let _ = notices.send(format!("background job {} (bash: {}) finished [status: completed, {status}]. {more}", watched.id, watched.label));
            }
        });
        crate::lock(&self.jobs).insert(id, job.clone());
        Ok(job)
    }
}

/// Starts the command in a session of its own. It is then the leader of a new process group, which
/// `Job::kill` signals, and it has no terminal. With the terminal of the caller, a command could
/// type into the shell that started crewhand, also from inside bwrap.
fn own_session(command: &mut tokio::process::Command) {
    // SAFETY: between fork and exec only async-signal-safe calls are allowed. setsid is one, and the
    // closure allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
}

/// Reads the output of a command into `out` until the pipe closes. The read blocks, so it runs on a
/// thread of its own and not on the single thread of the runtime.
fn read_output(mut reader: std::io::PipeReader, out: Arc<StdMutex<Tail>>, grown: watch::Sender<usize>, eof: tokio::sync::oneshot::Sender<()>) -> Result<()> {
    std::thread::Builder::new().stack_size(64 * 1024).spawn(move || {
        let mut buffer = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let total = {
                let mut out = crate::lock(&out);
                out.push(buffer.get(..n).unwrap_or(&buffer));
                out.total
            };
            grown.send_replace(total);
        }
        #[expect(clippy::let_underscore_must_use, reason = "the reader of the end is gone when the command was stopped")]
        let _ = eof.send(());
    })?;
    Ok(())
}

/// The first `most` bytes of an open file of a kept output: what its tail wrote to it. The file is
/// not opened again by its path, because a command can put a link in its place.
fn written_part(file: &std::fs::File, most: usize) -> Vec<u8> {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0; most];
    let mut at = 0;
    while let Some(rest) = bytes.get_mut(at..).filter(|rest| !rest.is_empty()) {
        match file.read_at(rest, at as u64) {
            // A file that a command made shorter, or that cannot be read, gives what came so far.
            Ok(0) | Err(_) => break,
            Ok(read) => at += read,
        }
    }
    bytes.truncate(at);
    bytes
}

fn tail_chars(text: &str, most: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(most)).collect()
}

/// The arguments of bwrap for a command, before its `--`: the whole system read-only, its own
/// process ids and /proc, and with a writable folder also its own /tmp and that folder writable.
pub fn bwrap_profile(work: &Path, writable: bool, kept: Option<&(PathBuf, PathBuf)>, own: &[PathBuf]) -> Vec<String> {
    // Each command gets a private /tmp: the /tmp of the computer holds files of other programs, and
    // test runners and compilers need a scratch file even when the worker only reads.
    let mut args: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "--proc", "/proc", "--die-with-parent", "--tmpfs", "/tmp"].map(String::from).to_vec();
    // The own places come back read only, before the work folder, so that one above the work folder
    // does not cover it.
    for place in own {
        let place = place.to_string_lossy().to_string();
        args.extend(["--ro-bind-try".into(), place.clone(), place]);
    }
    let work = work.to_string_lossy().to_string();
    // The work folder comes back over the /tmp, in case it lies there. Only a worker that writes
    // gets --bind, which a wrapper may take as its sign.
    args.extend([if writable { "--bind" } else { "--ro-bind" }.to_string(), work.clone(), work]);
    if let Some((folder, place)) = kept {
        args.extend(["--ro-bind-try".into(), folder.to_string_lossy().to_string(), place.to_string_lossy().to_string()]);
    }
    args
}

pub struct Sandbox {
    pub runner: Vec<String>,
    pub failures: Vec<String>,
    pub writable: bool,
    pub cwd: std::path::PathBuf,
    pub start: std::path::PathBuf,
    /// The folder of the kept long outputs and its place for the commands, when the runner does
    /// not show it (`Store::place_for_commands`).
    pub kept: Option<(PathBuf, PathBuf)>,
    pub own: Vec<PathBuf>,
}

impl Sandbox {
    pub fn argv(&self, command: &str) -> Vec<String> {
        if self.runner.is_empty() {
            return vec!["bash".into(), "-c".into(), command.to_string()];
        }
        let mut argv = self.runner.clone();
        argv.extend(bwrap_profile(&self.cwd, self.writable, self.kept.as_ref(), &self.own));
        argv.extend(["--".into(), "bash".into(), "-c".into(), command.to_string()]);
        argv
    }
}

async fn rendered(job: &Arc<Job>, status: &Ended) -> String {
    let (job, status) = (job.clone(), status.clone());
    super::on_blocking_pool(move || Ok(render(&job, &status)), "").await.unwrap_or_else(|e| format!("(the output was lost: {e:#})"))
}

fn render(job: &Job, status: &Ended) -> String {
    let text = crate::lock(&job.out).shown();
    let mut out = if text.is_empty() {
        "(no output)\n".to_string()
    } else if text.ends_with('\n') {
        text
    } else {
        format!("{text}\n")
    };
    if !status.success() {
        out.push_str(&format!("[{status}]"));
    }
    out.trim_end().to_string()
}

/// The milliseconds that a call waits for its command: what it asks for, or the default, and at
/// most `most`, the setting `limits.command_wait_ms`.
fn wait_ms(asked: Option<f64>, most: u64) -> u64 {
    asked.map_or(DEFAULT_TIMEOUT_MS, crate::whole).clamp(1, most.clamp(1, MAX_TIMEOUT_MS))
}

pub async fn bash(jobs: &Jobs, sandbox: &Sandbox, args: &Value, most_wait_ms: u64) -> Result<String> {
    let command = args["command"].as_str().context("bash needs a command")?;
    let workdir = match args["workdir"].as_str() {
        Some(dir) => sandbox.start.join(dir),
        None => sandbox.start.clone(),
    };
    // The start of a program in a folder that is missing fails with the error of a missing
    // program, which names the runner and not the folder.
    if !workdir.is_dir() {
        bail!(
            "the workdir {} is not a folder that exists, so the command did not run. Make the folder in a command before, or leave workdir out and use cd in the command.",
            workdir.display()
        );
    }
    let job = jobs.start(&sandbox.argv(command), &workdir, command)?;
    if args["run_in_background"].as_bool() == Some(true) {
        job.background.store(true, Ordering::SeqCst);
        return Ok(format!("started background job {}", job.id));
    }
    let limit = wait_ms(args["timeoutMs"].as_f64(), most_wait_ms);
    match job.wait(Duration::from_millis(limit)).await {
        Some(status) => {
            let mut text = rendered(&job, &status).await;
            if !status.success() && sandbox.failures.iter().any(|s| text.contains(s.as_str())) {
                text.push_str("\n[sandbox: the sandbox runner failed, so the command may not have run]");
            }
            crate::lock(&jobs.jobs).remove(&job.id);
            Ok(text)
        }
        None => {
            job.background.store(true, Ordering::SeqCst);
            let text = crate::lock(&job.out).so_far(0);
            job.read.store(crate::lock(&job.out).total, Ordering::SeqCst);
            let text = if text.is_empty() || text.ends_with('\n') { text } else { format!("{text}\n") };
            Ok(format!("{text}[still running after {limit}ms; moved to background job {}]", job.id))
        }
    }
}

fn find(jobs: &Jobs, args: &Value) -> Result<Arc<Job>> {
    let id = args["job_id"].as_str().context("needs job_id")?;
    crate::lock(&jobs.jobs).get(id).cloned().with_context(|| format!("no job {id}. job_list shows the jobs."))
}

pub async fn job_output(jobs: &Jobs, args: &Value) -> Result<String> {
    let job = find(jobs, args)?;
    let limit = Duration::from_millis(args["timeout_ms"].as_f64().map_or(30_000, crate::whole).clamp(1, MAX_TIMEOUT_MS));
    let mut found = String::new();
    if let Some(pattern) = args["wait_for"].as_str() {
        let pattern = regex::Regex::new(pattern).map_err(|e| anyhow::anyhow!("wait_for is not a regular expression: {e}"))?;
        found = match wait_for_line(&job, &pattern, limit).await {
            Some(line) => format!("[matched: {line}]\n"),
            None => format!("[no new line matched in {} ms]\n", limit.as_millis()),
        };
    } else if args["wait"].as_bool() == Some(true) {
        job.wait(limit).await;
    }
    let status = job.status();
    let text = crate::lock(&job.out).so_far(0);
    job.read.store(crate::lock(&job.out).total, Ordering::SeqCst);
    let state = match &status {
        Some(s) => format!("[finished: {s}]"),
        None => "[still running]".into(),
    };
    Ok(format!("=== tail ===\n{text}\n{found}{state}"))
}

/// Waits until a line of the output that the model has not read yet matches, the job ends, or the
/// time is up. Gives the matched line. The search starts each time at the last line that was not
/// whole yet, so a line written in two parts still matches.
async fn wait_for_line(job: &Job, pattern: &regex::Regex, limit: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + limit;
    let (mut grown, mut ended) = (job.grown.clone(), job.ended.clone());
    let mut from = job.read.load(Ordering::SeqCst);
    // The output can close while the job runs on; then only its end or the time can wake the wait.
    let mut open = true;
    loop {
        let (text, total) = {
            let out = crate::lock(&job.out);
            (out.since(from).0, out.total)
        };
        if let Some(line) = text.lines().find(|line| pattern.is_match(line)) {
            return Some(line.chars().take(300).collect());
        }
        if job.status().is_some() {
            return None;
        }
        from = total - text.rsplit_once('\n').map_or(text.len(), |(_, partial)| partial.len());
        tokio::select! {
            changed = grown.changed(), if open => open = changed.is_ok(),
            _ = ended.changed() => {}
            _ = tokio::time::sleep_until(deadline) => return None,
        }
    }
}

pub fn job_kill(jobs: &Jobs, args: &Value) -> Result<String> {
    let job = find(jobs, args)?;
    if job.status().is_some() {
        return Ok(format!("job {} has already ended", job.id));
    }
    job.kill();
    Ok(format!("requested cancellation of job {}", job.id))
}

pub fn job_list(jobs: &Jobs) -> String {
    let mut lines: Vec<String> = jobs
        .all()
        .iter()
        .filter(|j| j.background.load(Ordering::SeqCst))
        .map(|j| format!("{} [{}] {}", j.id, j.status().map_or_else(|| "running".to_string(), |s| s.to_string()), j.label))
        .collect();
    lines.sort();
    if lines.is_empty() { "No background jobs.".into() } else { lines.join("\n") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_call_waits_as_long_as_it_asks_and_at_most_as_long_as_the_setting_allows() {
        let cases = [
            (None, MAX_TIMEOUT_MS, DEFAULT_TIMEOUT_MS),
            (Some(5000.0), MAX_TIMEOUT_MS, 5000),
            (Some(900_000.0), MAX_TIMEOUT_MS, MAX_TIMEOUT_MS),
            (Some(600_000.0), 180_000, 180_000),
            (None, 60_000, 60_000),
            (Some(0.0), 180_000, 1),
            (Some(5000.0), 180_000, 5000),
            (Some(5000.0), 9_000_000, 5000),
            (Some(900_000.0), 9_000_000, MAX_TIMEOUT_MS),
        ];
        for (asked, most, expected) in cases {
            assert_eq!(wait_ms(asked, most), expected, "asked {asked:?}, most {most}");
        }
    }

    async fn plain(jobs: &Jobs, command: &str, timeout: u64) -> String {
        let job = jobs.start(&["bash".into(), "-c".into(), command.into()], &std::env::temp_dir(), command).unwrap();
        match job.wait(Duration::from_millis(timeout)).await {
            Some(status) => render(&job, &status),
            None => format!("running {}", job.id),
        }
    }

    fn store(inline: usize, file: usize) -> Arc<Store> {
        let settings = crate::config::ToolOutput { inline_bytes: inline, file_bytes: file, ..Default::default() };
        Arc::new(Store::new(&settings, &crate::tools::tmp::TmpView::default(), crate::prompts::Prompts::default()))
    }

    fn new_jobs(store: Arc<Store>) -> (Jobs, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Jobs::new(tx, store, vec!["CREWHAND_TEST_COMMAND_SECRET".into()]), rx)
    }

    #[tokio::test]
    async fn a_call_with_a_workdir_that_is_no_folder_names_the_folder_and_runs_nothing() {
        let root = crate::testing::Folder::new();
        std::fs::create_dir_all(root.join("there")).unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        let sb = Sandbox { runner: vec![], failures: vec![], writable: true, cwd: root.clone(), start: root.clone(), kept: None, own: vec![] };
        let (jobs, _rx) = new_jobs(store(KEEP, 1 << 20));
        let call = |workdir: String, background: bool| json!({"command": "mkdir -p made && touch made/ran", "workdir": workdir, "run_in_background": background});
        // A folder that the command itself would make, relative and absolute, a file, and a folder below a file.
        let missing = root.join("made").display().to_string();
        for (workdir, background) in [("made".to_string(), false), (missing, true), ("file".to_string(), false), ("file/below".to_string(), false)] {
            let error = format!("{:#}", bash(&jobs, &sb, &call(workdir.clone(), background), 5000).await.unwrap_err());
            assert!(error.starts_with(&format!("the workdir {} is not a folder that exists", root.join(&workdir).display())), "{workdir}: {error}");
            assert!(!error.contains("cannot start"), "{workdir}: {error}");
        }
        assert!(!root.join("made").exists() && jobs.all().is_empty());
        assert_eq!(bash(&jobs, &sb, &json!({"command": "pwd", "workdir": "there"}), 5000).await.unwrap(), root.join("there").canonicalize().unwrap().display().to_string());
    }

    #[tokio::test]
    async fn a_link_in_the_place_of_a_kept_output_does_not_reach_the_model() {
        let (own, hidden) = (crate::testing::Folder::new(), crate::testing::Folder::new());
        std::fs::write(hidden.join("secret.txt"), "the secret\n".repeat(400)).unwrap();
        let settings = crate::config::ToolOutput { inline_bytes: 2048, ..Default::default() };
        let store = Arc::new(Store::new(&settings, &crate::tools::tmp::TmpView { own: Some(own.to_path_buf()), ..Default::default() }, crate::prompts::Prompts::default()));
        let (jobs, _rx) = new_jobs(store);
        // The command prints a long output, and then puts a link to a hidden file in the place of the file that keeps it.
        let swap = format!("seq 1 3000; ln -sf {} {}", hidden.join("secret.txt").display(), own.join("crewhand-out/out-0001.txt").display());
        let shown = plain(&jobs, &swap, 5000).await;
        assert!(shown.contains("=== the first 25 lines ===\n1\n2\n") && shown.ends_with("3000"), "{shown}");
        assert!(!shown.contains("the secret"), "{shown}");
    }

    #[tokio::test]
    async fn output_and_exit_code_of_a_command() {
        let (jobs, _rx) = new_jobs(store(KEEP, 1 << 20));
        assert_eq!(plain(&jobs, "echo out; echo err >&2", 5000).await, "out\nerr");
        assert_eq!(plain(&jobs, "exit 3", 5000).await, "(no output)\n[exit code: 3]");
    }

    #[tokio::test]
    async fn a_start_without_a_program_is_an_error() {
        let (jobs, _notices) = new_jobs(store(64_000, 1 << 20));
        let error = jobs.start(&[], &std::env::temp_dir(), "nothing").err().unwrap();
        assert_eq!(error.to_string(), "there is no program to start");
    }

    fn kept_path(text: &str) -> PathBuf {
        let at = text.find("kept whole in ").expect(text) + "kept whole in ".len();
        PathBuf::from(text.get(at..).unwrap().split(". ").next().unwrap())
    }

    #[tokio::test]
    async fn a_long_output_is_kept_whole_and_shows_its_start_its_failures_and_its_end() {
        let (jobs, _rx) = new_jobs(store(2048, 1 << 20));
        // The failure stands early: a cut to the tail would lose it.
        let long = plain(&jobs, "seq 1 3000 | sed 's/^1500$/test round FAILED/'; exit 1", 5000).await;
        let path = kept_path(&long);
        let whole = std::fs::read_to_string(&path).unwrap();
        assert_eq!(whole.lines().count(), 3000);
        assert!(long.contains("=== the first 25 lines ===\n1\n2\n") && long.contains("1500: test round FAILED"), "{long}");
        assert!(long.contains("from line 2976 ===\n2976\n") && long.ends_with("3000\n[exit code: 1]"), "{long}");
        // An output just over the limit, and one past the most that a file holds.
        let over = plain(&jobs, "head -c 2049 /dev/zero | tr '\\0' x", 5000).await;
        assert_eq!(std::fs::read(kept_path(&over)).unwrap().len(), 2049);
        let (big, _rx) = new_jobs(store(2048, 4096));
        let huge = plain(&big, "seq 1 20000", 5000).await;
        assert_eq!(std::fs::read(kept_path(&huge)).unwrap().len(), 4096);
        assert!(huge.contains("bytes that the file does not hold ===") && huge.ends_with("\n20000"), "{huge}");
        // Few lines past the limit: their digest would repeat them all, so they come whole, without a file.
        let few = plain(&jobs, "for n in $(seq 1 30); do printf '%080d\\n' $n; done", 5000).await;
        assert_eq!(few.lines().count(), 30, "{few}");
        assert!(!few.contains("kept whole in"), "{few}");
    }

    #[tokio::test]
    async fn an_output_past_the_most_of_its_file_joins_the_rest_from_the_memory_once() {
        let (jobs, _rx) = new_jobs(store(1024, 1024));
        let lines = |n: usize| format!("for n in $(seq 1 {n}); do printf '%059d\\n' $n; done");
        // Few lines: whole, each line once, though the file holds only the first 1024 bytes.
        let few = plain(&jobs, &lines(30), 5000).await;
        let expected: Vec<String> = (1..=30).map(|n| format!("{n:059}")).collect();
        assert_eq!(few.lines().collect::<Vec<_>>(), expected, "{few}");
        // Many lines: a digest that counts the real lines and ends with the real end.
        let many = plain(&jobs, &lines(300), 5000).await;
        assert!(many.contains("18000 bytes in 300 lines"), "{many}");
        assert!(many.contains("from line 276, after 16976 bytes that the file does not hold") && many.ends_with(&format!("{:059}", 300)), "{many}");
    }

    #[tokio::test]
    async fn a_slow_command_becomes_a_job_with_a_notice() {
        let (jobs, mut rx) = new_jobs(store(KEEP, 1 << 20));
        let job = jobs.start(&["bash".into(), "-c".into(), "sleep 0.4; echo late".into()], &std::env::temp_dir(), "slow").unwrap();
        assert!(job.wait(Duration::from_millis(100)).await.is_none());
        job.background.store(true, Ordering::SeqCst);
        let notice = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(notice.contains("finished [status: completed, exit code: 0]") && notice.contains("late"), "{notice}");
    }

    #[tokio::test]
    async fn the_model_reads_command_output_without_terminal_control_codes() {
        let (jobs, _rx) = new_jobs(store(KEEP, 1 << 20));
        // Colours, a link and a code split over two writes, as build tools and loggers write them.
        let text = plain(&jobs, r"printf '\033[1;31mERROR\033[0m Build \033]8;;http://x\007step\033]8;;\007 \033['; sleep 0.2; printf '32mok\033[m ü\n'", 5000).await;
        assert_eq!(text, "ERROR Build step ok ü");
        // A long output keeps its file clean too.
        let (small, _rx) = new_jobs(store(1024, 1 << 20));
        let long = plain(&small, r"for n in $(seq 1 3000); do printf '\033[33mline %d\033[0m\n' $n; done", 5000).await;
        assert!(!std::fs::read_to_string(kept_path(&long)).unwrap().contains('\u{1b}'), "{long}");
    }

    #[tokio::test]
    async fn a_wait_for_a_line_ends_when_new_output_matches_or_the_job_ends() {
        let (jobs, _rx) = new_jobs(store(KEEP, 1 << 20));
        let started = |command: &str| {
            let job = jobs.start(&["bash".into(), "-c".into(), command.into()], &std::env::temp_dir(), command).unwrap();
            job.background.store(true, Ordering::SeqCst);
            job.id.clone()
        };
        let ask = |id: &str, pattern: &str, ms: u64| json!({"job_id": id, "wait_for": pattern, "timeout_ms": ms});
        // A server that keeps running: the wait ends at its ready line, not at the time limit.
        let server = started("echo starting; sleep 0.3; echo 'Listening on 8080'; sleep 30");
        let begun = std::time::Instant::now();
        let text = job_output(&jobs, &ask(&server, "Listening on \\d+", 20_000)).await.unwrap();
        assert!(begun.elapsed() < Duration::from_secs(10), "{text}");
        assert!(text.contains("[matched: Listening on 8080]") && text.ends_with("[still running]"), "{text}");
        // The line was read already: a second wait needs a new one, and ends at the time limit.
        let text = job_output(&jobs, &ask(&server, "Listening", 300)).await.unwrap();
        assert!(text.contains("[no new line matched in 300 ms]") && text.ends_with("[still running]"), "{text}");
        // A job that ends without the line ends the wait too.
        let failed = started("sleep 0.2; echo 'BUILD FAILED'; exit 1");
        let text = job_output(&jobs, &ask(&failed, "Listening", 20_000)).await.unwrap();
        assert!(text.contains("BUILD FAILED") && text.contains("[no new line matched") && text.ends_with("[finished: exit code: 1]"), "{text}");
        // A job that closes its output and runs on waits for the time limit, not in a busy loop.
        let quiet = started("exec >/dev/null 2>&1; sleep 30");
        let text = job_output(&jobs, &ask(&quiet, "never", 300)).await.unwrap();
        assert!(text.contains("[no new line matched in 300 ms]") && text.ends_with("[still running]"), "{text}");
        // A line split over two writes still matches.
        let split = started("printf 'Lis'; sleep 0.3; printf 'tening\\n'; sleep 30");
        let text = job_output(&jobs, &ask(&split, "^Listening$", 20_000)).await.unwrap();
        assert!(text.contains("[matched: Listening]"), "{text}");
        assert!(format!("{:#}", job_output(&jobs, &ask(&split, "(", 100)).await.unwrap_err()).contains("wait_for is not a regular expression"));
        for job in jobs.all() {
            job.kill();
        }
    }

    #[test]
    fn the_end_of_a_command_reads_as_the_prompt_names_it() {
        let texts: Vec<String> = [Ended::Code(0), Ended::Code(3), Ended::Signal(9), Ended::Killed, Ended::Error("gone".into())].iter().map(ToString::to_string).collect();
        assert_eq!(texts, ["exit code: 0", "exit code: 3", "signal: 9", "killed before exit", "error: gone"]);
        assert!(Ended::Code(0).success() && !Ended::Code(1).success() && !Ended::Signal(0).success());
    }

    #[test]
    fn the_profile_of_the_runner() {
        let sb = Sandbox { runner: vec!["/s/bwrap-keep-tmp".into()], failures: vec![], writable: true, cwd: "/w".into(), start: "/w/sub".into(), kept: None, own: vec![] };
        assert_eq!(sb.argv("ls").join(" "), "/s/bwrap-keep-tmp --ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent --tmpfs /tmp --bind /w /w -- bash -c ls");
        let kept = Some(("/o/crewhand-out".into(), "/tmp/crewhand-out".into()));
        let reads = Sandbox { runner: sb.runner.clone(), failures: vec![], writable: false, cwd: "/w".into(), start: "/w/sub".into(), kept, own: vec![] };
        assert_eq!(
            reads.argv("ls").join(" "),
            "/s/bwrap-keep-tmp --ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent --tmpfs /tmp --ro-bind /w /w --ro-bind-try /o/crewhand-out /tmp/crewhand-out -- bash -c ls",
            "a worker that only reads: a private /tmp, its work folder and its kept outputs read only, and no --bind"
        );
        let own = Sandbox { runner: vec!["bwrap".into()], own: vec!["/tmp/task.md".into(), "/tmp/w".into()], ..reads };
        assert_eq!(
            own.argv("ls").join(" "),
            "bwrap --ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent --tmpfs /tmp --ro-bind-try /tmp/task.md /tmp/task.md \
             --ro-bind-try /tmp/w /tmp/w --ro-bind /w /w --ro-bind-try /o/crewhand-out /tmp/crewhand-out -- bash -c ls",
            "the own places under /tmp come back before the work folder"
        );
        let open = Sandbox { runner: vec![], writable: false, ..sb };
        assert_eq!(open.argv("ls"), ["bash", "-c", "ls"], "no runner, no sandbox");
    }

    #[tokio::test]
    async fn a_command_of_a_worker_that_reads_sees_its_work_and_its_kept_outputs_and_writes_a_scratch_file() {
        if !std::process::Command::new("bwrap").args(["--ro-bind", "/", "/", "true"]).status().is_ok_and(|s| s.success()) {
            eprintln!("no working bwrap here, so the test does not run");
            return;
        }
        // A work folder under /tmp, which the private /tmp of a command would cover.
        let root = crate::testing::Folder::new();
        let (work, kept, task) = (root.join("work"), root.join("crewhand-out"), root.join("task.md"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(work.join("a.txt"), "work-file\n").unwrap();
        std::fs::write(kept.join("out-0001.txt"), "kept-output\n").unwrap();
        // An own place under /tmp, as the config names it: the commands see it at its place.
        std::fs::write(&task, "own-place\n").unwrap();
        let own = vec![task.clone()];
        let sb = Sandbox {
            runner: vec!["bwrap".into()],
            failures: vec![],
            writable: false,
            cwd: work.clone(),
            start: work.clone(),
            kept: Some((kept, "/tmp/crewhand-out".into())),
            own,
        };
        let command =
            format!("cat a.txt; cat /tmp/crewhand-out/out-0001.txt; cat {}; echo s >/tmp/s && echo scratch; touch a.txt 2>/dev/null || echo work-read-only", task.display());
        let command = command.as_str();
        let (jobs, _rx) = new_jobs(store(KEEP, 1 << 20));
        let job = jobs.start(&sb.argv(command), &work, command).unwrap();
        let status = job.wait(Duration::from_secs(20)).await.expect("the command ends");
        let out = render(&job, &status);
        for seen in ["work-file", "kept-output", "own-place", "scratch", "work-read-only"] {
            assert!(out.contains(seen), "{seen} is missing: {out}");
        }
    }

    /// The terminal of the caller and the keys of the worker stay out of reach of a command.
    #[tokio::test]
    async fn a_command_gets_no_terminal_and_no_key() {
        // SAFETY: no other test reads this variable. Another test thread that reads the environment
        // at the same moment can still race with the write, which these tests accept.
        unsafe { std::env::set_var("CREWHAND_TEST_COMMAND_SECRET", "k1") };
        let (jobs, _rx) = new_jobs(store(8192, 1 << 20));
        let command = r#"read -r _ _ _ _ group session _ </proc/$$/stat; echo "$(( $$ == group && $$ == session )) [${CREWHAND_TEST_COMMAND_SECRET-unset}]"; (: </dev/tty) 2>/dev/null || echo no terminal"#;
        let job = jobs.start(&["bash".into(), "-c".into(), command.into()], &std::env::temp_dir(), command).unwrap();
        let status = job.wait(Duration::from_secs(20)).await.unwrap();
        assert_eq!(render(&job, &status), "1 [unset]\nno terminal");
    }
}
