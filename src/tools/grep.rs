//! The grep tool: a search in the contents of the files that the view of the agent shows. This
//! module owns what a search returns and how much of it. The walk over the files and the read of
//! one file are those of the file tools in `fs`.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use super::fs::{View, base, files_below, head_bytes, read_bounded, walk_note};

const MOST_MATCHES: usize = 250;
/// The most bytes of one line in a grep result. Lines of plans and code are
/// often longer than a few hundred characters, and a cut line can lead to a wrong conclusion.
const GREP_LINE_BYTES: usize = 2000;

pub fn grep(cwd: &Path, view: &View, args: &Value) -> Result<String> {
    let pattern = args["pattern"].as_str().context("grep needs pattern")?;
    let regex = regex::Regex::new(pattern).with_context(|| format!("not a valid regular expression: {pattern}"))?;
    let root = base(cwd, args);
    let include = match args["include"].as_str() {
        Some(glob) => Some(globset::GlobBuilder::new(glob).build()?.compile_matcher()),
        None => None,
    };
    let (files, walk_cut) = if root.is_file() { (vec![root.clone()], false) } else { files_below(&root, view) };
    let shown_root = if root.is_file() { root.parent().unwrap_or(&root).to_path_buf() } else { root.clone() };
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let mut shown = 0;
    let mut total = 0;
    for file in files {
        if let Some(m) = &include
            && !m.is_match(file.file_name().unwrap_or_default())
            && !m.is_match(file.strip_prefix(&shown_root).unwrap_or(&file))
        {
            continue;
        }
        // A named file that cannot be read says why. A file of a walk that cannot is left out.
        let (bytes, _) = match read_bounded(view, &file) {
            Ok(read) => read,
            Err(e) if root.is_file() => return Err(e),
            Err(_) => continue,
        };
        if bytes.iter().take(8000).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (n, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                total += 1;
                if shown < MOST_MATCHES {
                    shown += 1;
                    let mut text = head_bytes(line, GREP_LINE_BYTES).to_string();
                    if text.len() < line.len() {
                        text.push_str(" (line truncated)");
                    }
                    let name = file.strip_prefix(&shown_root).unwrap_or(&file).display().to_string();
                    match groups.last_mut() {
                        Some((last, lines)) if *last == name => lines.push(format!("{}: {text}", n + 1)),
                        _ => groups.push((name, vec![format!("{}: {text}", n + 1)])),
                    }
                }
            }
        }
    }
    if total == 0 {
        return Ok(format!("No matches found{}", walk_note(walk_cut)));
    }
    let body: Vec<String> = groups.into_iter().map(|(name, lines)| format!("{name}\n{}", lines.join("\n"))).collect();
    let noun = if total == 1 { "match" } else { "matches" };
    if total > shown {
        return Ok(format!(
            "{total} {noun}, the first {shown} shown:\n\n{}\n\n[cut: narrow the pattern, the path or include to see the others.]{}",
            body.join("\n\n"),
            walk_note(walk_cut)
        ));
    }
    Ok(format!("{total} {noun}:\n\n{}{}", body.join("\n\n"), walk_note(walk_cut)))
}
