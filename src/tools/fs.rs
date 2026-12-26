//! The file tools: `read`, `write`, `edit`, `glob` and `grep`. They run in the harness process,
//! outside the sandbox of the commands. So they hold its rules themselves: `may_write` for the
//! folders that they may change, and `View` for the folders that the sandbox hides, for each file
//! that they open, also on a walk. This module owns both rules.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const READ_LINES: usize = 2000;
const LINE_CHARS: usize = 2000;
const MOST_PATHS: usize = 200;
const READ_CHARS: usize = 100_000;
const FILE_BYTES: u64 = 32 << 20;
const WALK_FILES: usize = 200_000;

pub(super) fn head_bytes(text: &str, most: usize) -> &str {
    text.get(..text.floor_char_boundary(most)).unwrap_or(text)
}

/// The first FILE_BYTES of a regular file that the view shows, and whether the file is longer. A
/// FIFO, a device or a folder is refused, because a read of it could block or never end.
fn read_bounded(view: &View, path: &Path) -> Result<(Vec<u8>, bool)> {
    use std::io::Read;
    let file = open_shown(view, path)?;
    let meta = file.metadata().with_context(|| format!("cannot read \"{}\"", path.display()))?;
    if !meta.is_file() {
        bail!("cannot read \"{}\": not a regular file", path.display());
    }
    let mut bytes = Vec::new();
    (&file).take(FILE_BYTES).read_to_end(&mut bytes)?;
    Ok((bytes, meta.len() > FILE_BYTES))
}

/// Opens a file or a folder to read, and checks the real place of what it opened against the view.
/// The check comes after the open, from the kernel, so that a link that a command changes between
/// a check and the open cannot lead the tool into a hidden folder.
fn open_shown(view: &View, path: &Path) -> Result<std::fs::File> {
    let file = open_any(path)?;
    view.check_real(&real_of(&file)?, path)?;
    Ok(file)
}

/// Opens a file or a folder without a look at the view. It opens without waiting, so that a FIFO
/// does not block.
fn open_any(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("cannot read \"{}\": not found", path.display()),
        Err(e) => bail!("cannot read \"{}\": {e}", path.display()),
    }
}

/// Refuses a place that a search names but cannot search. An empty result would say that nothing
/// matches there.
pub(super) fn check_place(view: &View, path: &Path) -> Result<()> {
    let real = real_of(&open_any(path)?)?;
    // A walk can start in a hidden folder that holds a shown one, and it finds only the shown files.
    if view.shown.iter().any(|shown| shown.starts_with(&real)) { Ok(()) } else { view.check_real(&real, path) }
}

/// The text of a file that the view shows, up to FILE_BYTES, and whether the file is longer.
pub(super) fn text_of(view: &View, path: &Path) -> Result<(String, bool)> {
    let (bytes, longer) = read_bounded(view, path)?;
    if bytes.iter().take(8000).any(|b| *b == 0) {
        bail!("{} is a binary file", path.display());
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), longer))
}

fn real_of(file: &std::fs::File) -> Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).context("cannot find the real place of an open file")
}

pub fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
}

fn path_arg<'a>(args: &'a Value, tool: &str) -> Result<&'a str> {
    args["file_path"].as_str().with_context(|| format!("{tool} needs file_path"))
}

/// `read`: one file with `file_path`, or several with `paths`. The whole answer stays below
/// READ_CHARS, and a cut says where to go on. Without `limit` or `whole`, each file gives the lines
/// of its first `budget` bytes, if `budget` is not 0 (`tool_output.read_bytes`). A call for several
/// files stays below `call_budget` characters, if that is not 0 (`tool_output.read_call_bytes`).
pub fn read(cwd: &Path, view: &View, args: &Value, budget: usize, call_budget: usize) -> Result<String> {
    let mut paths: Vec<String> = args["paths"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect();
    if let Some(one) = args["file_path"].as_str() {
        paths.insert(0, one.to_string());
    }
    if paths.is_empty() {
        bail!("read needs file_path or paths");
    }
    let single = paths.len() == 1;
    // offset and limit belong to file_path. The files of paths are read from their start.
    let has_one = args["file_path"].is_string();
    let budget = (budget > 0 && args["whole"].as_bool() != Some(true)).then_some(budget);
    let most = if call_budget > 0 && !single { call_budget.min(READ_CHARS) } else { READ_CHARS };
    let mut out = String::new();
    for (n, path) in paths.iter().enumerate() {
        let part = match read_one(cwd, view, path, if n == 0 && has_one { args } else { &Value::Null }, budget) {
            Ok(text) => text,
            Err(e) if single => return Err(e),
            Err(e) => format!("<path>{path}</path>\n<error>{e:#}</error>"),
        };
        let room = most.saturating_sub(out.chars().count());
        if part.chars().count() > room {
            let kept: String = part.chars().take(room).collect();
            let cut_line = kept.lines().count();
            out.push_str(&kept);
            out.push_str(&format!("\n[cut: the answer reached {most} characters near line {cut_line} of this file. Read the rest with offset and limit"));
            if n + 1 < paths.len() {
                out.push_str(&format!(", and these files in another call: {}", paths.get(n + 1..).unwrap_or_default().join(", ")));
            }
            out.push(']');
            break;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&part);
    }
    Ok(out)
}

fn list_folder(view: &View, path: &Path) -> Result<String> {
    // The names come from the folder that was opened and checked, not from the path again.
    let folder = open_shown(view, path)?;
    let opened = PathBuf::from(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&folder)));
    let mut names: Vec<String> = std::fs::read_dir(&opened)?
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() { format!("{name}/") } else { name }
        })
        .collect();
    names.sort();
    Ok(format!("<path>{}</path>\n<type>directory</type>\n<entries>\n{}\n</entries>", path.display(), names.join("\n")))
}

