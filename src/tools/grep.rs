//! The grep tool: a search in the contents of the files that the view of the agent shows. This
//! module owns what a search asks for, what it returns and how much of it. The walk over the files
//! and the read of one file are those of the file tools in `fs`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use super::fs::{View, files_below, head_bytes, read_bounded, resolve, walk_note};

/// The most matches of one result, also when the call asks for more.
const MOST_MATCHES: usize = 250;
/// The most lines around a match, on each side.
const MOST_CONTEXT: usize = 20;
/// The most bytes of one line in a grep result. Lines of plans and code are
/// often longer than a few hundred characters, and a cut line can lead to a wrong conclusion.
const GREP_LINE_BYTES: usize = 2000;

/// What a search gives back.
#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Output {
    /// The matching lines, grouped by file.
    #[default]
    Lines,
    /// Each file with a match and the number of its matches.
    Files,
    /// The number of the matches alone.
    Count,
}

/// The arguments of a call, as the schema of the tool names them.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    include: Option<String>,
    #[serde(default)]
    context: usize,
    limit: Option<usize>,
    #[serde(default)]
    output: Output,
}

/// The matches of one file: its name for the result, its lines, and the indexes of the lines that match.
struct Found {
    name: String,
    lines: Vec<String>,
    hits: Vec<usize>,
}

/// The files to search and their names for the result. One place gives names below it, as the
/// walk finds them. Several places give each name with its place in front, as the call wrote it.
fn files_of(cwd: &Path, view: &View, asked: &Asked) -> (Vec<(PathBuf, String)>, bool) {
    let places: Vec<&str> = if asked.paths.is_empty() { asked.path.as_deref().into_iter().collect() } else { asked.paths.iter().map(String::as_str).collect() };
    let one = places.len() < 2;
    let mut files = Vec::new();
    let mut cut = false;
    for place in if places.is_empty() { vec![""] } else { places } {
        let root = if place.is_empty() { cwd.to_path_buf() } else { resolve(cwd, place) };
        if root.is_file() {
            let name = if one { root.file_name().unwrap_or_default().to_string_lossy().to_string() } else { place.to_string() };
            files.push((root, name));
            continue;
        }
        let (below, walk_cut) = files_below(&root, view);
        cut |= walk_cut;
        for file in below {
            let inner = file.strip_prefix(&root).unwrap_or(&file).display().to_string();
            let name = if one { inner } else { format!("{}/{inner}", place.trim_end_matches('/')) };
            files.push((file, name));
        }
    }
    (files, cut)
}

/// The lines to show for the matches `hits` of a file with `context` lines around each, as
/// (index, is a match), in order and each once. `room` is how many matches may still be shown.
fn shown_lines(hits: &[usize], lines: usize, context: usize, room: usize) -> Vec<(usize, bool)> {
    let mut shown: Vec<(usize, bool)> = Vec::new();
    for hit in hits.iter().take(room) {
        let from = hit.saturating_sub(context).max(shown.last().map_or(0, |(last, _)| last + 1));
        for index in from..(hit + context + 1).min(lines) {
            // A line that was context of the match before can be a match itself.
            match shown.iter_mut().find(|(at, _)| *at == index) {
                Some(line) => line.1 |= index == *hit,
                None => shown.push((index, index == *hit)),
            }
        }
    }
    for (index, hit) in &mut shown {
        *hit |= hits.contains(index);
    }
    shown
}

/// The part of the result for one file in the form of lines: `12: text` for a match and `11- text`
/// for a line around it, with `--` between two parts that do not touch.
fn block(found: &Found, context: usize, room: usize) -> String {
    let mut out = vec![found.name.clone()];
    let mut before: Option<usize> = None;
    for (index, hit) in shown_lines(&found.hits, found.lines.len(), context, room) {
        if before.is_some_and(|b| index > b + 1) && context > 0 {
            out.push("--".to_string());
        }
        let line = found.lines.get(index).map(String::as_str).unwrap_or_default();
        let mut text = head_bytes(line, GREP_LINE_BYTES).to_string();
        if text.len() < line.len() {
            text.push_str(" (line truncated)");
        }
        out.push(format!("{}{} {text}", index + 1, if hit { ':' } else { '-' }));
        before = Some(index);
    }
    out.join("\n")
}

