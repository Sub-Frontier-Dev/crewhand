//! The file tools: `read`, `write`, `edit`, `glob` and `grep`. They run in the harness process,
//! outside the sandbox of the commands. So they hold its rules themselves: `may_write` for the
//! folders that they may change, and `View` for the folders that the sandbox hides, for each file
//! that they open, also on a walk. This module owns both rules. `text_for_model` holds the view
//! for the texts that crewhand reads by itself: the skills and the instruction files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const READ_LINES: usize = 2000;
const LINE_CHARS: usize = 2000;
const MOST_PATHS: usize = 200;
const READ_CHARS: usize = 100_000;
const FILE_BYTES: u64 = 32 << 20;
const WALK_FILES: usize = 200_000;
/// The most bytes of a skill or an instruction file. A longer one gives its start.
const TEXT_BYTES: u64 = 256 << 10;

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
/// does not block. It refuses a file of /proc: there the tools see the crewhand process with its
/// keys, and not the processes of the commands.
fn open_any(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
        Ok(file) if in_proc(&file) => bail!("cannot read \"{}\": the file tools do not read /proc. Use a command.", path.display()),
        Ok(file) => Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("cannot read \"{}\": not found", path.display()),
        Err(e) => bail!("cannot read \"{}\": {e}", path.display()),
    }
}