fn read_one(cwd: &Path, view: &View, given: &str, args: &Value, budget: Option<usize>) -> Result<String> {
    let path = resolve(cwd, given);
    if path.is_dir() {
        return list_folder(view, &path);
    }
    let (text, longer) = text_of(view, &path)?;
    let offset = args["offset"].as_f64().map_or(1, |o| usize::try_from(crate::whole(o).max(1)).unwrap_or(usize::MAX));
    let limit = args["limit"].as_f64().map(|l| usize::try_from(crate::whole(l).max(1)).unwrap_or(usize::MAX));
    // A limit of the call is a choice of the agent, so only a read without one has the budget.
    let budget = budget.filter(|_| limit.is_none());
    let lines: Vec<&str> = text.lines().collect();
    let mut out = format!("<path>{}</path>\n<type>file</type>\n<content>\n", path.display());
    let end = (offset - 1).saturating_add(limit.unwrap_or(READ_LINES)).min(lines.len());
    let (mut used, mut last) = (0, offset - 1);
    for (n, line) in lines.iter().enumerate().take(end).skip(offset - 1) {
        let shown: String = line.chars().take(LINE_CHARS).collect();
        let more = if line.chars().count() > LINE_CHARS { " [line cut]" } else { "" };
        let entry = format!("{}: {shown}{more}\n", n + 1);
        if budget.is_some_and(|b| used + entry.len() > b) && n + 1 > offset {
            break;
        }
        used += entry.len();
        out.push_str(&entry);
        last = n + 1;
    }
    if lines.is_empty() {
        out.push_str("(empty file)\n");
    } else if offset > lines.len() {
        out.push_str(&format!("(offset {offset} is past the end: the file has {} lines)\n", lines.len()));
    } else if let Some(budget) = budget.filter(|_| last < end) {
        out.push_str(&format!(
            "(lines {offset}-{last} of {}: a read without limit gives {budget} bytes of a file. Search it for what you need and read those lines with offset and limit, or read on with offset={}. Set whole only when you need every line)\n",
            lines.len(),
            last + 1
        ));
    } else if end < lines.len() {
        out.push_str(&format!("(lines {offset}-{end} of {}. Read on with offset={})\n", lines.len(), end + 1));
    } else {
        out.push_str(&format!("(end of file, {} lines)\n", lines.len()));
    }
    if longer {
        out.push_str(&format!("(only the first {} MB of the file were read. Use grep for the rest)\n", FILE_BYTES >> 20));
    }
    out.push_str("</content>");
    Ok(out)
}

/// The most links that `resolved` follows: a loop of links has no end.
const MOST_LINKS: usize = 40;

/// The real place of a full path: each link resolved, also a link to a file that does not exist
/// yet, which a write would create at its target. The part that does not exist stays as written.
/// None after MOST_LINKS links, so that a check that needs the place fails closed.
pub fn resolved(path: &Path) -> Option<PathBuf> {
    use std::collections::VecDeque;
    use std::path::Component;
    let mut parts: VecDeque<std::ffi::OsString> = path.components().filter(|c| *c != Component::RootDir).map(|c| c.as_os_str().to_os_string()).collect();
    let mut out = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = parts.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&part);
        let target = std::fs::symlink_metadata(&next).ok().filter(|m| m.file_type().is_symlink()).and_then(|_| std::fs::read_link(&next).ok());
        match target {
            Some(_) if links == MOST_LINKS => return None,
            Some(target) => {
                links += 1;
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                for part in target.components().rev().filter(|c| *c != Component::RootDir) {
                    parts.push_front(part.as_os_str().to_os_string());
                }
            }
            None => out = next,
        }
    }
    Some(out)
}

/// The folders that the sandbox of the commands hides from the file tools too, and the folders in
/// them that come back (`sandbox.hidden` and `sandbox.shown`). A path counts by its real place
/// (`resolved`), so that no link leads a tool into a hidden folder.
#[derive(Debug, Default, Clone)]
pub struct View {
    hidden: Vec<PathBuf>,
    shown: Vec<PathBuf>,
}

impl View {
    pub fn new(hidden: &[PathBuf], shown: &[PathBuf]) -> View {
        let real = |list: &[PathBuf]| list.iter().map(|p| resolved(p).unwrap_or_else(|| p.clone())).collect();
        View { hidden: real(hidden), shown: real(shown) }
    }

