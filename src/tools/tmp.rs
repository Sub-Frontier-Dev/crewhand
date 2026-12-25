//! One view of /tmp for the file tools and the commands. A sandbox runner can bind a folder of the
//! worker to /tmp for the commands. The file tools run outside the sandbox, so they map a path
//! under /tmp to that folder, and the results name it as /tmp again. Then `write` and bash see the
//! same files.
//!
//! The work folder and the `own_places` of the config stay where they are, because bash sees them
//! there. Without such a folder, a file tool refuses to write under /tmp when the commands run in
//! a sandbox. /var/tmp follows the same rule with its own folder.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;

use super::kind::{Builtin, Tool};
use crate::config::Sandbox;

#[derive(Clone, Debug, Default)]
pub struct TmpView {
    pub own: Option<PathBuf>,
    pub var_tmp: Option<PathBuf>,
    pub sandboxed: bool,
    /// Folders that the sandbox shows at their own place, also when they lie under /tmp.
    pub real: Vec<PathBuf>,
}

/// The path without `.` and `..`, by its words only. None if `..` leaves the root.
fn lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(name) => out.push(name),
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

impl TmpView {
    /// The view of the config: its folders of /tmp and /var/tmp, for a worker in `work` whose
    /// commands run in a sandbox or not. A folder that does not exist counts as none.
    pub fn from_config(sandbox: &Sandbox, sandboxed: bool, work: &Path) -> TmpView {
        let folder = |p: &Option<PathBuf>| p.as_ref().filter(|p| p.is_dir()).and_then(|p| p.canonicalize().ok());
        let mut real = vec![work.to_path_buf()];
        real.extend(sandbox.own_places.iter().filter(|p| p.is_absolute()).cloned());
        // The sandbox mounts its hidden and shown folders at their own place, also under /tmp or
        // /var/tmp. A hidden one stays there for the check of the view, not mapped past it.
        real.extend(sandbox.hidden.iter().chain(&sandbox.shown).filter(|p| p.is_absolute()).cloned());
        TmpView { own: folder(&sandbox.tmp_dir), var_tmp: folder(&sandbox.var_tmp_dir), sandboxed, real }
    }

