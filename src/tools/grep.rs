//! The grep tool: a search in the contents of the files that the view of the agent shows. This
//! module owns what a search asks for, what it returns and how much of it. The walk over the files
//! and the read of one file are those of the file tools in `fs`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use super::fs::{View, check_place, files_below, head_bytes, resolve, text_of, walk_note};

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
    context: Option<f64>,
    limit: Option<f64>,
    #[serde(default)]
    output: Output,
}

/// The matches of one file: its name for the result, its lines, and the indexes of the lines that match.
struct Found {
    name: String,
    lines: Vec<String>,
    hits: Vec<usize>,
}

impl Asked {
    /// The places that the call names. Without one, the search is in the current folder. An empty
    /// place is none: a model can fill each argument that it does not need with an empty text.
    fn places(&self) -> Vec<&str> {
        self.path.iter().chain(&self.paths).map(String::as_str).filter(|place| !place.is_empty()).collect()
    }
}

/// A number of a call, which the schema allows to be negative or to have a fraction.
fn whole(number: f64) -> usize {
    usize::try_from(crate::whole(number)).unwrap_or(usize::MAX)
}

/// A file to search.
struct Candidate {
    path: PathBuf,
    /// Its name for the result.
    name: String,
    /// The call names the file itself, so a failed read of it goes into the result.
    named: bool,
}

/// What a search found, and what it could not search.
#[derive(Default)]
struct Searched {
    found: Vec<Found>,
    /// Why each place of the call that was not searched was not.
    missed: Vec<String>,
    /// The walk over a folder stopped at its limit.
    cut: bool,
}

impl Searched {
    /// The notes at the end of a result.
    fn notes(&self) -> String {
        let missed = if self.missed.is_empty() { String::new() } else { format!("\n\n[not searched: {}]", self.missed.join("; ")) };
        format!("{missed}{}", walk_note(self.cut))
    }
}

/// The files to search. One place gives names below it, as the walk finds them. Several places give
/// each name with its place in front, as the call wrote it. A file that lies in two of them counts once.
fn files_of(cwd: &Path, view: &View, places: &[&str], searched: &mut Searched) -> Vec<Candidate> {
    let one = places.len() < 2;
    let mut files = Vec::new();
    for place in if places.is_empty() { &[""] } else { places } {
        let root = if place.is_empty() { cwd.to_path_buf() } else { resolve(cwd, place) };
        if let Err(e) = check_place(view, &root) {
            searched.missed.push(format!("{e:#}"));
            continue;
        }
        if !root.is_dir() {
            let name = if one { root.file_name().unwrap_or_default().to_string_lossy().to_string() } else { place.to_string() };
            files.push(Candidate { path: root, name, named: true });
            continue;
        }
        let (below, walk_cut) = files_below(&root, view);
        searched.cut |= walk_cut;
        for path in below {
            let inner = path.strip_prefix(&root).unwrap_or(&path).display().to_string();
            let name = if one { inner } else { format!("{}/{inner}", place.trim_end_matches('/')) };
            files.push(Candidate { path, name, named: false });
        }
    }
    let named: HashSet<PathBuf> = files.iter().filter(|file| file.named).map(|file| file.path.clone()).collect();
    let mut seen = HashSet::new();
    files.retain(|file| seen.insert(file.path.clone()));
    for file in &mut files {
        file.named = named.contains(&file.path);
    }
    files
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

/// Searches the places of the call. The files with a match are in the order of the walk.
fn search(cwd: &Path, view: &View, asked: &Asked) -> Result<Searched> {
    let regex = regex::Regex::new(&asked.pattern).with_context(|| format!("not a valid regular expression: {}", asked.pattern))?;
    let include = match &asked.include {
        Some(glob) => Some(globset::GlobBuilder::new(glob).build()?.compile_matcher()),
        None => None,
    };
    let places = asked.places();
    let mut searched = Searched::default();
    for file in files_of(cwd, view, &places, &mut searched) {
        if let Some(m) = &include
            && !m.is_match(file.path.file_name().unwrap_or_default())
            && !m.is_match(&file.name)
        {
            if file.named {
                searched.missed.push(format!("include leaves out {}", file.path.display()));
            }
            continue;
        }
        let text = match text_of(view, &file.path) {
            Ok((text, _)) => text,
            Err(e) if file.named => {
                searched.missed.push(format!("{e:#}"));
                continue;
            }
            Err(_) => continue,
        };
        let lines: Vec<String> = text.lines().map(String::from).collect();
        let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, line)| regex.is_match(line)).map(|(n, _)| n).collect();
        if !hits.is_empty() {
            searched.found.push(Found { name: file.name, lines, hits });
        }
    }
    if searched.missed.len() >= places.len().max(1) {
        bail!("{}", searched.missed.join("; "));
    }
    Ok(searched)
}