/// The files with a match, in the order of the walk.
fn search(cwd: &Path, view: &View, asked: &Asked) -> Result<(Vec<Found>, bool)> {
    let regex = regex::Regex::new(&asked.pattern).with_context(|| format!("not a valid regular expression: {}", asked.pattern))?;
    let include = match &asked.include {
        Some(glob) => Some(globset::GlobBuilder::new(glob).build()?.compile_matcher()),
        None => None,
    };
    let (files, walk_cut) = files_of(cwd, view, asked);
    let named = files.len() == 1 && asked.paths.len() < 2 && asked.path.as_ref().is_some_and(|p| resolve(cwd, p).is_file());
    let mut found: Vec<Found> = Vec::new();
    for (file, name) in files {
        if let Some(m) = &include
            && !m.is_match(file.file_name().unwrap_or_default())
            && !m.is_match(&name)
        {
            continue;
        }
        // A named file that cannot be read says why. A file of a walk that cannot is left out.
        let (bytes, _) = match read_bounded(view, &file) {
            Ok(read) => read,
            Err(e) if named => return Err(e),
            Err(_) => continue,
        };
        if bytes.iter().take(8000).any(|b| *b == 0) {
            continue;
        }
        let lines: Vec<String> = String::from_utf8_lossy(&bytes).lines().map(String::from).collect();
        let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, line)| regex.is_match(line)).map(|(n, _)| n).collect();
        if !hits.is_empty() {
            found.push(Found { name, lines, hits });
        }
    }
    Ok((found, walk_cut))
}