    /// The view of the sandbox of a config. The folders that the commands see as /tmp and
    /// /var/tmp are shown too: the file tools map /tmp to them, so a kept output or a file that a
    /// command wrote there must open, also when they lie in a hidden folder.
    pub fn of(sandbox: &crate::config::Sandbox) -> View {
        let shown: Vec<PathBuf> = sandbox.shown.iter().chain(&sandbox.tmp_dir).chain(&sandbox.var_tmp_dir).cloned().collect();
        View::new(&sandbox.hidden, &shown)
    }

    pub fn shows(&self, path: &Path) -> bool {
        self.hidden.is_empty() || resolved(path).is_some_and(|real| self.shows_real(&real))
    }

    /// True for a real place that no hidden folder holds, or that a shown folder holds deeper in
    /// it than any hidden one, such as the work folder in the hidden home folder. A hidden folder
    /// in a shown one stays hidden, and on a tie the place is hidden.
    fn shows_real(&self, real: &Path) -> bool {
        let depth = |list: &[PathBuf]| list.iter().filter(|p| real.starts_with(p)).map(|p| p.components().count()).max();
        match (depth(&self.hidden), depth(&self.shown)) {
            (None, _) => true,
            (Some(hidden), Some(shown)) => shown > hidden,
            (Some(_), None) => false,
        }
    }

    fn may_enter(&self, path: &Path) -> bool {
        self.hidden.is_empty() || resolved(path).is_some_and(|real| self.shows_real(&real) || self.shown.iter().any(|s| s.starts_with(&real)))
    }

    fn check_real(&self, real: &Path, path: &Path) -> Result<()> {
        if self.hidden.is_empty() || self.shows_real(real) { Ok(()) } else { bail!("the sandbox hides {}", path.display()) }
    }
}

/// Where the file tools may write: the work folder, and the /tmp of the commands. With an own
/// /tmp of the worker (tmp), that folder is the /tmp, and the /tmp of the computer is not
/// writable, because the commands do not see it. Without one, the /tmp of the computer is.
pub struct Places<'a> {
    pub work: &'a Path,
    pub tmp: Option<&'a Path>,
    pub writable: bool,
    pub view: &'a View,
}

/// The file tools run outside the sandbox of the commands, so they hold its rule for writes: in
/// the mode workspace-write, only the work folder and the temporary folders are writable, and in
/// the mode read-only nothing is, and never a folder that the sandbox hides.
pub fn may_write(path: &Path, places: &Places) -> Result<()> {
    if !places.writable {
        bail!("this session is read-only, so the file tools cannot write {}", path.display());
    }
    match resolved(path) {
        Some(real) => may_write_real(&real, path, places),
        None => bail!("the sandbox does not allow a write to {}: it lies behind too many links", path.display()),
    }
}

fn may_write_real(real: &Path, path: &Path, places: &Places) -> Result<()> {
    places.view.check_real(real, path)?;
    let mut roots = vec![places.work.to_path_buf()];
    match places.tmp {
        Some(own) => roots.push(own.to_path_buf()),
        None => {
            roots.push(PathBuf::from("/tmp"));
            if let Ok(tmp) = std::env::var("TMPDIR") {
                roots.push(PathBuf::from(tmp));
            }
        }
    }
    if roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| real.starts_with(r)) {
        return Ok(());
    }
    bail!("the sandbox does not allow a write to {}. Only the work folder {} and /tmp are writable.", path.display(), places.work.display())
}

/// Opens the file `path` to write it whole, created if it is new. The rule of `may_write` holds
/// for the real place of its folder, which is opened first, and the file is opened in that folder
/// without a link at its end. So a link that a command changes between the check and the open
/// cannot lead the write elsewhere.
fn open_to_write(path: &Path, places: &Places) -> Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { bail!("cannot write {}: no file name", path.display()) };
    let folder = std::fs::File::open(parent).with_context(|| format!("cannot open the folder of {}", path.display()))?;
    may_write_real(&real_of(&folder)?.join(name), path, places)?;
    let name = std::ffi::CString::new(name.as_bytes()).context("a file name with a zero byte")?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `folder` is an open descriptor that lives past the call, and `name` is a C string with
    // no zero byte inside. The mode argument is passed because of O_CREAT. openat returns a new
    // descriptor or -1.
    let fd = unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), flags, 0o666) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ELOOP) {
            bail!("cannot write {}: it is a link. Write the file that it names instead.", path.display());
        }
        return Err(error).with_context(|| format!("cannot write {}", path.display()));
    }
    // SAFETY: `fd` is not negative, was just returned by openat and is owned by no other object, so
    // the `File` may close it.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

pub fn write(cwd: &Path, places: &Places, args: &Value) -> Result<String> {
    let path = resolve(cwd, path_arg(args, "write")?);
    may_write(&path, places)?;
    let content = args["content"].as_str().context("write needs content")?;
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::io::Write::write_all(&mut open_to_write(&path, places)?, content.as_bytes()).with_context(|| format!("cannot write {}", path.display()))?;
    let what = if existed { "Updated file" } else { "Created file" };
    Ok(format!("<path>{}</path>\n<type>file</type>\n<content>\n{what}\n</content>", path.display()))
}

