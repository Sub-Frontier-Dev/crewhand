//! The child processes of the harness, other than the commands of the bash tool: the hooks, the
//! command tools and the MCP servers over stdio.
//!
//! Each child runs in its own process group, so that a stop reaches the programs that it starts
//! too. A child that passes its time limit, or whose caller is dropped, is stopped with its group.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

static GROUPS: Mutex<Option<HashSet<i32>>> = Mutex::new(None);

/// The time between SIGTERM and SIGKILL, so that a script can clean up.
const GRACE: Duration = Duration::from_secs(3);

pub(crate) fn signal(group: i32, signal: i32) {
    if group > 1 {
        // SAFETY: kill takes two integers and touches no memory. The guard keeps `-group` away from 0
        // and -1, which would reach the group of the harness or every process.
        unsafe { libc::kill(-group, signal) };
    }
}

pub fn register(group: i32) {
    if group > 1 {
        crate::lock(&GROUPS).get_or_insert_with(HashSet::new).insert(group);
    }
}

pub fn unregister(group: i32) {
    if let Some(groups) = crate::lock(&GROUPS).as_mut() {
        groups.remove(&group);
    }
}

pub fn stop_all() {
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
pub struct Group {
    id: i32,
    done: bool,
}

impl Group {
    pub fn new(id: i32) -> Group {
        register(id);
        Group { id, done: false }
    }

    /// The child ended by itself: no stop at the drop.
    pub fn done(&mut self) {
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
pub struct Output {
    /// The exit code, or None after a signal or the time limit.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// The child printed more than the limit of `run` on stdout or stderr. The text ends there.
    pub cut: bool,
}

impl Output {
    pub fn success(&self) -> bool {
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
        kept.extend_from_slice(&chunk[..n.min(room)]);
        cut |= n > room;
    }
    (kept, cut)
}

pub async fn run(mut command: tokio::process::Command, input: Option<Vec<u8>>, limit: Duration, most: usize) -> std::io::Result<Output> {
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
                // A child that ends without reading its input is no error here.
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

    #[tokio::test]
    async fn a_child_keeps_printing_past_the_cap_and_the_run_keeps_the_cap() {
        // 64 MB on stdout and 1 MB on stderr, far more than the cap and than a pipe holds.
        let script = "head -c 67108864 /dev/zero | tr '\\0' x; head -c 1048576 /dev/zero | tr '\\0' y >&2; exit 4";
        let out = run(shell(script), None, Duration::from_secs(60), 1000).await.unwrap();
        assert_eq!((out.code, out.cut, out.timed_out), (Some(4), true, false));
        assert_eq!((out.stdout.len(), out.stderr.len()), (1000, 1000));
        let small = run(shell("printf abc"), None, Duration::from_secs(5), 3).await.unwrap();
        assert_eq!((small.stdout.as_str(), small.cut), ("abc", false), "exactly the cap is not cut");
    }

    #[tokio::test]
    async fn the_limit_stops_the_whole_group() {
        let marker = std::env::temp_dir().join(format!("crewhand-group-{}", uuid::Uuid::new_v4().simple()));
        // The grandchild writes its pid, then would run on after its parent is stopped.
        let script = format!("bash -c 'echo $$ > {}; sleep 30' & wait", marker.display());
        let out = run(shell(&script), None, Duration::from_millis(800), 1 << 20).await.unwrap();
        assert!(out.timed_out);
        std::thread::sleep(Duration::from_millis(300));
        let pid: i32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
        // SAFETY: signal 0 only checks that the process exists. It sends nothing.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the grandchild {pid} still runs");
        std::fs::remove_file(marker).unwrap();
    }
}