pub fn grep(cwd: &Path, view: &View, args: &Value) -> Result<String> {
    let asked: Asked = serde_json::from_value(args.clone()).context("the arguments of grep")?;
    let (found, walk_cut) = search(cwd, view, &asked)?;
    let total: usize = found.iter().map(|f| f.hits.len()).sum();
    if total == 0 {
        return Ok(format!("No matches found{}", walk_note(walk_cut)));
    }
    let noun = if total == 1 { "match" } else { "matches" };
    let in_files = format!("{total} {noun} in {} {}", found.len(), if found.len() == 1 { "file" } else { "files" });
    match asked.output {
        Output::Count => Ok(format!("{in_files}{}", walk_note(walk_cut))),
        Output::Files => {
            let list: Vec<String> = found.iter().map(|f| format!("{}: {}", f.name, f.hits.len())).collect();
            Ok(format!("{in_files}:\n\n{}{}", list.join("\n"), walk_note(walk_cut)))
        }
        Output::Lines => {
            let most = asked.limit.unwrap_or(MOST_MATCHES).clamp(1, MOST_MATCHES);
            let context = asked.context.min(MOST_CONTEXT);
            let mut room = most;
            let mut body = Vec::new();
            for file in &found {
                if room == 0 {
                    break;
                }
                body.push(block(file, context, room));
                room = room.saturating_sub(file.hits.len());
            }
            let shown = total.min(most);
            if total > shown {
                return Ok(format!(
                    "{total} {noun}, the first {shown} shown:\n\n{}\n\n[cut: narrow the pattern, the path or include to see the others.]{}",
                    body.join("\n\n"),
                    walk_note(walk_cut)
                ));
            }
            Ok(format!("{total} {noun}:\n\n{}{}", body.join("\n\n"), walk_note(walk_cut)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crewhand-grep-{}-{:x}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("src/a.kt"), "class A\nfun one() = 1\n\nfun two() = 2\nval x = one()\nval y = two()\n// end\n").unwrap();
        std::fs::write(dir.join("src/deep/b.kt"), "class B\nfun one() = 11\n").unwrap();
        std::fs::write(dir.join("docs/notes.md"), "one\ntwo\nthree\n").unwrap();
        dir
    }

    fn rand_suffix() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        std::collections::hash_map::RandomState::new().build_hasher().finish()
    }

    fn run(dir: &Path, args: Value) -> String {
        grep(dir, &View::default(), &args).unwrap()
    }

    #[test]
    fn the_lines_around_a_match_are_shown_once_and_parts_that_do_not_touch_are_set_apart() {
        let dir = folder();
        // Two matches whose context touches make one part, and a match is never shown as context.
        assert_eq!(
            run(&dir, json!({"pattern": "fun (one|two)", "path": "src/a.kt", "context": 1})),
            "2 matches:\n\na.kt\n1- class A\n2: fun one() = 1\n3- \n4: fun two() = 2\n5- val x = one()"
        );
        // Parts that do not touch get a line between them, and the context stops at the ends of the file.
        assert_eq!(
            run(&dir, json!({"pattern": "class|end", "path": "src/a.kt", "context": 1})),
            "2 matches:\n\na.kt\n1: class A\n2- fun one() = 1\n--\n6- val y = two()\n7: // end"
        );
        // Without context, the result is the one of before.
        assert_eq!(run(&dir, json!({"pattern": "fun", "path": "src/a.kt"})), "2 matches:\n\na.kt\n2: fun one() = 1\n4: fun two() = 2");
        // A context past the limit is the limit, and a line that matches is marked as a match also beside another one.
        let wide = run(&dir, json!({"pattern": "one", "path": "src/a.kt", "context": 500}));
        assert!(wide.contains("\n1- class A\n2: fun one() = 1\n") && wide.contains("\n5: val x = one()\n") && wide.ends_with("7- // end"), "{wide}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_search_takes_several_places_a_limit_and_a_form_of_its_result() {
        let dir = folder();
        // Several places: each name starts with its place, and a file is a place too.
        let found = run(&dir, json!({"pattern": "one", "paths": ["src/deep", "docs/notes.md", "src/a.kt"]}));
        assert_eq!(found, "4 matches:\n\nsrc/deep/b.kt\n2: fun one() = 11\n\ndocs/notes.md\n1: one\n\nsrc/a.kt\n2: fun one() = 1\n5: val x = one()");
        // The limit cuts the matches that are shown, over all files, and the count stays whole.
        let cut = run(&dir, json!({"pattern": "one", "path": "src", "limit": 2}));
        assert!(cut.starts_with("3 matches, the first 2 shown:\n\na.kt\n2: fun one() = 1\n5: val x = one()\n\n[cut:") && !cut.contains("b.kt"), "{cut}");
        assert!(run(&dir, json!({"pattern": "one", "path": "src", "limit": 0})).starts_with("3 matches, the first 1 shown:"), "a limit of 0 still shows one");
        // The forms: the matches of each file, or the number alone.
        assert_eq!(run(&dir, json!({"pattern": "one", "output": "files"})), "4 matches in 3 files:\n\ndocs/notes.md: 1\nsrc/a.kt: 2\nsrc/deep/b.kt: 1");
        assert_eq!(run(&dir, json!({"pattern": "one", "include": "*.kt", "output": "count"})), "3 matches in 2 files");
        assert_eq!(run(&dir, json!({"pattern": "class A", "output": "count"})), "1 match in 1 file");
        assert_eq!(run(&dir, json!({"pattern": "nothing-here", "output": "count"})), "No matches found");
        // A wrong form is refused with its name.
        let error = format!("{:#}", grep(&dir, &View::default(), &json!({"pattern": "one", "output": "table"})).unwrap_err());
        assert!(error.contains("the arguments of grep") && error.contains("table"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
