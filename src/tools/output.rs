//! Long output of a tool: kept whole in a file of the worker's /tmp, with a digest for the model.
//! The digest holds the head, the lines that look like failures and the tail, and names the file.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use regex::RegexSet;

use super::tmp::TmpView;
use crate::config::ToolOutput;
use crate::prompts::{Prompts, Text};

const FOLDER: &str = "crewhand-out";

#[derive(Debug)]
pub enum Kept {
    /// In this file. `left_out` bytes came after the most that a file holds.
    File { path: PathBuf, left_out: usize },
    /// Nowhere, for this reason.
    Lost(String),
}

pub struct Store {
    settings: ToolOutput,
    patterns: RegexSet,
    folder: PathBuf,
    /// A folder that the store made outside the worker's /tmp, and removes at its end.
    private: bool,
    count: AtomicUsize,
    prompts: Prompts,
}

/// The private folders of the stores that are alive. The binary exits without the destructors,
/// while a reader thread of a job may still hold its store, so `worker::drive` removes what is left
/// with `remove_private_folders`.
static PRIVATE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// The private folders that `remove` took away. A reader thread of a job can still push output
/// after the end, and its store must not make the folder again.
static REMOVED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub fn remove_private_folders() {
    remove(std::mem::take(&mut *crate::lock(&PRIVATE)));
}

fn remove(folders: Vec<PathBuf>) {
    for folder in folders {
        #[expect(clippy::let_underscore_must_use, reason = "a folder that cannot be removed only stays behind: nothing waits for it at the end")]
        let _ = std::fs::remove_dir_all(&folder);
        crate::lock(&REMOVED).push(folder);
    }
}

impl Store {
    /// The store of a worker. Its files go into the /tmp of the worker, which its commands and its
    /// file tools both see. A worker without one gets a folder of its own under the /tmp of the
    /// computer, which its file tools can read.
    pub fn new(settings: &ToolOutput, tmp: &TmpView, prompts: Prompts) -> Store {
        let (folder, private) = match &tmp.own {
            Some(own) => (own.join(FOLDER), false),
            None => {
                let base = std::env::temp_dir();
                (base.canonicalize().unwrap_or(base).join(format!("{FOLDER}-{}", uuid::Uuid::new_v4().simple())), true)
            }
        };
        if private {
            crate::lock(&PRIVATE).push(folder.clone());
        }
        // `Config::check` has compiled the patterns already.
        let patterns = regex::RegexSetBuilder::new(&settings.match_patterns).case_insensitive(true).build().unwrap_or_else(|_| RegexSet::empty());
        Store { settings: settings.clone(), patterns, folder, private, count: AtomicUsize::new(0), prompts }
    }

    /// The folder of the kept files, and where the commands must see it, when their runner does
    /// not show it there already. A private folder lies under the /tmp of the computer, which the
    /// commands do not see. The folder in the /tmp of the worker is its /tmp for the commands of a
    /// worker that writes, but a worker that only reads gets a new /tmp for each command.
    pub fn place_for_commands(&self, writable: bool) -> Option<(PathBuf, PathBuf)> {
        if self.private {
            Some((self.folder.clone(), self.folder.clone()))
        } else if !writable {
            Some((self.folder.clone(), std::path::Path::new("/tmp").join(FOLDER)))
        } else {
            None
        }
    }

    pub fn inline_bytes(&self) -> usize {
        self.settings.inline_bytes
    }

    pub fn read_bytes(&self) -> usize {
        self.settings.read_bytes
    }

    pub fn read_call_bytes(&self) -> usize {
        self.settings.read_call_bytes
    }

    pub fn note_repeated_reads(&self) -> bool {
        self.settings.note_repeated_reads
    }

    /// The most bytes of an output of `tool` that reach the model as they are.
    pub fn inline_bytes_of(&self, tool: &str) -> usize {
        if self.settings.own_limit.iter().any(|name| name == tool) { crate::config::MOST_INLINE_BYTES } else { self.settings.inline_bytes }
    }

    pub fn needs_file(&self, len: usize) -> bool {
        len > self.settings.inline_bytes
    }

    pub fn file_bytes(&self) -> usize {
        self.settings.file_bytes
    }