/// True if the open file lies in the file system of /proc, or if the kernel does not say where it lies.
fn in_proc(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    let mut place = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor of `file` is open, and `place` is memory of the size of a statfs,
    // which fstatfs fills when it returns 0.
    if unsafe { libc::fstatfs(file.as_raw_fd(), place.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: fstatfs returned 0, so it filled `place`.
    let place = unsafe { place.assume_init() };
    // The two numbers have other types on other systems.
    i128::from(place.f_type) == i128::from(libc::PROC_SUPER_MAGIC)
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

/// Who names the place of a text that crewhand reads for the model by itself, such as a skill or
/// an instruction file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    /// The project: a folder of the work folder or above it. A command can write there.
    ByProject,
    /// The configuration of the user.
    ByUser,
}

/// The text of a file that crewhand reads for the model by itself, up to TEXT_BYTES, or None if
/// the file is not there or crewhand does not read it. The file is opened first, and its real
/// place decides, as for `read`: a command can put a link in the place of such a file. A hidden
/// place counts only for a file that the user named, and only on a way that no command chose
/// (`View::own_way`). So a folder that the sandbox hides can hold the skills and the rules of the
/// user, and no command can lead crewhand to another file of it.
pub fn text_for_model(view: &View, path: &Path, named: Named) -> Option<String> {
    use std::io::Read;
    let refused = |why: &str| eprintln!("crewhand: {} does not reach the model: {why}", path.display());
    let file = match std::fs::symlink_metadata(path) {
        // No file of this name is the usual case, and no fault.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        _ => open_any(path).map_err(|e| refused(&format!("{e:#}"))).ok()?,
    };
    let real = real_of(&file).map_err(|e| refused(&format!("{e:#}"))).ok()?;
    let regular = file.metadata().is_ok_and(|meta| meta.is_file());
    let shown = view.shows_real(&real);
    let own_way = !shown && named == Named::ByUser && view.own_way(path).as_ref() == Some(&real);
    if let Some(why) = no_text(regular, shown, own_way) {
        refused(&format!("{why} ({})", real.display()));
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(TEXT_BYTES + 1).read_to_end(&mut bytes).map_err(|e| refused(&e.to_string())).ok()?;
    let most = usize::try_from(TEXT_BYTES).unwrap_or(usize::MAX);
    if bytes.len() <= most {
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    bytes.truncate(most);
    // A character that the cut went through goes as a whole.
    if let Err(error) = std::str::from_utf8(&bytes)
        && error.error_len().is_none()
    {
        bytes.truncate(error.valid_up_to());
    }
    eprintln!("crewhand: {} is longer than {TEXT_BYTES} bytes, so the model gets only its start", path.display());
    Some(format!("{}\n[cut here: this file is longer than {TEXT_BYTES} bytes, and only its start is read]\n", String::from_utf8_lossy(&bytes)))
}

/// Why a text does not reach the model, or None if it does: `regular` for a regular file, `shown`
/// if the view shows its real place, `own_way` if the user named it and no command chose the way to it.
fn no_text(regular: bool, shown: bool, own_way: bool) -> Option<&'static str> {
    match (regular, shown || own_way) {
        (false, _) => Some("it is no regular file"),
        (true, false) => Some("the sandbox hides its real place"),
        (true, true) => None,
    }
}

/// The real place of an open file, as the kernel names it. A file that was reached through
/// another view of the files, such as the root folder of a process in a container, gets a name
/// that means another file here, or none. So the name must lead back to the open file.
pub(super) fn real_of(file: &std::fs::File) -> Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).context("cannot find the real place of an open file")?;
    match (std::fs::metadata(&real), file.metadata()) {
        (Ok(there), Ok(open)) if (there.dev(), there.ino()) == (open.dev(), open.ino()) => Ok(real),
        _ => bail!("cannot find the real place of an open file: {} does not lead back to it", real.display()),
    }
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
    walk(path, |_| {})
}

/// The walk of `resolved`. It calls `followed` with the real place of each link that it follows.
fn walk(path: &Path, mut followed: impl FnMut(&Path)) -> Option<PathBuf> {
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
                followed(&next);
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

    /// The real place of `path`, if no command chose the way to it. A command can make a link only
    /// in a folder that it sees. So a link in a hidden folder is one of the user, and a link of
    /// root in another folder is one of the system, such as a home folder that lies behind a link.
    /// A link of any other owner counts as one of a command: a container can make a link with a
    /// user id that is neither that of this process nor root.
    fn own_way(&self, path: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no argument and cannot fail.
        let me = unsafe { libc::geteuid() };
        let mut chosen = false;
        let real = walk(path, |link| {
            // A process of root makes its links as root too, and an unknown owner proves nothing.
            let of_system = me != 0 && std::fs::symlink_metadata(link).is_ok_and(|meta| meta.uid() == 0);
            chosen |= !of_system && link.parent().is_none_or(|folder| self.shows_real(folder));
        })?;
        (!chosen).then_some(real)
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
    /// The commands run in a sandbox. Without an own /tmp of the worker, they then have a /tmp of
    /// their own, and the /tmp of the computer is no place for the file tools.
    pub sandboxed: bool,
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
        None if places.sandboxed => {}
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
    let tmp = if roots.len() > 1 { " and /tmp are" } else { " is" };
    bail!("the sandbox does not allow a write to {}. Only the work folder {}{tmp} writable.", path.display(), places.work.display())
}

/// Opens the file `path` to write it whole, created if it is new. The rule of `may_write` holds
/// for the real place of its folder, which is opened first, and the file is opened in that folder
/// without a link at its end. So a link that a command changes between the check and the open
/// cannot lead the write elsewhere.
fn open_to_write(path: &Path, places: &Places) -> Result<std::fs::File> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { bail!("cannot write {}: no file name", path.display()) };
    let folder = std::fs::File::open(parent).with_context(|| format!("cannot open the folder of {}", path.display()))?;
    may_write_real(&real_of(&folder)?.join(name), path, places)?;
    match open_in(&folder, name, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC) {
        Ok(file) => Ok(file),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => bail!("cannot write {}: it is a link. Write the file that it names instead.", path.display()),
        Err(error) => Err(error).with_context(|| format!("cannot write {}", path.display())),
    }
}

/// Makes the folders of `folder` that are missing. The deepest folder that exists is opened first,
/// and its real place decides. Each new folder is made in the open folder above it, and no step
/// goes through a link. So a link that a command puts in the way makes no folder elsewhere.
fn make_folders(folder: &Path, places: &Places) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let Some(real) = resolved(folder) else { bail!("cannot make the folder {}: it lies behind too many links", folder.display()) };
    let mut missing = Vec::new();
    let mut at = real.as_path();
    while !at.exists() {
        let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else { bail!("cannot make the folder {}", folder.display()) };
        missing.push(name);
        at = parent;
    }
    let Some(first) = missing.last() else { return Ok(()) };
    let mut open = std::fs::File::open(at).with_context(|| format!("cannot open the folder {}", at.display()))?;
    may_write_real(&real_of(&open)?.join(first), folder, places)?;
    for name in missing.into_iter().rev() {
        let c_name = std::ffi::CString::new(name.as_bytes()).context("a folder name with a zero byte")?;
        // SAFETY: `open` is an open descriptor that lives past the call, and `c_name` is a C string
        // with no zero byte inside. mkdirat returns 0 or -1.
        let made = unsafe { libc::mkdirat(open.as_raw_fd(), c_name.as_ptr(), 0o777) };
        let error = std::io::Error::last_os_error();
        if made != 0 && error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error).with_context(|| format!("cannot make the folder {}", folder.display()));
        }
        open = open_in(&open, name, libc::O_RDONLY | libc::O_DIRECTORY).with_context(|| format!("cannot make the folder {}: a link is in its way", folder.display()))?;
    }
    Ok(())
}

/// Opens the entry `name` of the open folder `folder` with `flags`, and never through a link at
/// that name. A new file gets the usual rights.
pub(super) fn open_in(folder: &std::fs::File, name: &std::ffi::OsStr, flags: libc::c_int) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|zero| std::io::Error::new(std::io::ErrorKind::InvalidInput, zero))?;
    // SAFETY: `folder` is an open descriptor that lives past the call, and `name` is a C string with
    // no zero byte inside. The mode argument is passed for the case of O_CREAT. openat returns a new
    // descriptor or -1.
    let fd = unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o666) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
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
        make_folders(parent, places)?;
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
mod tests;