pub fn edit(cwd: &Path, places: &Places, args: &Value) -> Result<String> {
    let path = resolve(cwd, path_arg(args, "edit")?);
    may_write(&path, places)?;
    let old = args["old_string"].as_str().context("edit needs old_string")?;
    let new = args["new_string"].as_str().context("edit needs new_string")?;
    let (bytes, longer) = read_bounded(places.view, &path)?;
    if longer {
        bail!("{} is larger than {} MB, too large to edit", path.display(), FILE_BYTES >> 20);
    }
    let text = String::from_utf8(bytes).with_context(|| format!("{} is no text", path.display()))?;
    if old.is_empty() {
        bail!("old_string is empty. Use write to create a file.");
    }
    if old == new {
        bail!("old_string and new_string are the same");
    }
    let count = text.matches(old).count();
    let all = args["replace_all"].as_bool() == Some(true);
    let changed = match count {
        0 => bail!("old_string was not found in \"{}\". Read the file again and copy the text exactly.", path.display()),
        1 => text.replacen(old, new, 1),
        _ if all => text.replace(old, new),
        n => bail!("old_string occurs {n} times in \"{}\". Add lines around it so that it is unique, or set replace_all.", path.display()),
    };
    std::io::Write::write_all(&mut open_to_write(&path, places)?, changed.as_bytes()).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(format!("The file {} has been updated successfully.", path.display()))
}

/// The files below a folder, in the order of their paths: those that git does not ignore, or all files
/// outside a repository. A folder that git ignores as a whole lists nothing in git, so all its files count:
/// the model searches there on purpose. A file that the view hides is left out, also one that a link
/// leads to. At most WALK_FILES; the flag says that the walk stopped there.
pub(super) fn files_below(root: &Path, view: &View) -> (Vec<PathBuf>, bool) {
    if let Some(listed) = crate::process::git(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"]) {
        let mut all: Vec<PathBuf> = listed.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| PathBuf::from(String::from_utf8_lossy(p).as_ref())).collect();
        if !all.is_empty() {
            // git lists the tracked files before the untracked ones. Paths sort by their parts, as the walk below.
            all.sort_unstable();
            // The hidden files go before the cap, so that they take no place of a visible one.
            let shown: Vec<PathBuf> = all.into_iter().map(|p| root.join(p)).filter(|p| p.is_file() && view.shows(p)).collect();
            let cut = shown.len() > WALK_FILES;
            return (shown.into_iter().take(WALK_FILES).collect(), cut);
        }
    }
    // The order of a folder on disk differs between file systems, and it decides which files a cut keeps.
    // Sorted by name in each folder, the walk gives the paths in the order of their parts.
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_type().is_dir() || (e.file_name() != ".git" && view.may_enter(e.path())))
        .flatten()
        .filter(|e| e.file_type().is_file() && view.shows(e.path()))
        .map(|e| e.into_path())
        .take(WALK_FILES + 1)
        .collect();
    let cut = files.len() > WALK_FILES;
    files.truncate(WALK_FILES);
    (files, cut)
}

pub(super) fn walk_note(cut: bool) -> String {
    if cut { format!("\n\n[cut: the search stopped after {WALK_FILES} files. Search a smaller folder with path.]") } else { String::new() }
}

fn base(cwd: &Path, args: &Value) -> PathBuf {
    args["path"].as_str().map_or_else(|| cwd.to_path_buf(), |p| resolve(cwd, p))
}