    /// A new empty file for one output. It never replaces a file, as an earlier turn of a resumed
    /// session may name it in its history.
    pub fn create(&self) -> Result<(std::fs::File, PathBuf)> {
        if crate::lock(&REMOVED).contains(&self.folder) {
            anyhow::bail!("the program ends, and the folder of the kept outputs is gone");
        }
        std::fs::create_dir_all(&self.folder).with_context(|| format!("cannot make the folder {}", self.folder.display()))?;
        // The folder can lie in the /tmp of the worker, where a command can put a link in its place
        // or in the place of a file. So neither is opened through a link, and the file stays open
        // for the read of its own text.
        let folder = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.folder)
            .with_context(|| format!("cannot open the folder {}", self.folder.display()))?;
        // A link in the place of a folder above it leads elsewhere too.
        if super::fs::real_of(&folder)? != self.folder {
            anyhow::bail!("the folder {} is not at its place: a link is in the way", self.folder.display());
        }
        loop {
            let number = self.count.fetch_add(1, Ordering::SeqCst) + 1;
            let name = format!("out-{number:04}.txt");
            match super::fs::open_in(&folder, name.as_ref(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) {
                Ok(file) => return Ok((file, self.folder.join(name))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("cannot write {}", self.folder.join(name).display())),
            }
        }
    }

    pub fn keep(&self, text: String) -> String {
        if !self.needs_file(text.len()) {
            return text;
        }
        let end = text.floor_char_boundary(self.settings.file_bytes);
        let kept = self
            .create()
            .and_then(|(mut file, path)| {
                file.write_all(text.as_bytes().get(..end).unwrap_or_default()).with_context(|| format!("cannot write {}", path.display()))?;
                Ok(Kept::File { path, left_out: text.len() - end })
            })
            .unwrap_or_else(|e| Kept::Lost(format!("{e:#}")));
        self.shown(&text, text.len(), &kept, true)
    }

    /// The text for the model of a long output of `size` bytes, of which `text` holds all when
    /// `whole`, or else the start and the end: its digest, or the whole output when the digest would
    /// not save at least half of it. Otherwise the model would read the file again to get the lines
    /// that the digest repeats.
    pub fn shown(&self, text: &str, size: usize, kept: &Kept, whole: bool) -> String {
        let digest = self.digest(text, size, kept);
        if !whole || digest.len().saturating_mul(2) <= size {
            return digest;
        }
        if let Kept::File { path, .. } = kept {
            #[expect(clippy::let_underscore_must_use, reason = "a file that stays behind only takes room until the worker ends")]
            let _ = std::fs::remove_file(path);
        }
        text.to_string()
    }

    fn digest(&self, text: &str, size: usize, kept: &Kept) -> String {
        let s = &self.settings;
        let lines: Vec<&str> = text.lines().collect();
        let head = s.head_lines.min(lines.len());
        let tail_from = lines.len().saturating_sub(s.tail_lines).max(head);
        let bytes = size.to_string();
        let count = lines.len().to_string();
        let start = match kept {
            Kept::File { path, .. } => self.prompts.fill(Text::ToolOutputKept, &[("bytes", &bytes), ("lines", &count), ("path", &path.display().to_string())]),
            Kept::Lost(why) => self.prompts.fill(Text::ToolOutputLost, &[("bytes", &bytes), ("lines", &count), ("reason", why)]),
        };
        let mut out = vec![start.trim_end().to_string()];
        out.push(format!("=== the first {head} lines ==="));
        out.extend(lines.iter().take(head).map(|l| self.short(l)));
        let middle: Vec<(usize, &str)> = lines.iter().enumerate().take(tail_from).skip(head).filter(|(_, l)| self.patterns.is_match(l)).map(|(n, l)| (n, *l)).collect();
        if !middle.is_empty() {
            let shown = pick(&middle, s.match_lines);
            out.push(format!("=== {} of the {} lines between them that look like a failure (line number: text) ===", shown.len(), middle.len()));
            out.extend(shown.iter().map(|(n, l)| format!("{}: {}", n + 1, self.short(l))));
        }
        if tail_from < lines.len() {
            let left_out = match kept {
                Kept::File { left_out, .. } if *left_out > 0 => format!(", after {left_out} bytes that the file does not hold"),
                Kept::File { .. } | Kept::Lost(_) => String::new(),
            };
            out.push(format!("=== the last {} lines, from line {}{left_out} ===", lines.len() - tail_from, tail_from + 1));
            out.extend(lines.iter().skip(tail_from).map(|l| self.short(l)));
        }
        out.join("\n")
    }