    /// The places that the commands see elsewhere, and the folder of each: /var/tmp before
    /// /tmp, so that the longer name decides.
    fn places(&self) -> [(&'static str, Option<&PathBuf>); 2] {
        [("/var/tmp", self.var_tmp.as_ref()), ("/tmp", self.own.as_ref())]
    }

    /// The path that a file tool uses for a path of the model. A relative path, a path outside
    /// /tmp and /var/tmp, and a path in a folder of `real` stay as they are.
    pub fn map(&self, given: &str, writes: bool) -> Result<String> {
        let path = Path::new(given);
        if !path.is_absolute() {
            return Ok(given.to_string());
        }
        let Some(clean) = lexical(path) else { bail!("the path {given} leaves the root folder") };
        for (place, folder) in self.places() {
            let Ok(rest) = clean.strip_prefix(place) else {
                // A path like /tmp/../etc names a place outside /tmp: it must not reach the folder.
                if folder.is_some() && path.starts_with(place) {
                    bail!("the path {given} leaves {place}. Name the file without ..");
                }
                continue;
            };
            if self.real.iter().any(|real| clean.starts_with(real)) {
                return Ok(given.to_string());
            }
            return match folder {
                Some(folder) if rest.as_os_str().is_empty() => Ok(folder.display().to_string()),
                Some(folder) => Ok(folder.join(rest).display().to_string()),
                None if writes && self.sandboxed && place == "/tmp" => bail!(
                    "the commands of this worker have an empty /tmp of their own, so bash would not see a file that a file tool writes to {given}. Write it in the work folder."
                ),
                None if writes && self.sandboxed => bail!(
                    "the commands of this worker see {place} read-only, so a file that a file tool writes to {given} would be one that bash cannot change. Write it in the work folder."
                ),
                None => Ok(given.to_string()),
            };
        }
        Ok(given.to_string())
    }

    pub fn map_args(&self, tool: &Tool, args: &Value) -> Result<Value> {
        let Tool::Builtin(kind) = tool else { return Ok(args.clone()) };
        let (keys, writes): (&[&str], bool) = match kind {
            Builtin::Read => (&["file_path", "paths"], false),
            Builtin::ReadImage => (&["file_path"], false),
            Builtin::Write | Builtin::Edit => (&["file_path"], true),
            Builtin::Glob => (&["path"], false),
            Builtin::Grep => (&["path", "paths"], false),
            Builtin::Bash => (&["workdir"], false),
            Builtin::JobOutput
            | Builtin::JobKill
            | Builtin::JobList
            | Builtin::TodoWrite
            | Builtin::Skill
            | Builtin::WorkingDirectory
            | Builtin::ListMcpResources
            | Builtin::ListMcpResourceTemplates
            | Builtin::ReadMcpResource
            | Builtin::WaitAgent
            | Builtin::ListAgents
            | Builtin::SendMessage => return Ok(args.clone()),
        };
        let mut out = args.clone();
        for key in keys {
            match out.get_mut(*key) {
                Some(Value::String(text)) => *text = self.map(text, writes)?,
                Some(Value::Array(items)) => {
                    for item in items.iter_mut() {
                        if let Value::String(text) = item {
                            *text = self.map(text, writes)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// The places besides the work folder where both the file tools and the commands can write,
    /// by the rule of `map`: /tmp when both see the same one (an own folder, or no sandbox), and
    /// /var/tmp when it is mapped.
    pub fn writable_places(&self) -> Vec<&'static str> {
        let mut places = Vec::new();
        if self.own.is_some() || !self.sandboxed {
            places.push("/tmp");
        }
        if self.var_tmp.is_some() {
            places.push("/var/tmp");
        }
        places
    }

    pub fn show(&self, text: &str) -> String {
        // The folder of /var/tmp lies in the one of /tmp, so it goes first.
        let mut out = text.to_string();
        for (place, folder) in self.places() {
            if let Some(folder) = folder {
                out = replace_folder(&out, &folder.display().to_string(), place);
            }
        }
        out
    }
}

/// `text` with each `folder` that stands as a whole path replaced by `place`: one that ends there or
/// goes on with `/`, not a longer name such as FOLDER0 or FOLDER-old. A dot after it counts as the
/// end of a sentence unless a name goes on after the dot.
fn replace_folder(text: &str, folder: &str, place: &str) -> String {
    let name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(folder) {
        let mut next = after.chars();
        let whole = match next.next() {
            None => true,
            Some('.') => !next.next().is_some_and(name),
            Some(c) => !name(c),
        };
        out.push_str(before);
        out.push_str(if whole { place } else { folder });
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view() -> TmpView {
        TmpView {
            own: Some("/c/workers/tmp/coder-x.1".into()),
            var_tmp: Some("/c/workers/tmp/coder-x.1/.var-tmp".into()),
            sandboxed: true,
            real: vec!["/tmp/runs/wt/coder-x".into(), "/tmp/runs/task.md".into()],
        }
    }

    #[test]
    fn paths_under_tmp_go_to_the_own_folder() {
        let v = view();
        assert_eq!(v.map("/tmp", false).unwrap(), "/c/workers/tmp/coder-x.1");
        assert_eq!(v.map("/tmp/x", true).unwrap(), "/c/workers/tmp/coder-x.1/x");
        assert_eq!(v.map("/tmp/a/./b", false).unwrap(), "/c/workers/tmp/coder-x.1/a/b");
        assert_eq!(v.map("/tmpx/y", true).unwrap(), "/tmpx/y", "another folder that starts with tmp");
        assert_eq!(v.map("notes/tmp/x", true).unwrap(), "notes/tmp/x", "a relative path");
        assert_eq!(v.map("/home/u/x", true).unwrap(), "/home/u/x");
        assert!(v.map("/tmp/../etc/passwd", false).is_err(), "a .. that leaves /tmp");
        assert!(v.map("/tmp/../../x", false).is_err(), "a .. that leaves the root");
        assert_eq!(v.map("/tmp/runs/wt/coder-x/src/A.kt", true).unwrap(), "/tmp/runs/wt/coder-x/src/A.kt", "the work folder under /tmp stays");
        assert_eq!(v.map("/tmp/runs/task.md", false).unwrap(), "/tmp/runs/task.md", "a readable file of the sandbox stays");
        assert_eq!(v.show("<path>/c/workers/tmp/coder-x.1/x</path>"), "<path>/tmp/x</path>");
        // Only the whole folder is /tmp: a longer name that starts with it is another folder.
        for other in ["/c/workers/tmp/coder-x.10/notes.md", "/c/workers/tmp/coder-x.1-old/x", "/c/workers/tmp/coder-x.1_b"] {
            assert_eq!(v.show(other), other);
        }
        assert_eq!(v.show("in /c/workers/tmp/coder-x.1. Next"), "in /tmp. Next", "a folder at the end of a sentence");
        assert_eq!(v.show("\"/c/workers/tmp/coder-x.1\" and /c/workers/tmp/coder-x.1"), "\"/tmp\" and /tmp");
    }

    #[test]
    fn var_tmp_goes_to_its_folder_as_the_wrapper_binds_it() {
        let v = view();
        assert_eq!(v.map("/var/tmp", false).unwrap(), "/c/workers/tmp/coder-x.1/.var-tmp");
        assert_eq!(v.map("/var/tmp/img/a.tar", true).unwrap(), "/c/workers/tmp/coder-x.1/.var-tmp/img/a.tar");
        assert_eq!(v.map("/var/tmpx/a", true).unwrap(), "/var/tmpx/a");
        assert_eq!(v.map("/var/log/x", false).unwrap(), "/var/log/x");
        assert!(v.map("/var/tmp/../log/x", false).is_err(), "a .. that leaves /var/tmp");
        assert_eq!(v.show("/c/workers/tmp/coder-x.1/.var-tmp/a and /c/workers/tmp/coder-x.1/b"), "/var/tmp/a and /tmp/b");
        // Without the home folder hidden, the wrapper binds no /var/tmp, and the commands cannot
        // write it: a read stays as it is, a write gets the clear refusal.
        let open = TmpView { var_tmp: None, ..view() };
        assert_eq!(open.map("/var/tmp/a", false).unwrap(), "/var/tmp/a");
        assert!(open.map("/var/tmp/a", true).is_err());
    }

    #[test]
    fn the_config_names_the_folders_that_exist() {
        let root = std::env::temp_dir().join(format!("crewhand-tmp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("own")).unwrap();
        let root = root.canonicalize().unwrap();
        let sandbox =
            Sandbox { tmp_dir: Some(root.join("own")), var_tmp_dir: Some(root.join("missing")), own_places: vec!["/tmp/task.md".into(), "rel".into()], ..Sandbox::default() };
        let v = TmpView::from_config(&sandbox, true, Path::new("/w"));
        assert_eq!((v.own, v.var_tmp, v.real), (Some(root.join("own")), None, vec![PathBuf::from("/w"), PathBuf::from("/tmp/task.md")]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_folders_of_the_sandbox_view_stay_at_their_own_place() {
        let root = std::env::temp_dir().join(format!("crewhand-tmp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("own")).unwrap();
        std::fs::create_dir_all(root.join("vt")).unwrap();
        let root = root.canonicalize().unwrap();
        // A home folder under /var/tmp, as in a test setup: the sandbox hides it and shows a toolchain in it.
        let sandbox = Sandbox {
            tmp_dir: Some(root.join("own")),
            var_tmp_dir: Some(root.join("vt")),
            hidden: vec!["/var/tmp/x/home".into(), "/tmp/y".into()],
            shown: vec!["/var/tmp/x/home/.cargo/bin".into()],
            ..Sandbox::default()
        };
        let v = TmpView::from_config(&sandbox, true, Path::new("/w"));
        for (path, writes) in [("/var/tmp/x/home/.cargo/bin/cargo", false), ("/var/tmp/x/home/.ssh/key", false), ("/tmp/y/z", true)] {
            assert_eq!(v.map(path, writes).unwrap(), path, "the commands see {path} at its own place");
        }
        assert_eq!(v.map("/var/tmp/other", false).unwrap(), root.join("vt/other").display().to_string());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_writable_places_follow_the_mapping() {
        assert_eq!(view().writable_places(), ["/tmp", "/var/tmp"]);
        assert_eq!(TmpView { var_tmp: None, ..view() }.writable_places(), ["/tmp"]);
        assert!(TmpView { own: None, var_tmp: None, sandboxed: true, real: vec![] }.writable_places().is_empty());
        assert_eq!(TmpView::default().writable_places(), ["/tmp"], "without a sandbox, the /tmp of the computer");
    }

    #[test]
    fn without_an_own_folder_a_sandboxed_worker_does_not_write_to_tmp() {
        let v = TmpView { own: None, var_tmp: None, sandboxed: true, real: vec![] };
        assert!(v.map("/tmp/x", true).unwrap_err().to_string().contains("bash would not see"));
        assert_eq!(v.map("/tmp/x", false).unwrap(), "/tmp/x", "a read stays as it was");
        assert!(v.map("/var/tmp/x", true).is_err(), "the same rule for /var/tmp");
        let free = TmpView { own: None, var_tmp: None, sandboxed: false, real: vec![] };
        assert_eq!(free.map("/var/tmp/x", true).unwrap(), "/var/tmp/x");
        assert_eq!(free.map("/tmp/x", true).unwrap(), "/tmp/x", "without a sandbox both see the same /tmp");
    }

    #[test]
    fn the_paths_of_each_file_tool_are_mapped() {
        let v = view();
        let read = v.map_args(&Tool::parse("read").unwrap(), &json!({"paths": ["/tmp/a", "b"], "file_path": "/tmp/c"})).unwrap();
        assert_eq!(read, json!({"paths": ["/c/workers/tmp/coder-x.1/a", "b"], "file_path": "/c/workers/tmp/coder-x.1/c"}));
        let bash = v.map_args(&Tool::parse("bash").unwrap(), &json!({"command": "cat /tmp/a", "workdir": "/tmp"})).unwrap();
        assert_eq!(bash, json!({"command": "cat /tmp/a", "workdir": "/c/workers/tmp/coder-x.1"}), "the command itself runs in the sandbox");
        let web = json!({"url": "/tmp/a"});
        assert_eq!(v.map_args(&Tool::parse("mcp__web__web_fetch").unwrap(), &web).unwrap(), web);
    }

    #[test]
    fn a_path_key_that_the_call_leaves_out_stays_out() {
        // A hook reads the arguments as the model gave them, and a null in place of a missing key
        // is a value that the schema of the tool refuses.
        let v = view();
        for (tool, args, mapped) in [
            ("read", json!({"file_path": "/tmp/c"}), json!({"file_path": "/c/workers/tmp/coder-x.1/c"})),
            ("read", json!({"paths": ["/tmp/a"]}), json!({"paths": ["/c/workers/tmp/coder-x.1/a"]})),
            ("grep", json!({"pattern": "x"}), json!({"pattern": "x"})),
            ("grep", json!({"pattern": "x", "paths": ["/tmp/a", "src"]}), json!({"pattern": "x", "paths": ["/c/workers/tmp/coder-x.1/a", "src"]})),
            ("glob", json!({"pattern": "*.rs"}), json!({"pattern": "*.rs"})),
            ("bash", json!({"command": "ls"}), json!({"command": "ls"})),
        ] {
            assert_eq!(v.map_args(&Tool::parse(tool).unwrap(), &args).unwrap(), mapped, "{tool} {args}");
        }
    }
}
