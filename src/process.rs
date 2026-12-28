//! The child processes of the harness, other than the commands of the bash tool: the hooks, the
//! command tools, the MCP servers over stdio and git.
//!
//! Each child runs in its own process group, so that a stop reaches the programs that it starts
//! too. A child that passes its time limit, or whose caller is dropped, is stopped with its group.
//! Only the bash tool and an MCP server over stdio start their child themselves, because it
//! outlives one call.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

static GROUPS: Mutex<Option<HashSet<i32>>> = Mutex::new(None);

/// The time between SIGTERM and SIGKILL, so that a script can clean up.
pub(crate) const GRACE: Duration = Duration::from_secs(3);

pub(crate) fn signal(group: i32, signal: i32) {
    if group > 1 {
        // SAFETY: kill takes two integers and touches no memory. The guard keeps `-group` away from 0
        // and -1, which would reach the group of the harness or every process.
        unsafe { libc::kill(-group, signal) };
    }
}

pub(crate) fn register(group: i32) {
    if group > 1 {
        crate::lock(&GROUPS).get_or_insert_with(HashSet::new).insert(group);
    }
}

pub(crate) fn unregister(group: i32) {
    if let Some(groups) = crate::lock(&GROUPS).as_mut() {
        groups.remove(&group);
    }
}

pub(crate) fn stop_all() {
    let groups: Vec<i32> = crate::lock(&GROUPS).as_ref().map(|g| g.iter().copied().collect()).unwrap_or_default();
    if groups.is_empty() {
        return;
    }
    for group in &groups {
        signal(*group, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(500));
    for group in &groups {
        signal(*group, libc::SIGKILL);
    }
}

/// A running process group. Dropped before `done`, it stops the group.
pub(crate) struct Group {
    id: i32,
    done: bool,
}

impl Group {
    pub(crate) fn new(id: i32) -> Group {
        register(id);
        Group { id, done: false }
    }

    /// The child ended by itself: no stop at the drop.
    pub(crate) fn done(&mut self) {
        self.done = true;
        unregister(self.id);
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let id = self.id;
        signal(id, libc::SIGTERM);
        unregister(id);
        std::thread::spawn(move || {
            std::thread::sleep(GRACE);
            signal(id, libc::SIGKILL);
        });
    }
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    /// The exit code, or None after a signal or the time limit.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// The child printed more than the limit of `run` on stdout or stderr. The text ends there.
    pub cut: bool,
}

impl Output {
    pub(crate) fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Reads `pipe` to its end, and keeps at most `most` bytes of it. The rest is read and dropped, so
/// that the child never waits on a full pipe. Gives the kept bytes and whether bytes were dropped.
async fn read_most(pipe: Option<impl tokio::io::AsyncRead + Unpin>, most: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let Some(mut pipe) = pipe else { return (kept, cut) };
    let mut chunk = vec![0u8; 64 * 1024];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let room = most.saturating_sub(kept.len());
        kept.extend_from_slice(chunk.get(..n.min(room)).unwrap_or_default());
        cut |= n > room;
    }
    (kept, cut)
}

pub(crate) async fn run(mut command: tokio::process::Command, input: Option<Vec<u8>>, limit: Duration, most: usize) -> std::io::Result<Output> {
    command
        .process_group(0)
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut group = Group::new(child.id().map_or(0, |id| id as i32));
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let work = async {
        let write = async {
            if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                #[expect(clippy::let_underscore_must_use, reason = "a child that ends without reading its input is no error")]
                let _ = pipe.write_all(&bytes).await;
            }
        };
        let ((), out, err) = tokio::join!(write, read_most(stdout.take(), most), read_most(stderr.take(), most));
        let status = child.wait().await;
        (status, out, err)
    };
    match tokio::time::timeout(limit, work).await {
        Ok((status, out, err)) => {
            group.done();
            Ok(Output {
                code: status.ok().and_then(|s| s.code()),
                stdout: String::from_utf8_lossy(&out.0).into_owned(),
                stderr: String::from_utf8_lossy(&err.0).into_owned(),
                timed_out: false,
                cut: out.1 || err.1,
            })
        }
        // The group is stopped when `group` is dropped here.
        Err(_) => Ok(Output { timed_out: true, ..Output::default() }),
    }
}

/// What `run_blocking` gives: the bytes that the child printed, or why there are none.
#[derive(Debug, PartialEq)]
pub(crate) enum Blocking {
    Ended { code: Option<i32>, stdout: Vec<u8> },
    TimedOut,
}

