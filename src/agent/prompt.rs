//! The prompt that the harness builds itself from the texts of `prompts`: the system prompt with
//! the rules for the tools after the persona, the instruction files of the repository, the facts
//! of the session and the list of skills.

use std::path::{Path, PathBuf};

use crate::config::{InstructionFiles, expand_home};
use crate::prompts::{Prompts, Text};
use crate::tools::kind::Tool;

pub(super) fn rules(prompts: &Prompts, names: &[&str], start_tools: &[&str]) -> String {
    let has = |n: &str| names.contains(&n);
    let mut out = vec![prompts.get(Text::RuleExitCode).to_string(), prompts.get(Text::RuleRead).to_string()];
    if has("edit") || has("write") {
        out.push(prompts.get(Text::RuleChange).to_string());
    }
    out.push(prompts.get(Text::RuleSearch).to_string());
    out.push(prompts.get(Text::RuleParallel).to_string());
    out.push(prompts.get(Text::RuleFacts).to_string());
    out.push(prompts.get(Text::RuleJobs).to_string());
    if !start_tools.is_empty() {
        out.push(prompts.fill(Text::RuleHelpers, &[("tools", &start_tools.join(", "))]));
    }
    out.join("\n\n")
}

/// The instruction files: the global ones of the config, then those of each folder from the root
/// of the repository down to the work folder.
pub(super) fn instructions(cwd: &Path, git_root: Option<&Path>, config: &InstructionFiles) -> String {
    let mut files: Vec<PathBuf> = config.global.iter().map(|f| expand_home(f)).collect();
    let root = git_root.unwrap_or(cwd);
    let mut folders = vec![cwd.to_path_buf()];
    let mut at = cwd;
    while at != root {
        match at.parent() {
            Some(p) if p.starts_with(root) => {
                folders.push(p.to_path_buf());
                at = p;
            }
            _ => break,
        }
    }
    folders.reverse();
    for folder in folders {
        files.extend(config.names.iter().map(|n| folder.join(n)));
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = String::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let text = text.trim().to_string();
        if text.is_empty() || seen.contains(&text) {
            continue;
        }
        out += &format!("Instructions from {}:\n\n{text}\n\n", file.display());
        seen.push(text);
    }
    out
}

impl super::Agent {
    fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().filter_map(|t| t["name"].as_str()).collect()
    }

    pub(super) fn system_prompt(&self) -> String {
        let names = self.tool_names();
        let start: Vec<String> = self.kinds.iter().filter(|k| matches!(k, Tool::StartHelper(_))).map(Tool::name).collect();
        let start: Vec<&str> = start.iter().map(String::as_str).collect();
        let prompts = &self.shared.prompts;
        let rules = rules(prompts, &names, &start);
        let mut text = prompts.fill(Text::System, &[("persona", self.persona.trim()), ("rules", &rules)]);
        for client in &self.shared.mcp {
            let offered = client.tools.iter().any(|t| self.tools.iter().any(|o| o["name"] == t["name"]));
            if let (true, Some(about)) = (offered, &client.instructions) {
                text += "\n\n";
                text += &prompts.fill(Text::McpServer, &[("name", &client.name), ("instructions", about.trim())]);
            }
        }
        text
    }

    pub(super) fn session_facts(&self, again: bool) -> String {
        let prompts = &self.shared.prompts;
        let policy = if self.shared.writable {
            // The places come from the rule of the /tmp mapping, so the text names exactly them.
            let places: Vec<String> = self.shared.tmp.writable_places().iter().map(|p| format!("in {p}")).collect();
            let more = match places.as_slice() {
                [] => String::new(),
                [one] => format!(" and {one}"),
                [first @ .., last] => format!(", {} and {last}", first.join(", ")),
            };
            prompts.fill(Text::PolicyWrite, &[("root", &self.shared.cwd.display().to_string()), ("places", &more)])
        } else {
            prompts.get(Text::PolicyReadOnly).to_string()
        };
        let lead = prompts.get(if again { Text::SessionFactsLeadAgain } else { Text::SessionFactsLead });
        prompts.fill(Text::SessionFacts, &[("lead", lead), ("cwd", &self.cwd.display().to_string()), ("policy", &policy)])
    }

    pub(super) fn skill_catalog(&self, again: bool) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let list: Vec<String> = self.skills.iter().map(|s| format!("- `{}`: {}", s.name, s.description)).collect();
        // The words of the catalog ask strongly: a weaker request made models load fewer skills.
        let prompts = &self.shared.prompts;
        let lead = prompts.get(if again { Text::SkillCatalogLeadAgain } else { Text::SkillCatalogLead });
        Some(prompts.fill(Text::SkillCatalog, &[("lead", lead), ("skills", &list.join("\n"))]))
    }
}
