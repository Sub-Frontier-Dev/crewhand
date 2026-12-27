//! The texts that the harness writes for a model: the system prompt, the reminders, the
//! compaction request, the notes and the messages of the loop. Each text is a file in `prompts/`,
//! built into the binary, with placeholders such as `{name}` that the code fills. The config can
//! replace a text by its name, and `Config::check` refuses a text that drops or adds a placeholder.
//!
//! The description of a tool lives with its schema in `tools::kind`.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

macro_rules! texts {
    ($($(#[$doc:meta])* $name:ident = $file:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Text {
            $($(#[$doc])* $name,)*
        }

        const TABLE: &[(Text, &str, &str)] = &[$((Text::$name, $file, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/prompts/", $file, ".md"))),)*];
    };
}

texts! {
    /// The start of the system prompt: `{persona}` and `{rules}`.
    System = "system",
    RuleExitCode = "rule-exit-code",
    RuleRead = "rule-read",
    /// For an agent with `edit` or `write`.
    RuleChange = "rule-change",
    RuleSearch = "rule-search",
    RuleParallel = "rule-parallel",
    RuleFacts = "rule-facts",
    RuleJobs = "rule-jobs",
    /// For an agent with helpers: `{tools}`.
    RuleHelpers = "rule-helpers",
    /// The instructions of an MCP server in the system prompt: `{name}`, `{instructions}`.
    McpServer = "mcp-server",
    /// The instruction files: `{files}`.
    Instructions = "instructions",
    /// The facts of the session: `{lead}`, `{cwd}`, `{policy}`.
    SessionFacts = "session-facts",
    SessionFactsLead = "session-facts-lead",
    SessionFactsLeadAgain = "session-facts-lead-again",
    /// `{root}` and `{places}`, the other writable places.
    PolicyWrite = "policy-write",
    PolicyReadOnly = "policy-read-only",
    /// `{lead}` and `{skills}`.
    SkillCatalog = "skill-catalog",
    SkillCatalogLead = "skill-catalog-lead",
    SkillCatalogLeadAgain = "skill-catalog-lead-again",
    CompactionRequest = "compaction-request",
    CompactionPreamble = "compaction-preamble",
    RepeatGentle = "repeat-gentle",
    /// `{tool}`, `{count}`.
    RepeatRefused = "repeat-refused",
    /// `{tool}`, `{count}`, `{arguments}`, `{next}`.
    RepeatWarning = "repeat-warning",
    /// `{minutes}`.
    NoteTime = "note-time",
    /// `{percent}`, `{used}`, `{window}`.
    NoteContext = "note-context",
    /// After an answer without a text that the length limit cut.
    NoteContinue = "note-continue",
    /// After an answer that the length limit cut and whose whole lines stay in the report: `{end}`.
    NoteContinueReport = "note-continue-report",
    /// After an answer that the length limit cut before the end of its first line: `{end}`.
    NoteContinueLine = "note-continue-line",
    /// After a tool call in place of the rest of a report.
    NoteReportAnew = "note-report-anew",
    /// `{name}`, `{report}`.
    HelperFinished = "helper-finished",
    /// The report of a helper whose end is missing: `{name}`, `{report}`.
    HelperCut = "helper-cut",
    /// `{name}`, `{error}`.
    HelperFailed = "helper-failed",
    /// `{minutes}`, `{names}`.
    HelpersStillRun = "helpers-still-run",
    /// The result of a call whose arguments are not JSON: `{error}`, `{arguments}`.
    MalformedCall = "malformed-call",
    /// The start of the digest of a long tool output that a file keeps: `{bytes}`, `{lines}`, `{path}`.
    ToolOutputKept = "tool-output-kept",
    /// The start of the digest of a long tool output that no file could keep: `{bytes}`, `{lines}`, `{reason}`.
    ToolOutputLost = "tool-output-lost",
}

impl Text {
    /// The name of the text, as in its file and in the config.
    pub fn name(self) -> &'static str {
        row(self).1
    }

    /// The built-in text.
    pub fn default_text(self) -> &'static str {
        let text = row(self).2;
        text.strip_suffix('\n').unwrap_or(text)
    }
}

fn row(text: Text) -> &'static (Text, &'static str, &'static str) {
    TABLE.iter().find(|(t, _, _)| *t == text).expect("each text has a row")
}

/// The placeholders of a text, in their order, each once.
fn placeholders(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some((_, after)) = rest.split_once('{') {
        let len = after.find(|c: char| !(c.is_ascii_lowercase() || c == '_')).unwrap_or(after.len());
        if let Some((name, behind)) = after.split_at_checked(len)
            && !name.is_empty()
            && behind.starts_with('}')
            && !found.contains(&name)
        {
            found.push(name);
        }
        rest = after;
    }
    found
}

/// A text with each `{key}` of `values` replaced, in one pass, so that a value that holds a
/// placeholder stays as it is.
pub fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        out.push_str(before);
        let filled = after.split_once('}').and_then(|(key, behind)| values.iter().find(|(k, _)| *k == key).map(|(_, v)| (behind, v)));
        match filled {
            Some((behind, value)) => {
                out.push_str(value);
                rest = behind;
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The texts of one worker: the built-in ones, with the replacements of the config.
#[derive(Clone, Debug, Default)]
pub struct Prompts {
    replaced: BTreeMap<String, String>,
}

impl Prompts {
    /// The texts with the replacements of the config, by name. `check` tells whether they fit.
    pub fn new(replaced: &BTreeMap<String, String>) -> Prompts {
        Prompts { replaced: replaced.clone() }
    }

    /// Refuses a replacement of a text that does not exist, or one whose placeholders differ.
    pub fn check(replaced: &BTreeMap<String, String>) -> Result<()> {
        for (name, text) in replaced {
            let Some((which, _, _)) = TABLE.iter().find(|(_, n, _)| n == name) else {
                let names: Vec<&str> = TABLE.iter().map(|(_, n, _)| *n).collect();
                bail!("prompts.{name} is no text of the harness. The texts are: {}", names.join(", "));
            };
            let mut want = placeholders(which.default_text());
            let mut got = placeholders(text);
            want.sort_unstable();
            got.sort_unstable();
            if want != got {
                bail!("prompts.{name} must use the placeholders {{{}}}, and no others", want.join("}, {"));
            }
        }
        Ok(())
    }

    /// The text, replaced or built in.
    pub fn get(&self, text: Text) -> &str {
        self.replaced.get(text.name()).map_or(text.default_text(), String::as_str)
    }

    /// The text with its placeholders filled.
    pub fn fill(&self, text: Text, values: &[(&str, &str)]) -> String {
        fill(self.get(text), values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_text_has_its_file_and_one_final_newline() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("prompts");
        let mut files: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().trim_end_matches(".md").to_string()).collect();
        files.sort();
        let mut names: Vec<String> = TABLE.iter().map(|(_, n, _)| n.to_string()).collect();
        names.sort();
        assert_eq!(files, names, "a file without a text, or a text without a file");
        for (text, name, raw) in TABLE {
            assert!(raw.ends_with('\n') && !raw.ends_with("\n\n"), "{name} must end with one newline");
            assert!(!text.default_text().is_empty() && !raw.contains('\r'), "{name}");
        }
    }

    #[test]
    fn placeholders_fill_in_one_pass() {
        assert_eq!(fill("a {x} b {y} {x}", &[("x", "1"), ("y", "{x}")]), "a 1 b {x} 1");
        assert_eq!(fill("{unknown} {", &[("x", "1")]), "{unknown} {");
        assert_eq!(placeholders("{a} {b_c} {a} {Up} {}"), ["a", "b_c"]);
        assert_eq!(
            Prompts::default().fill(Text::NoteContext, &[("percent", "5"), ("used", "1"), ("window", "20")]),
            "Context note: 5% of your context window is in use (1 of 20 tokens)."
        );
    }

    #[test]
    fn a_replaced_text_must_keep_its_placeholders() {
        let one = |name: &str, text: &str| Prompts::check(&[(name.to_string(), text.to_string())].into_iter().collect());
        assert!(one("note-time", "About {minutes} minutes passed.").is_ok());
        assert!(one("note-time", "Time is up.").unwrap_err().to_string().contains("{minutes}"));
        assert!(one("note-time", "{minutes} {hours}").is_err(), "a placeholder that the code does not fill");
        assert!(one("note-tim", "x").unwrap_err().to_string().contains("note-time"), "an unknown name lists the names");
        let replaced = Prompts::new(&[("rule-facts".to_string(), "Check facts.".to_string())].into_iter().collect());
        assert_eq!(replaced.get(Text::RuleFacts), "Check facts.");
        assert_eq!(replaced.get(Text::RuleJobs), Text::RuleJobs.default_text());
    }
}