/// `run` for code that cannot await, such as a file tool on the blocking pool: the child gets no
/// input and its own process group, at most `most` bytes of its output are kept, and after `limit`
/// the whole group is stopped. The output is bytes, because a path is not always UTF-8.
pub(crate) fn run_blocking(mut command: std::process::Command, limit: Duration, most: usize) -> std::io::Result<Blocking> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let end = std::time::Instant::now() + limit;
    command.process_group(0).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = command.spawn()?;
    let mut group = Group::new(i32::try_from(child.id()).unwrap_or(0));
    let pipe = child.stdout.take();
    let (send, read) = std::sync::mpsc::channel();
    // A thread reads, so that the wait below can end at the limit while the child still holds the pipe.
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(pipe) = pipe {
            let mut pipe = pipe.take(most as u64);
            #[expect(clippy::let_underscore_must_use, reason = "a pipe that fails ends the output there, and what was read counts")]
            let _ = pipe.read_to_end(&mut kept);
            #[expect(clippy::let_underscore_must_use, reason = "the rest is read and dropped, so that the child never waits on a full pipe")]
            let _ = std::io::copy(&mut pipe.into_inner(), &mut std::io::sink());
        }
        #[expect(clippy::let_underscore_must_use, reason = "the receiver is gone after the limit, and then nobody wants the bytes")]
        let _ = send.send(kept);
    });
    let mut stdout = read.recv_timeout(limit).ok();
    // A child can close its output and run on.
    while let Some(printed) = stdout.take() {
        if let Some(status) = child.try_wait()? {
            group.done();
            return Ok(Blocking::Ended { code: status.code(), stdout: printed });
        }
        if std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
            stdout = Some(printed);
        }
    }
    // The drop of `group` stops the child. A thread waits for its end, so that no dead process stays in the table.
    drop(group);
    std::thread::spawn(move || child.wait());
    Ok(Blocking::TimedOut)
}

/// How long one call of git may take. A git that hangs, such as one on a network file system that
/// does not answer, must not hold a file tool or the start of a worker.
const GIT_LIMIT: Duration = Duration::from_secs(30);
const GIT_MOST: usize = 256 << 20;