pub fn glob(cwd: &Path, view: &View, args: &Value) -> Result<String> {
    let pattern = args["pattern"].as_str().context("glob needs pattern")?;
    let root = base(cwd, args);
    check_place(view, &root)?;
    if !root.is_dir() {
        bail!("{} is a file, not a folder", root.display());
    }
    // A pattern without a separator matches the name of a file at any depth.
    let full = if pattern.contains('/') { pattern.to_string() } else { format!("**/{pattern}") };
    let matcher = globset::GlobBuilder::new(&full).literal_separator(true).build()?.compile_matcher();
    let (files, walk_cut) = files_below(&root, view);
    let mut found: Vec<(std::time::SystemTime, String)> = files
        .into_iter()
        .filter_map(|p| {
            let relative = p.strip_prefix(&root).ok()?.to_string_lossy().to_string();
            matcher.is_match(&relative).then(|| (p.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), relative))
        })
        .collect();
    if found.is_empty() {
        return Ok(format!("No files found{}", walk_note(walk_cut)));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = found.len();
    let out: Vec<String> = found.into_iter().take(MOST_PATHS).map(|(_, p)| p).collect();
    if total > out.len() {
        return Ok(format!(
            "{}\n\n[cut: showing the {} newest of {total} files. Narrow the pattern or the path to see the others.]{}",
            out.join("\n"),
            out.len(),
            walk_note(walk_cut)
        ));
    }
    Ok(format!("{}{}", out.join("\n"), walk_note(walk_cut)))
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() > 12 && bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// The largest image that read_image sends, so that one image cannot fill the context.
const IMAGE_BYTES: usize = 5_000_000;

pub fn read_image(cwd: &Path, view: &View, args: &Value) -> Result<(String, String)> {
    use base64::Engine;
    let path = resolve(cwd, path_arg(args, "read_image")?);
    let (bytes, longer) = read_bounded(view, &path)?;
    if longer || bytes.len() > IMAGE_BYTES {
        bail!("\"{}\" has more than {IMAGE_BYTES} bytes. Make a smaller copy first.", path.display());
    }
    let Some(kind) = image_type(&bytes) else { bail!("\"{}\" is not a PNG, JPEG, WebP or GIF image", path.display()) };
    let url = format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));
    Ok((format!("The image {} ({kind}, {} bytes) follows in the next message.", path.display(), bytes.len()), url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::grep::grep;
    use serde_json::json;

    fn folder() -> PathBuf {
        folder_in(&std::env::temp_dir())
    }

    fn folder_in(base: &Path) -> PathBuf {
        let dir = base.join(format!("crewhand-fs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("src/a.kt"), "class A\nfun a() = 1\n").unwrap();
        std::fs::write(dir.join("src/deep/b.kt"), "class B\n").unwrap();
        std::fs::write(dir.join("notes.md"), "one\ntwo\nthree\n").unwrap();
        dir
    }

    #[test]
    fn a_read_of_several_files_stays_below_the_budget_of_a_call() {
        let dir = folder();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(name), "0123456789\n".repeat(100)).unwrap();
        }
        let all = read(&dir, &View::default(), &json!({"paths": ["a.txt", "b.txt", "c.txt"]}), 0, 0).unwrap();
        assert!(all.contains("c.txt</path>") && !all.contains("[cut:"), "without a budget the call gives all files");
        let cut = read(&dir, &View::default(), &json!({"paths": ["a.txt", "b.txt", "c.txt"]}), 0, 2000).unwrap();
        assert!(cut.chars().count() < 2200 && cut.contains("[cut: the answer reached 2000 characters") && cut.ends_with("and these files in another call: c.txt]"), "{cut}");
        let one = read(&dir, &View::default(), &json!({"file_path": "a.txt"}), 0, 500).unwrap();
        assert!(!one.contains("[cut:"), "the budget of a call is for several files");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_shows_numbered_lines_and_where_to_go_on() {
        let dir = folder();
        let out = read(&dir, &View::default(), &json!({"file_path": "notes.md", "offset": 2, "limit": 1}), 0, 0).unwrap();
        assert!(out.contains("<content>\n2: two\n(lines 2-2 of 3. Read on with offset=3)\n</content>"), "{out}");
        let many = read(&dir, &View::default(), &json!({"paths": ["notes.md", "src/a.kt", "missing.txt"]}), 0, 0).unwrap();
        assert!(many.contains("3: three\n(end of file, 3 lines)") && many.contains("2: fun a() = 1"), "{many}");
        assert!(many.contains("<error>cannot read") && many.contains("not found"), "a missing file among others");
        assert!(read(&dir, &View::default(), &json!({"file_path": "missing.txt"}), 0, 0).is_err());
        let fifo = dir.join("fifo");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let refused = read(&dir, &View::default(), &json!({"file_path": "fifo"}), 0, 0).unwrap_err().to_string();
        assert!(refused.contains("not a regular file"), "a FIFO would block the read: {refused}");
        assert!(read(&dir, &View::default(), &json!({"file_path": "/dev/zero"}), 0, 0).unwrap_err().to_string().contains("not a regular file"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_read_without_limit_gives_the_lines_of_its_budget_and_says_how_to_go_on() {
        let dir = folder();
        let long: String = (1..=500).map(|n| format!("line number {n}\n")).collect();
        std::fs::write(dir.join("long.txt"), &long).unwrap();
        let read_with = |args: Value, budget| read(&dir, &View::default(), &args, budget, 0).unwrap();
        // The budget counts the numbered lines that the model gets, and a line is never split.
        let part = read_with(json!({"file_path": "long.txt"}), 200);
        let shown = part.lines().filter(|l| l.contains(": line number")).count();
        assert!((10..=15).contains(&shown) && part.contains(&format!("{shown}: line number {shown}\n")), "{part}");
        assert!(part.contains(&format!("(lines 1-{shown} of 500: a read without limit gives 200 bytes")) && part.contains(&format!("read on with offset={}", shown + 1)), "{part}");
        assert!(part.contains("Set whole only when you need every line"), "{part}");
        let on = read_with(json!({"file_path": "long.txt", "offset": 400}), 200);
        assert!(on.contains("400: line number 400") && on.contains("(lines 400-"), "{on}");
        let limited = read_with(json!({"file_path": "long.txt", "limit": 300}), 200);
        assert!(limited.contains("300: line number 300") && limited.contains("(lines 1-300 of 500. Read on with offset=301)"), "{limited}");
        for whole in [read_with(json!({"file_path": "long.txt", "whole": true}), 200), read_with(json!({"file_path": "long.txt"}), 0)] {
            assert!(whole.contains("500: line number 500\n(end of file, 500 lines)"), "{whole}");
        }
        let many = read_with(json!({"paths": ["long.txt", "notes.md"]}), 200);
        assert!(many.contains("of 500: a read without limit") && many.contains("3: three\n(end of file, 3 lines)"), "{many}");
        // A first line longer than the budget still comes, so a read always moves on.
        std::fs::write(dir.join("wide.txt"), format!("{}\nshort\n", "x".repeat(500))).unwrap();
        let wide = read_with(json!({"file_path": "wide.txt"}), 200);
        assert!(wide.contains("1: xxx") && wide.contains("(lines 1-1 of 2"), "{wide}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn edit_needs_one_match_unless_all() {
        let dir = folder();
        std::fs::write(dir.join("x.txt"), "a a").unwrap();
        assert!(
            edit(&dir, &Places { view: &View::default(), work: &dir, tmp: None, writable: true }, &json!({"file_path": "x.txt", "old_string": "a", "new_string": "b"})).is_err()
        );
        edit(
            &dir,
            &Places { view: &View::default(), work: &dir, tmp: None, writable: true },
            &json!({"file_path": "x.txt", "old_string": "a", "new_string": "b", "replace_all": true}),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("x.txt")).unwrap(), "b b");
        assert!(
            edit(&dir, &Places { view: &View::default(), work: &dir, tmp: None, writable: true }, &json!({"file_path": "x.txt", "old_string": "zzz", "new_string": "b"})).is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_view_of_a_sandbox_shows_the_folders_that_its_commands_see_as_tmp() {
        let root = folder();
        let home = root.join("home");
        let (room, other) = (home.join(".cache/scratchcrew/rooms/w-1"), home.join(".cache/scratchcrew/rooms/w-2"));
        for place in [room.join("tmp/crewhand-out"), room.join("var-tmp"), other.join("tmp"), home.join(".ssh")] {
            std::fs::create_dir_all(&place).unwrap();
        }
        std::fs::write(room.join("tmp/crewhand-out/out-0001.txt"), "kept output\n").unwrap();
        let sandbox =
            crate::config::Sandbox { hidden: vec![home.clone()], tmp_dir: Some(room.join("tmp")), var_tmp_dir: Some(room.join("var-tmp")), ..crate::config::Sandbox::default() };
        let view = View::of(&sandbox);
        assert!(view.shows(&room.join("tmp/crewhand-out/out-0001.txt")), "a kept output of the worker");
        assert!(view.shows(&room.join("var-tmp/image.tar")));
        assert!(!view.shows(&other.join("tmp/x")) && !view.shows(&home.join(".ssh/id")), "the rest of the hidden folder stays hidden");
        std::os::unix::fs::symlink(home.join(".ssh"), room.join("tmp/keys")).unwrap();
        assert!(!view.shows(&room.join("tmp/keys/id")), "a link from the /tmp of the worker into the hidden folder");
        let reader = View::of(&crate::config::Sandbox { tmp_dir: None, var_tmp_dir: None, ..sandbox });
        assert!(!reader.shows(&room.join("tmp/crewhand-out/out-0001.txt")), "without an own /tmp nothing changes");
    }

    #[test]
    fn the_file_tools_keep_out_of_hidden_folders_also_through_links_and_walks() {
        let root = folder();
        let (home, work) = (root.join("home"), root.join("home/work"));
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id"), "SECRET-KEY\n").unwrap();
        std::fs::write(work.join("a.txt"), "plain\n").unwrap();
        let view = View::new(std::slice::from_ref(&home), std::slice::from_ref(&work));
        // An own /tmp, so that the /tmp of the computer, where this test runs, is not writable.
        let own = root.join("own-tmp");
        std::fs::create_dir_all(&own).unwrap();
        let places = |view| Places { work: &work, tmp: Some(&own), writable: true, view };
        // A link in the work folder to a hidden file: read refuses it, and a walk skips it.
        std::os::unix::fs::symlink(ssh.join("id"), work.join("link")).unwrap();
        assert!(format!("{:#}", read(&work, &view, &json!({"file_path": "link"}), 0, 0).unwrap_err()).contains("hides"));
        assert_eq!(grep(&work, &view, &json!({"pattern": "SECRET"})).unwrap(), "No matches found");
        assert_eq!(grep(&work, &view, &json!({"pattern": "SECRET", "path": root.to_str().unwrap()})).unwrap(), "No matches found");
        assert_eq!(glob(&work, &view, &json!({"pattern": "id", "path": root.to_str().unwrap()})).unwrap(), "No files found");
        // A link to a file in the hidden folder that does not exist yet: no write creates it.
        std::os::unix::fs::symlink(ssh.join("authorized_keys"), work.join("dangling")).unwrap();
        assert!(write(&work, &places(&view), &json!({"file_path": "dangling", "content": "key"})).is_err());
        assert!(!ssh.join("authorized_keys").exists());
        // Without a view, a dangling link still leads no write out of the work folder.
        std::os::unix::fs::symlink(root.join("outside.txt"), work.join("out")).unwrap();
        assert!(write(&work, &places(&View::default()), &json!({"file_path": "out", "content": "x"})).is_err());
        assert!(!root.join("outside.txt").exists());
        // The shown folder stays open, and a chain of links resolves to its end.
        assert!(read(&work, &view, &json!({"file_path": "a.txt"}), 0, 0).unwrap().contains("plain"));
        std::os::unix::fs::symlink(work.join("link"), work.join("link2")).unwrap();
        assert_eq!(resolved(&work.join("link2")), Some(ssh.join("id")));
        assert!(grep(&work, &view, &json!({"pattern": "plain", "path": root.to_str().unwrap()})).unwrap().contains("a.txt"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_search_names_a_hidden_place_and_goes_through_one_that_holds_a_shown_folder() {
        let root = folder();
        let (home, work) = (root.join("home"), root.join("home/work"));
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(home.join(".ssh/id.txt"), "plain key\n").unwrap();
        std::fs::write(work.join("a.txt"), "plain\n").unwrap();
        let view = View::new(std::slice::from_ref(&home), std::slice::from_ref(&work));
        let find = |path: &str| glob(&work, &view, &json!({"pattern": "*.txt", "path": path})).map_err(|e| format!("{e:#}"));
        let search = |path: &str| grep(&work, &view, &json!({"pattern": "plain", "path": path, "output": "files"})).map_err(|e| format!("{e:#}"));
        for hidden in ["../.ssh", "../.ssh/id.txt"] {
            assert!(find(hidden).unwrap_err().contains("hides"), "{hidden}");
            assert!(search(hidden).unwrap_err().contains("hides"), "{hidden}");
        }
        for above in ["..", home.to_str().unwrap()] {
            assert_eq!(find(above).unwrap(), "work/a.txt");
            assert_eq!(search(above).unwrap(), "1 match in 1 file:\n\nwork/a.txt: 1");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_write_goes_through_no_link_and_the_deepest_folder_of_the_view_decides() {
        let root = folder();
        let (home, work) = (root.join("home"), root.join("home/work"));
        let (ssh, secrets) = (home.join(".ssh"), work.join(".secrets"));
        for dir in [&ssh, &secrets] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(secrets.join("token"), "TOKEN\n").unwrap();
        let view = View::new(&[home.clone(), secrets.clone()], std::slice::from_ref(&work));
        let own = root.join("own-tmp");
        std::fs::create_dir_all(&own).unwrap();
        let places = Places { work: &work, tmp: Some(&own), writable: true, view: &view };
        // A link at the end of the path is not written through, also to a file of the work folder.
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        std::os::unix::fs::symlink(work.join("a.txt"), work.join("to-a")).unwrap();
        let refused = write(&work, &places, &json!({"file_path": "to-a", "content": "x"})).unwrap_err();
        assert!(format!("{refused:#}").contains("is a link"), "{refused:#}");
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "a\n");
        // A folder that is a link into the hidden folder: its real place decides.
        std::os::unix::fs::symlink(&ssh, work.join("dir")).unwrap();
        assert!(write(&work, &places, &json!({"file_path": "dir/authorized_keys", "content": "key"})).is_err());
        assert!(!ssh.join("authorized_keys").exists());
        // A hidden folder in a shown one stays hidden.
        assert!(read(&work, &view, &json!({"file_path": ".secrets/token"}), 0, 0).is_err());
        assert!(!view.shows(&secrets.join("token")) && view.shows(&work.join("a.txt")));
        // A chain of more links than resolved follows counts as hidden, and is no place to write.
        let mut target = work.join("a.txt");
        for n in 0..=MOST_LINKS {
            let link = work.join(format!("l{n}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            target = link;
        }
        assert_eq!(resolved(&target), None);
        assert!(!view.shows(&target) && may_write(&target, &places).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_read_takes_an_offset_and_a_limit_of_any_size() {
        let dir = folder_in(&std::env::temp_dir());
        let part = |offset: f64, limit: Option<f64>| read(&dir, &View::default(), &serde_json::json!({"file_path": "notes.md", "offset": offset, "limit": limit}), 0, 0).unwrap();
        let rest = part(2.0, Some(1e30));
        assert!(rest.contains("\n2: two\n3: three\n") && !rest.contains("1: one"), "{rest}");
        for (offset, limit) in [(1e30, None), (1e30, Some(1.0)), (1e30, Some(1e30)), (4.0, Some(1e30))] {
            assert!(part(offset, limit).contains("is past the end: the file has 3 lines"), "{offset} {limit:?}");
        }
        assert!(part(-5.0, Some(-5.0)).contains("\n1: one\n(lines 1-1 of 3."), "the first line at least");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn glob_names_a_folder_that_it_cannot_search() {
        let dir = folder_in(&std::env::temp_dir());
        std::fs::write(dir.join("a.txt"), "x\n").unwrap();
        std::fs::create_dir(dir.join("empty")).unwrap();
        let find = |path: &str| glob(&dir, &View::default(), &serde_json::json!({"pattern": "*.txt", "path": path})).map_err(|e| format!("{e:#}"));
        assert!(find("gone").unwrap_err().contains("not found"));
        assert!(find("a.txt/below").unwrap_err().contains("cannot read"));
        assert!(find("a.txt").unwrap_err().contains("is a file, not a folder"));
        assert_eq!(find("empty").unwrap(), "No files found");
        assert!(find(".").unwrap().contains("a.txt"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writes_stay_in_the_work_folder_and_tmp() {
        let dir = folder_in(&Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
        let work = dir.join("src");
        let places = Places { view: &View::default(), work: &work, tmp: None, writable: true };
        let ok = |p: &str| may_write(&resolve(&work, p), &places).is_ok();
        assert!(ok("new/file.kt") && ok("a.kt") && ok("/tmp/x/y.txt"));
        assert!(!ok("../notes.md"), "a parent folder");
        assert!(!ok("/etc/passwd") && !ok("new/../../notes.md"));
        std::os::unix::fs::symlink(&dir, work.join("out")).unwrap();
        assert!(!ok("out/notes.md"), "a link that leads out");
        assert!(may_write(&resolve(&work, "a.kt"), &Places { writable: false, ..places }).is_err(), "a read-only session");
        // With an own /tmp of the worker, that folder is writable and the /tmp of the computer is not.
        let own = dir.join("own-tmp");
        std::fs::create_dir_all(&own).unwrap();
        let with_own = Places { view: &View::default(), work: &work, tmp: Some(&own), writable: true };
        assert!(may_write(&own.join("x/y.txt"), &with_own).is_ok());
        assert!(may_write(Path::new("/tmp/crewhand-not-own.txt"), &with_own).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn glob_and_grep_find_at_any_depth() {
        let dir = folder();
        let found = glob(&dir, &View::default(), &json!({"pattern": "*.kt"})).unwrap();
        assert!(found.contains("src/a.kt") && found.contains("src/deep/b.kt"), "{found}");
        assert_eq!(glob(&dir, &View::default(), &json!({"pattern": "src/*.kt"})).unwrap(), "src/a.kt");
        let long = format!("needle {}", "\u{e4}".repeat(1500));
        std::fs::write(dir.join("long.md"), &long).unwrap();
        let hit = grep(&dir, &View::default(), &json!({"pattern": "needle", "path": "long.md"})).unwrap();
        let shown = hit.lines().find(|l| l.contains("needle")).unwrap();
        assert!(shown.ends_with(" (line truncated)") && shown.len() > 1900 && shown.len() < 2100, "{}", shown.len());
        std::fs::remove_file(dir.join("long.md")).unwrap();
        let found = grep(&dir, &View::default(), &json!({"pattern": "^class [AB]", "include": "*.kt"})).unwrap();
        assert!(found.starts_with("2 matches:") && found.contains("src/a.kt\n1: class A"), "{found}");
        std::fs::write(dir.join("p.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(read_image(&dir, &View::default(), &json!({"file_path": "p.png"})).unwrap().1.starts_with("data:image/png;base64,"));
        assert!(read_image(&dir, &View::default(), &json!({"file_path": "notes.md"})).is_err());
        assert_eq!(grep(&dir, &View::default(), &json!({"pattern": "nothing-here"})).unwrap(), "No matches found");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap().status.success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn a_folder_that_git_ignores_is_searched_whole() {
        let dir = folder();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), "build/\nvendor/\n").unwrap();
        std::fs::create_dir_all(dir.join("build/gen/deep")).unwrap();
        std::fs::write(dir.join("build/gen/deep/c.kt"), "class C\n").unwrap();
        std::fs::create_dir_all(dir.join("vendor/lib")).unwrap();
        std::fs::write(dir.join("vendor/lib/d.kt"), "class D\n").unwrap();
        // The work folder inside an ignored folder, and a path into one from the top of the repository.
        let found = grep(&dir.join("build"), &View::default(), &json!({"pattern": "^class"})).unwrap();
        assert!(found.contains("gen/deep/c.kt\n1: class C"), "{found}");
        assert_eq!(glob(&dir.join("build/gen"), &View::default(), &json!({"pattern": "*.kt"})).unwrap(), "deep/c.kt");
        let found = grep(&dir, &View::default(), &json!({"pattern": "^class", "path": "vendor/lib"})).unwrap();
        assert!(found.contains("d.kt\n1: class D"), "{found}");
        let found = grep(&dir, &View::default(), &json!({"pattern": "^class"})).unwrap();
        assert!(found.starts_with("2 matches:") && !found.contains("class C") && !found.contains("class D"), "{found}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn files_come_in_the_order_of_their_paths() {
        let names = ["z.txt", "m/b.txt", "a.txt", "m/a.txt", "k.txt", "b/z.txt", "y.txt", "c.txt", "a-b.txt", "a/x.txt"];
        let mut sorted = names.to_vec();
        // By the parts of the path: a/x.txt before a-b.txt.
        sorted.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
        let check = |dir: &Path| {
            let found = grep(dir, &View::default(), &json!({"pattern": "hit"})).unwrap();
            let shown: Vec<&str> = found.lines().filter(|l| l.ends_with(".txt")).collect();
            assert_eq!(shown, sorted, "{found}");
        };
        // Outside a repository, in a repository with tracked and untracked files, and in an ignored folder.
        let plain = folder();
        let repo = folder();
        git(&repo, &["init", "-q"]);
        let ignored = repo.join("out");
        std::fs::write(repo.join(".gitignore"), "out/\n").unwrap();
        for dir in [&plain, &repo, &ignored] {
            std::fs::remove_dir_all(dir.join("src")).ok();
            std::fs::remove_file(dir.join("notes.md")).ok();
            for name in names.iter().rev() {
                std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
                std::fs::write(dir.join(name), "hit\n").unwrap();
            }
        }
        git(&repo, &["add", "z.txt", "k.txt", "m/b.txt"]);
        check(&plain);
        check(&repo);
        check(&ignored);
        std::fs::remove_dir_all(plain).unwrap();
        std::fs::remove_dir_all(repo).unwrap();
    }
}
