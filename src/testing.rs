//! Helpers that the tests of the crate and of `tests/` share. It owns the rule for a script that
//! a test writes and then runs.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `text` as an executable script at `path`. A child process writes the file, so this
/// process never holds a handle of it open for writing. Tests run in threads, and a thread that
/// forks copies each open handle into its child until the child starts its program. A script
/// that such a child holds open for writing cannot start ("Text file busy").
pub(crate) fn script(path: &Path, text: &str) {
    let mut tee = Command::new("tee").arg(path).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().expect("tee starts");
    tee.stdin.take().expect("tee has a piped input").write_all(text.as_bytes()).expect("tee takes the text");
    assert!(tee.wait().expect("tee ends").success(), "tee could not write {}", path.display());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("the script becomes executable");
}