    fn short(&self, line: &str) -> String {
        match line.char_indices().nth(self.settings.line_chars) {
            Some((at, _)) => format!("{} [...]", line.get(..at).unwrap_or(line)),
            None => line.to_string(),
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if self.private {
            crate::lock(&PRIVATE).retain(|f| *f != self.folder);
            #[expect(clippy::let_underscore_must_use, reason = "a folder that cannot be removed only stays behind")]
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }
}

/// At most `most` of the items: the first half and the last half, as a failure can stand early or late.
fn pick<T: Copy>(items: &[T], most: usize) -> Vec<T> {
    if items.len() <= most {
        return items.to_vec();
    }
    let first = most.div_ceil(2);
    items.iter().take(first).chain(items.iter().skip(items.len() - (most - first))).copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(inline: usize, own: Option<PathBuf>) -> Store {
        let settings = ToolOutput { inline_bytes: inline, head_lines: 3, tail_lines: 2, match_lines: 4, line_chars: 50, ..ToolOutput::default() };
        Store::new(&settings, &TmpView { own, ..TmpView::default() }, Prompts::default())
    }

    fn folder() -> crate::testing::Folder {
        crate::testing::Folder::new()
    }

    #[test]
    fn a_short_output_stays_as_it_is() {
        let s = store(1024, None);
        assert_eq!(s.keep("ok\n".into()), "ok\n");
        assert!(!s.folder.exists(), "no file for a short output");
    }

    #[test]
    fn a_long_output_is_kept_whole_and_the_digest_shows_head_failures_and_tail() {
        let own = folder();
        let s = store(1024, Some(own.clone()));
        let mut lines: Vec<String> = (1..=400).map(|n| format!("line {n} fine")).collect();
        lines[199] = "test calc::round FAILED: expected 3".into();
        lines[299] = "Traceback (most recent call last)".into();
        let text = lines.join("\n");
        let digest = s.keep(text.clone());
        let path = own.join("crewhand-out/out-0001.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "the file holds the whole output");
        assert!(digest.contains(&path.display().to_string()), "{digest}");
        assert!(digest.contains("=== the first 3 lines ===\nline 1 fine\nline 2 fine\nline 3 fine\n"), "{digest}");
        assert!(
            digest.contains("=== 2 of the 2 lines between them that look like a failure (line number: text) ===\n200: test calc::round FAILED: expected 3\n300: Traceback"),
            "{digest}"
        );
        assert!(digest.ends_with("=== the last 2 lines, from line 399 ===\nline 399 fine\nline 400 fine"), "{digest}");
        assert!(digest.len() < 1024, "{}", digest.len());
        // A second output gets a file of its own, also from a new store of a resumed session.
        s.keep(text.clone());
        assert!(own.join("crewhand-out/out-0002.txt").is_file());
        let again = store(1024, Some(own.clone()));
        again.keep(text.replace("fine", "again"));
        assert!(std::fs::read_to_string(own.join("crewhand-out/out-0001.txt")).unwrap().contains("line 1 fine"), "an old file stays");
        assert!(std::fs::read_to_string(own.join("crewhand-out/out-0003.txt")).unwrap().contains("line 1 again"));
    }

    #[test]
    fn long_lines_and_many_failures_stay_within_the_digest() {
        let s = store(1024, None);
        // One long line, as minified JSON gives.
        let digest = s.keep(format!("{{\"items\": [{}]}}", "1, ".repeat(5000)));
        assert!(digest.contains("=== the first 1 lines ===\n{\"items\": [1, 1, 1,") && digest.contains(" [...]"), "{digest}");
        assert!(digest.len() < 1024, "{}", digest.len());
        // More failures than the digest shows: the first and the last ones.
        let text: String = (1..=200).map(|n| format!("error {n}\n")).collect();
        let digest = s.keep(text);
        assert!(
            digest.contains(
                "=== 4 of the 195 lines between them that look like a failure (line number: text) ===\n4: error 4\n5: error 5\n197: error 197\n198: error 198\n=== the last 2 lines"
            ),
            "{digest}"
        );
        let folder = s.folder.clone();
        assert!(folder.is_dir());
        drop(s);
        assert!(!folder.exists(), "a private folder goes at the end of the store");
    }

    #[test]
    fn the_private_folders_go_at_the_end_of_the_program_also_while_a_job_holds_its_store() {
        // The binary exits without the destructors, and a reader thread of a job can hold the store.
        let stores: Vec<std::sync::Arc<Store>> = (0..2).map(|_| std::sync::Arc::new(store(1024, None))).collect();
        let held = stores.clone();
        let folders: Vec<PathBuf> = stores.iter().map(|s| s.folder.clone()).collect();
        for s in &stores {
            s.keep("line\n".repeat(600));
        }
        assert!(folders.iter().all(|f| f.is_dir() && crate::lock(&PRIVATE).contains(f)), "each private folder is listed");
        remove(folders.clone());
        assert!(folders.iter().all(|f| !f.exists()));
        // A job that still pushes output after the end makes no folder again.
        assert!(stores[0].keep("line\n".repeat(600)).contains("folder of the kept outputs is gone"));
        assert!(folders.iter().all(|f| !f.exists()), "a folder came back after the end");
        drop((stores, held));
        assert!(!crate::lock(&PRIVATE).iter().any(|f| folders.contains(f)), "a dropped store leaves the list");
    }

    #[test]
    fn a_tool_with_its_own_limit_gets_the_most_inline_bytes() {
        let settings = ToolOutput { inline_bytes: 2048, own_limit: vec!["mcp__docs__search".into()], ..ToolOutput::default() };
        let s = Store::new(&settings, &TmpView::default(), Prompts::default());
        assert_eq!(s.inline_bytes_of("mcp__docs__search"), crate::config::MOST_INLINE_BYTES);
        for other in ["mcp__docs__search_all", "mcp__docs__fetch", "bash", ""] {
            assert_eq!(s.inline_bytes_of(other), 2048, "{other}");
        }
        assert_eq!(Store::new(&ToolOutput::default(), &TmpView::default(), Prompts::default()).inline_bytes_of("mcp__docs__search"), crate::config::MOST_INLINE_BYTES);
    }

    #[test]
    fn an_output_whose_digest_would_not_save_half_of_it_stays_whole() {
        let own = folder();
        let settings = ToolOutput { inline_bytes: 1024, ..ToolOutput::default() };
        let s = Store::new(&settings, &TmpView { own: Some(own.clone()), ..TmpView::default() }, Prompts::default());
        let line = |n: usize, width: usize| format!("{n:0width$}\n");
        // Fewer lines than the head and the tail of a digest together.
        let few: String = (1..=25).map(|n| line(n, 60)).collect();
        // One line more than they show, which the header outweighs.
        let one_more: String = (1..=51).map(|n| line(n, 30)).collect();
        // A digest of 50 of 61 lines, which saves a sixth.
        let sixty_one: String = (1..=61).map(|n| line(n, 90)).collect();
        // A digest of 50 of 100 lines, which saves less than half with its headers.
        let hundred: String = (1..=100).map(|n| line(n, 30)).collect();
        for text in [&few, &one_more, &sixty_one, &hundred] {
            assert!(text.len() > 1024);
            assert_eq!(&s.keep(text.clone()), text);
        }
        let kept: Vec<_> = std::fs::read_dir(own.join("crewhand-out")).unwrap().collect();
        assert!(kept.is_empty(), "no file stays that no digest names: {kept:?}");
        // Many lines still get a digest.
        let many: String = (1..=300).map(|n| line(n, 30)).collect();
        assert!(s.keep(many).contains("=== the last 25 lines, from line 276 ==="));
        std::fs::remove_dir_all(&own).unwrap();
        // A few lines whose file cannot be made: the whole output beats a note that it is lost.
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("crewhand-out"), "").unwrap();
        let lost = Store::new(&settings, &TmpView { own: Some(own.clone()), ..TmpView::default() }, Prompts::default());
        assert_eq!(lost.keep(few.clone()), few);
    }

    #[test]
    fn a_link_in_the_place_of_the_folder_or_of_a_file_leads_no_output_elsewhere() {
        let (own, elsewhere) = (folder(), folder());
        let long = "x\n".repeat(2000);
        // A link where the folder should be.
        std::os::unix::fs::symlink(&*elsewhere, own.join("crewhand-out")).unwrap();
        let s = store(1024, Some(own.clone()));
        assert!(s.create().is_err(), "the folder is a link");
        assert!(s.keep(long.clone()).contains("is not kept"), "the output is not kept through the link");
        assert_eq!(std::fs::read_dir(&*elsewhere).unwrap().count(), 0, "nothing was written where the link leads");
        // A link where the next file should be: the store takes the next free name.
        std::fs::remove_file(own.join("crewhand-out")).unwrap();
        std::fs::create_dir(own.join("crewhand-out")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("planted.txt"), own.join("crewhand-out/out-0001.txt")).unwrap();
        let (_, path) = s.create().unwrap();
        assert_eq!(path, own.join("crewhand-out/out-0002.txt"));
        assert!(!elsewhere.join("planted.txt").exists(), "no file was made where the link leads");
    }

    #[test]
    fn an_output_that_cannot_be_kept_still_gets_its_digest() {
        let own = folder();
        // A file where the folder should be.
        std::fs::write(own.join("crewhand-out"), "").unwrap();
        let s = store(1024, Some(own.clone()));
        let digest = s.keep("x\n".repeat(2000));
        assert!(digest.contains("is not kept") && digest.contains("=== the last 2 lines"), "{digest}");
    }
}