pub fn grep(cwd: &Path, view: &View, args: &Value) -> Result<String> {
    let asked: Asked = serde_json::from_value(args.clone()).context("the arguments of grep")?;
    let searched = search(cwd, view, &asked)?;
    let (found, notes) = (&searched.found, searched.notes());
    let total: usize = found.iter().map(|f| f.hits.len()).sum();
    if total == 0 {
        return Ok(format!("No matches found{notes}"));
    }
    let noun = if total == 1 { "match" } else { "matches" };
    let in_files = format!("{total} {noun} in {} {}", found.len(), if found.len() == 1 { "file" } else { "files" });
    match asked.output {
        Output::Count => Ok(format!("{in_files}{notes}")),
        Output::Files => {
            let list: Vec<String> = found.iter().map(|f| format!("{}: {}", f.name, f.hits.len())).collect();
            Ok(format!("{in_files}:\n\n{}{notes}", list.join("\n")))
        }
        Output::Lines => {
            let most = asked.limit.map_or(MOST_MATCHES, whole).clamp(1, MOST_MATCHES);
            let context = asked.context.map_or(0, whole).min(MOST_CONTEXT);
            let mut room = most;
            let mut body = Vec::new();
            for file in found {
                if room == 0 {
                    break;
                }
                body.push(block(file, context, room));
                room = room.saturating_sub(file.hits.len());
            }
            let shown = total.min(most);
            let body = body.join("\n\n");
            if total > shown {
                return Ok(format!("{total} {noun}, the first {shown} shown:\n\n{body}\n\n[cut: narrow the pattern, the path or include to see the others.]{notes}"));
            }
            Ok(format!("{total} {noun}:\n\n{body}{notes}"))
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

    #[test]
    fn a_place_that_cannot_be_searched_is_named_and_never_reads_as_a_search_without_a_match() {
        let dir = folder();
        std::fs::write(dir.join("docs/logo.bin"), b"one\0two").unwrap();
        let failure = |args: Value| format!("{:#}", grep(&dir, &View::default(), &args).unwrap_err());
        // The only place: the call fails, whatever form of the result it asks for.
        for args in [json!({"pattern": "one", "path": "gone"}), json!({"pattern": "one", "paths": ["gone"]}), json!({"pattern": "one", "path": "gone/a.kt", "output": "count"})] {
            assert!(failure(args.clone()).contains("not found"), "{args}");
        }
        assert!(failure(json!({"pattern": "one", "path": "docs/logo.bin"})).contains("is a binary file"));
        let both = failure(json!({"pattern": "one", "paths": ["gone", "lost"]}));
        assert!(both.contains("/gone\"") && both.contains("/lost\""), "{both}");
        // One of several: the others are searched, and the result names it, also without a match.
        let note = format!("\n\n[not searched: cannot read \"{}\": not found]", dir.join("gone").display());
        assert_eq!(run(&dir, json!({"pattern": "one", "paths": ["docs/notes.md", "gone"]})), format!("1 match:\n\ndocs/notes.md\n1: one{note}"));
        assert_eq!(run(&dir, json!({"pattern": "one", "paths": ["gone", "docs"], "output": "count"})), format!("1 match in 1 file{note}"));
        assert_eq!(run(&dir, json!({"pattern": "nothing-here", "paths": ["gone", "docs"]})), format!("No matches found{note}"));
        // A named file that include leaves out was not searched either.
        assert!(failure(json!({"pattern": "one", "path": "docs/notes.md", "include": "*.kt"})).contains("include leaves out"));
        // A named file keeps its note in any order, also when a folder of the call holds it.
        for paths in [["docs", "docs/notes.md"], ["docs/notes.md", "docs"]] {
            let left_out = run(&dir, json!({"pattern": "one", "paths": paths, "include": "*.kt"}));
            assert!(left_out.starts_with("No matches found\n\n[not searched: include leaves out"), "{paths:?}: {left_out}");
        }
        for paths in [["docs", "docs/logo.bin"], ["docs/logo.bin", "docs"]] {
            let binary = run(&dir, json!({"pattern": "one", "paths": paths, "output": "count"}));
            assert!(binary.starts_with("1 match in 1 file\n\n[not searched: ") && binary.contains("is a binary file"), "{paths:?}: {binary}");
        }
        // A walk leaves a binary file out, and a place that holds nothing is no failure.
        std::fs::create_dir(dir.join("empty")).unwrap();
        assert_eq!(run(&dir, json!({"pattern": "one", "path": "docs", "output": "count"})), "1 match in 1 file");
        assert_eq!(run(&dir, json!({"pattern": "one", "path": "empty"})), "No matches found");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_call_with_path_and_paths_searches_all_of_them() {
        let dir = folder();
        let all = run(&dir, json!({"pattern": "one", "path": "docs", "paths": ["src/deep"], "output": "files"}));
        assert_eq!(all, "2 matches in 2 files:\n\ndocs/notes.md: 1\nsrc/deep/b.kt: 1");
        // An empty place beside others is none, and a file in two places counts once.
        for (path, paths) in [("", json!(["docs"])), ("docs", json!(["docs", ""])), ("docs/notes.md", json!(["./docs"]))] {
            let found = run(&dir, json!({"pattern": "one", "path": path, "paths": paths, "output": "files"}));
            assert!(found.starts_with("1 match in 1 file:\n\n") && found.ends_with("notes.md: 1"), "{path} {paths}: {found}");
        }
        assert_eq!(run(&dir, json!({"pattern": "one", "paths": ["src", "src/deep"], "output": "count"})), "3 matches in 2 files");
        assert_eq!(run(&dir, json!({"pattern": "one", "path": "", "output": "count"})), "4 matches in 3 files");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_numbers_of_a_call_can_have_each_form_that_the_schema_allows() {
        let dir = folder();
        let shown = |limit: Value| run(&dir, json!({"pattern": "one", "path": "src", "limit": limit}));
        for two in [json!(2), json!(2.0), json!(2.9)] {
            assert!(shown(two.clone()).starts_with("3 matches, the first 2 shown:"), "{two}");
        }
        for least in [json!(0), json!(-1), json!(-0.5)] {
            assert!(shown(least.clone()).starts_with("3 matches, the first 1 shown:"), "{least}");
        }
        assert!(shown(json!(1e30)).starts_with("3 matches:"));
        let around = |context: Value| run(&dir, json!({"pattern": "end", "path": "src/a.kt", "context": context}));
        assert_eq!(around(json!(1.0)), "1 match:\n\na.kt\n6- val y = two()\n7: // end");
        assert_eq!(around(json!(-3)), "1 match:\n\na.kt\n7: // end");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