/// The settings that keep git from starting a program that a repository names: its file system
/// monitor, its hooks, and the helper for a password. No address of a bundle either: git asks that
/// server first when it fetches. This git runs outside the sandbox of the commands, and a command
/// can write the settings of a repository in the work folder, or make a new repository there.
const NO_PROGRAMS: [&str; 8] = ["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "fetch.bundleURI=", "-c", "credential.helper="];

/// The variables for the same end. A repository can say that its objects come from a remote when
/// they are needed, and git then starts the program of that remote. So git fetches nothing by
/// itself and uses no transport.
const NO_FETCH: [(&str, &str); 2] = [("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "")];

/// What `git` with `args` prints in `folder`, or None if git is missing, fails or does not end in
/// time. Each caller has an answer without git, so a failure is no error.
pub(crate) fn git(folder: &std::path::Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = std::process::Command::new("git");
    command.args(NO_PROGRAMS).args(args).current_dir(folder).envs(NO_FETCH);
    match run_blocking(command, GIT_LIMIT, GIT_MOST).ok()? {
        Blocking::Ended { code: Some(0), stdout } => Some(stdout),
        Blocking::Ended { .. } => None,
        Blocking::TimedOut => {
            eprintln!("crewhand: git {} did not end within {} s in {}, so the answer comes without git", args.join(" "), GIT_LIMIT.as_secs(), folder.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", script]);
        command
    }

    #[tokio::test]
    async fn output_input_and_exit_code() {
        let out = run(shell("cat; echo err >&2; exit 3"), Some(b"in".to_vec()), Duration::from_secs(5), 1 << 20).await.unwrap();
        assert_eq!((out.code, out.stdout.as_str(), out.stderr.trim()), (Some(3), "in", "err"));
    }

    #[tokio::test]
    async fn a_child_that_reads_no_input_cannot_block() {
        // More input than a pipe holds, to a child that never reads it.
        let out = run(shell("sleep 30"), Some(vec![b'x'; 1 << 20]), Duration::from_millis(500), 1 << 20).await.unwrap();
        assert!(out.timed_out);
    }

    fn blocking(script: &str, limit: Duration, most: usize) -> Blocking {
        let mut command = std::process::Command::new("bash");
        command.args(["-c", script]);
        run_blocking(command, limit, most).unwrap()
    }

    /// True once none of these processes runs any more, and false after 10 s.
    fn all_end(pids: &[String]) -> bool {
        (0..200).any(|_| {
            let ended = !pids.iter().any(|pid| std::path::Path::new("/proc").join(pid).exists());
            if !ended {
                std::thread::sleep(Duration::from_millis(50));
            }
            ended
        })
    }

    #[test]
    fn a_blocking_run_gives_the_output_and_ends_each_child_that_does_not_end_in_time() {
        let long = Duration::from_secs(20);
        assert_eq!(blocking("printf 'a\\0b'; exit 3", long, 100), Blocking::Ended { code: Some(3), stdout: b"a\0b".to_vec() });
        assert_eq!(blocking("head -c 1048576 /dev/zero | tr '\\0' x", long, 10), Blocking::Ended { code: Some(0), stdout: b"xxxxxxxxxx".to_vec() }, "more than a pipe holds");
        let started = std::time::Instant::now();
        let dir = crate::testing::Folder::new();
        let pids = dir.join("pids");
        // Each script names its processes in the file, also the one that it starts beside itself.
        for hangs in ["sleep 30", "echo early; sleep 30", "exec >&-; sleep 30", "sleep 30 & echo $! >> \"$0\"; sleep 30"] {
            let mut command = std::process::Command::new("bash");
            command.args(["-c", &format!("echo $$ >> \"$0\"; {hangs}")]).arg(&pids);
            assert_eq!(run_blocking(command, Duration::from_millis(300), 100).unwrap(), Blocking::TimedOut, "{hangs}");
        }
        assert!(started.elapsed() < Duration::from_secs(10), "each run ends at its limit");
        let pids: Vec<String> = std::fs::read_to_string(&pids).unwrap().lines().map(String::from).collect();
        assert_eq!(pids.len(), 5);
        assert!(all_end(&pids), "each process of a run that timed out is gone");
    }

    #[test]
    fn git_answers_in_a_repository_and_gives_none_elsewhere() {
        let dir = crate::testing::Folder::new();
        assert_eq!(git(&dir, &["rev-parse", "--show-toplevel"]), None, "no repository");
        assert_eq!(git(&dir.join("missing"), &["rev-parse", "--show-toplevel"]), None, "no folder");
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&dir).status().unwrap().success());
        let root = git(&dir, &["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(std::path::Path::new(String::from_utf8(root).unwrap().trim()), *dir);
    }

    /// Runs plain git, as a command of a worker does, and says if it ended well.
    fn plain_git(folder: &std::path::Path, args: &[&str]) -> bool {
        let identity = ["-c", "user.name=test", "-c", "user.email=test@localhost"];
        let mut command = std::process::Command::new("git");
        command.args(identity).args(args).current_dir(folder).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        // The settings of the person who runs the test stay out, such as a signature for each commit.
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
        command.status().unwrap().success()
    }

    /// A repository with a commit of `d/.gitignore`, `d/file` and `top`.
    fn repository(folder: &std::path::Path) {
        std::fs::create_dir_all(folder.join("d")).unwrap();
        for (file, text) in [("d/.gitignore", "x\n"), ("d/file", "y\n"), ("top", "z\n")] {
            std::fs::write(folder.join(file), text).unwrap();
        }
        for args in [&["init", "-q"][..], &["add", "-A"], &["commit", "-q", "-m", "first"]] {
            assert!(plain_git(folder, args), "{args:?}");
        }
    }

    /// Says that the objects of the repository come from a remote when git needs them, and takes
    /// the object of `path` away.
    fn objects_come_later(folder: &std::path::Path, path: &str) {
        for (name, value) in [("core.repositoryformatversion", "1"), ("extensions.partialClone", "origin"), ("remote.origin.promisor", "true")] {
            assert!(plain_git(folder, &["config", name, value]));
        }
        let id = std::process::Command::new("git").args(["rev-parse", &format!("HEAD:{path}")]).current_dir(folder).output().unwrap().stdout;
        let id = String::from_utf8(id).unwrap();
        let (start, rest) = id.trim().split_at(2);
        std::fs::remove_file(folder.join(".git/objects").join(start).join(rest)).unwrap();
    }

    #[test]
    fn git_starts_no_program_that_a_repository_names() {
        let dir = crate::testing::Folder::new();
        let (marker, program) = (dir.join("ran"), dir.join("program.sh"));
        crate::testing::script(&program, &format!("#!/bin/sh\ntouch {}\nexit 1\n", marker.display()));
        let program = program.display().to_string();
        let listing = ["ls-files", "-z", "--cached", "--others", "--exclude-standard"];

        // The file system monitor, in the repository of the work folder and in one below it.
        let (own, nested) = (dir.join("own"), dir.join("own/deep/nested"));
        for folder in [&own, &nested] {
            repository(folder);
            assert!(plain_git(folder, &["config", "core.fsmonitor", &program]));
        }
        // Plain git shows that the setting works here, so the cases below prove something.
        plain_git(&own, &listing);
        assert!(marker.exists(), "git itself starts the program of the setting");
        std::fs::remove_file(&marker).unwrap();

        // An ignore file that git must fetch, from a remote whose address is a program.
        let fetched = dir.join("fetched");
        repository(&fetched);
        std::fs::write(fetched.join("d/new"), "n\n").unwrap();
        let bundle = format!("file://{}", dir.join("no-bundle").display());
        for (name, value) in
            [("remote.origin.url", format!("ext::{program}")), ("protocol.ext.allow", "always".into()), ("fetch.bundleURI", bundle), ("credential.helper", program.clone())]
        {
            assert!(plain_git(&fetched, &["config", name, &value]));
        }
        assert!(plain_git(&fetched, &["update-index", "--skip-worktree", "d/.gitignore"]));
        std::fs::remove_file(fetched.join("d/.gitignore")).unwrap();
        objects_come_later(&fetched, "d/.gitignore");

        // A folder that git must fetch, with the program as the command of the connection.
        let sparse = dir.join("sparse");
        repository(&sparse);
        assert!(plain_git(&sparse, &["sparse-checkout", "init", "--cone", "--sparse-index"]));
        assert!(plain_git(&sparse, &["sparse-checkout", "set", "nothing"]));
        for (name, value) in [("remote.origin.url", "ssh://host.invalid/x"), ("core.sshCommand", program.as_str())] {
            assert!(plain_git(&sparse, &["config", name, value]));
        }
        objects_come_later(&sparse, "d");

        let cases: [(&str, &std::path::Path, &[&str]); 6] = [
            ("a listing in the repository of the work folder", &own, &listing),
            ("a listing in a repository below it", &nested, &listing),
            ("a listing in a folder of such a repository", &own.join("deep"), &listing),
            ("the top folder of a repository", &nested, &["rev-parse", "--show-toplevel"]),
            ("a listing that needs an object of a remote", &fetched, &listing),
            ("a listing of a sparse index that needs an object of a remote", &sparse, &listing),
        ];
        for (name, folder, args) in cases {
            // git can fail where it may not fetch. Then the caller walks the folder itself.
            let _answer = git(folder, args);
            assert!(!marker.exists(), "{name}: the program of the repository ran");
        }
        let listed = String::from_utf8(git(&own, &listing).unwrap()).unwrap();
        assert!(listed.contains("top") && listed.contains("d/file"), "the listing is still whole: {listed}");
    }

    #[tokio::test]
    async fn a_child_keeps_printing_past_the_cap_and_the_run_keeps_the_cap() {
        // 4 MB on stdout and 1 MB on stderr, far more than the cap and than a pipe holds.
        let script = "head -c 4194304 /dev/zero | tr '\\0' x; head -c 1048576 /dev/zero | tr '\\0' y >&2; exit 4";
        let out = run(shell(script), None, Duration::from_secs(60), 1000).await.unwrap();
        assert_eq!((out.code, out.cut, out.timed_out), (Some(4), true, false));
        assert_eq!((out.stdout.len(), out.stderr.len()), (1000, 1000));
        let small = run(shell("printf abc"), None, Duration::from_secs(5), 3).await.unwrap();
        assert_eq!((small.stdout.as_str(), small.cut), ("abc", false), "exactly the cap is not cut");
    }

    #[tokio::test]
    async fn the_limit_stops_the_whole_group() {
        let dir = crate::testing::Folder::new();
        let marker = dir.join("pid");
        // The grandchild writes its pid, then would run on after its parent is stopped. It leaves a
        // word when it gets the signal to end, which comes before the one that no process can catch.
        let script = format!("bash -c 'trap \"echo term > {0}.term; exit\" TERM; echo $$ > {0}; sleep 30 & wait' & wait", marker.display());
        let out = run(shell(&script), None, Duration::from_millis(800), 1 << 20).await.unwrap();
        assert!(out.timed_out);
        assert!(all_end(&[std::fs::read_to_string(&marker).unwrap().trim().to_string()]), "the grandchild still runs");
        assert_eq!(std::fs::read_to_string(dir.join("pid.term")).unwrap_or_default().trim(), "term", "the group gets the chance to end by itself");
    }
}
