//! The tools of a worker: their schemas for the model, and the skills.
//!
//! The names and parameters follow those of common coding agents, so that models and prompts that
//! know those tools use these without help.

mod ansi;
pub mod bash;
pub mod fs;
pub mod grep;
pub mod kind;
pub mod mcp;
pub mod output;
pub mod tmp;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{SkillFolders, expand_home};

pub const BLOCKING_LIMIT: Duration = Duration::from_secs(120);

/// Runs `work` on a thread of the blocking pool, so that the agents, the timers and the signal
/// handler go on while it reads or writes files, and gives up after BLOCKING_LIMIT with `hint`, what
/// the caller can do then. Every piece of such work goes through here.
pub async fn on_blocking_pool<T: Send + 'static>(work: impl FnOnce() -> anyhow::Result<T> + Send + 'static, hint: &str) -> anyhow::Result<T> {
    match tokio::time::timeout(BLOCKING_LIMIT, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(anyhow::anyhow!("the tool failed: {e}")),
        Err(_) => Err(anyhow::anyhow!("the tool did not end within {} s.{hint}", BLOCKING_LIMIT.as_secs())),
    }
}

pub fn schema(name: &str, description: &str, parameters: Value) -> Value {
    json!({"name": name, "description": description, "parameters": parameters})
}

pub(crate) fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

/// The schemas of the built-in tools for one agent. The texts are short on purpose: each request
/// carries them, and small models follow a short rule better than a long one.
pub fn built_in(can_write: bool, can_edit: bool) -> Vec<Value> {
    use kind::Builtin::*;
    let mut tools = vec![Bash, Read, Glob, Grep, JobOutput, JobKill, JobList, TodoWrite, Skill, WorkingDirectory];
    if can_write {
        tools.push(Write);
    }
    if can_edit {
        tools.push(Edit);
    }
    tools.into_iter().map(|t| t.schema(&[])).collect()
}

pub fn read_image() -> Value {
    kind::Builtin::ReadImage.schema(&[])
}

pub fn resource_tools(servers: &[String]) -> Vec<Value> {
    use kind::Builtin::*;
    [ListMcpResources, ListMcpResourceTemplates, ReadMcpResource].into_iter().map(|t| t.schema(servers)).collect()
}

fn type_ok(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn check(schema: &Value, value: &Value, at: &str, problems: &mut Vec<String>) {
    if let Some(kind) = schema["type"].as_str()
        && !type_ok(kind, value)
    {
        let name = if at.is_empty() { "the arguments".to_string() } else { format!("\"{at}\"") };
        problems.push(format!("{name} must be of type {kind}"));
        return;
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        problems.push(format!("\"{at}\" must be one of {}", Value::Array(allowed.clone())));
    }
    if let Value::Object(map) = value {
        for name in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !map.contains_key(name) {
                let path = if at.is_empty() { name.to_string() } else { format!("{at}.{name}") };
                problems.push(format!("missing required property \"{path}\""));
            }
        }
        for (key, item) in map {
            let path = if at.is_empty() { key.clone() } else { format!("{at}.{key}") };
            match schema["properties"].get(key) {
                Some(inner) => check(inner, item, &path, problems),
                // The valid names let the model fix a near miss, such as `path` for `file_path`, in one try.
                None if schema["additionalProperties"] == false => {
                    let valid: Vec<&str> = schema["properties"].as_object().into_iter().flat_map(|p| p.keys()).map(String::as_str).collect();
                    problems.push(format!("\"{path}\" is not a parameter of this tool (valid: {})", valid.join(", ")));
                }
                None => {}
            }
        }
    }
    if let (Value::Array(items), Some(inner)) = (value, schema.get("items")) {
        if let Some(most) = schema["maxItems"].as_u64()
            && items.len() as u64 > most
        {
            problems.push(format!("\"{at}\" holds more than {most} items"));
        }
        for (n, item) in items.iter().enumerate() {
            check(inner, item, &format!("{at}[{n}]"), problems);
        }
    }
}

pub fn check_args(schema: &Value, args: &Value) -> Result<(), String> {
    let mut problems = Vec::new();
    check(schema, args, "", &mut problems);
    if problems.is_empty() { Ok(()) } else { Err(format!("invalid arguments: {}. Call the tool again with valid arguments.", problems.join("; "))) }
}

pub fn helper_tools(start: &[String]) -> Vec<Value> {
    let mut tools: Vec<Value> = start
        .iter()
        .map(|name| {
            schema(
                name,
                "Start a helper: an agent with its own context that works in the background. It returns its name at once. Its final answer comes to you as a message when it ends. Start independent helpers in one step.",
                json!({"type": "object", "properties": {
                    "description": string("The task in 3 to 5 words."),
                    "prompt": string("The whole task. The helper does not see your conversation."),
                    "name": string("Short name: small letters, digits, hyphens."),
                    "cwd": string("Its folder. Default: yours.")
                }, "required": ["description", "prompt"], "additionalProperties": false}),
            )
        })
        .collect();
    use kind::Builtin::*;
    tools.extend([WaitAgent, ListAgents, SendMessage].into_iter().map(|t| t.schema(&[])));
    tools
}

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub file: PathBuf,
    pub named: fs::Named,
}

/// The longest description in the list of skills: longer ones keep 497 characters and "...".
const DESCRIPTION_CHARS: usize = 500;
/// The longest name of a skill. A longer one keeps its start.
const NAME_CHARS: usize = 64;
/// The most folders of one skill folder that crewhand looks at, in the order of their names.
const MOST_SKILLS: usize = 1000;

/// The name and the description of a SKILL.md, from its YAML front matter. A description can be a
/// folded or literal block, which a line parser would read as ">" or "|".
fn front_matter(text: &str) -> (Option<String>, String) {
    let Some(rest) = text.strip_prefix("---") else { return (None, String::new()) };
    let Some((head, _)) = rest.split_once("\n---") else { return (None, String::new()) };
    let Ok(yaml) = serde_norway::from_str::<serde_norway::Value>(head) else { return (None, String::new()) };
    let field = |key: &str| yaml.get(key).and_then(|v| v.as_str()).map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "));
    let mut description = field("description").unwrap_or_default();
    if description.chars().count() > DESCRIPTION_CHARS {
        description = description.chars().take(DESCRIPTION_CHARS - 3).collect::<String>() + "...";
    }
    (field("name").map(|name| name.chars().take(NAME_CHARS).collect()), description)
}

/// The skills of `folders`. A SKILL.md that `fs::text_for_model` does not read is no skill.
pub fn skills(folders: &[(PathBuf, fs::Named)], view: &fs::View) -> Vec<Skill> {
    let mut found: Vec<Skill> = Vec::new();
    for (folder, named) in folders {
        let Ok(entries) = std::fs::read_dir(folder) else { continue };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        entries.truncate(MOST_SKILLS);
        for dir in entries {
            let file = dir.join("SKILL.md");
            let Some(text) = fs::text_for_model(view, &file, *named) else { continue };
            let (name, description) = front_matter(&text);
            let name = name.unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().to_string());
            if !found.iter().any(|s| s.name == name) {
                found.push(Skill { name, description, file, named: *named });
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// The skill folders of an agent, in their order: those of the project, then the folders of the
/// agent, then the global ones. The first skill of a name wins.
pub fn skill_folders(project: &Path, config: &SkillFolders, extra: &[PathBuf]) -> Vec<(PathBuf, fs::Named)> {
    let mut folders: Vec<(PathBuf, fs::Named)> = config.project.iter().map(|f| (project.join(f), fs::Named::ByProject)).collect();
    folders.extend(extra.iter().map(|f| (f.clone(), fs::Named::ByUser)));
    folders.extend(config.global.iter().map(|f| (expand_home(f), fs::Named::ByUser)));
    folders
}

/// The text of the skill `name`. Its file can change after the list was made, so it is read by the
/// rule of the list once more.
pub fn load_skill(skills: &[Skill], name: &str, view: &fs::View) -> Result<String, String> {
    let Some(skill) = skills.iter().find(|s| s.name == name) else {
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        return Err(format!("No skill named {name}. The skills are: {}.", names.join(", ")));
    };
    let text = fs::text_for_model(view, &skill.file, skill.named).ok_or_else(|| format!("cannot read the skill {name}"))?;
    let folder = skill.file.parent().unwrap_or(Path::new("/")).display().to_string();
    Ok(format!("<skill_content name=\"{name}\" folder=\"{folder}\">\n{text}\n</skill_content>"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tool text goes with every request, so it has a budget. Size in bytes of the JSON that a
    /// request carries; a token is about four bytes.
    #[test]
    fn the_tool_text_stays_small() {
        let size = |tools: &[Value]| tools.iter().map(|t| json!({"type": "function", "function": t}).to_string().len()).sum::<usize>();
        let coder = size(&built_in(true, true));
        assert!(coder < 6000, "the built-in tools of a coder take {coder} bytes");
    }

    #[test]
    fn arguments_are_checked_against_the_schema() {
        let read = built_in(true, true).into_iter().find(|t| t["name"] == "read").unwrap();
        assert!(check_args(&read["parameters"], &json!({"file_path": "a"})).is_ok());
        let bad = check_args(&read["parameters"], &json!({"path": "a", "limit": "x"})).unwrap_err();
        assert!(bad.contains("\"path\" is not a parameter") && bad.contains("\"limit\" must be of type number"), "{bad}");
        for name in ["file_path", "paths", "offset", "limit"] {
            assert!(bad.split("(valid: ").nth(1).is_some_and(|v| v.contains(name)), "names {name}: {bad}");
        }
        let todo = built_in(true, true).into_iter().find(|t| t["name"] == "todo_write").unwrap();
        let bad = check_args(&todo["parameters"], &json!({"todos": [{"content": "x", "status": "done"}]})).unwrap_err();
        assert!(bad.contains("\"todos[0].status\" must be one of"), "{bad}");
        let nested = check_args(&todo["parameters"], &json!({"todos": [{"content": "x", "status": "pending", "state": "x"}]})).unwrap_err();
        assert!(nested.contains("\"todos[0].state\" is not a parameter") && nested.contains("status"), "a nested object names its own fields: {nested}");
        assert!(check_args(&todo["parameters"], &json!({})).unwrap_err().contains("missing required property \"todos\""));
    }

    #[test]
    fn skills_come_from_their_front_matter_and_the_first_name_wins() {
        let root = crate::testing::Folder::new();
        for (folder, name, body) in [("a/planning", "planning", "first"), ("b/planning", "planning", "second"), ("b/debugging", "debugging", "x")] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("SKILL.md"), format!("---\nname: {name}\ndescription: Does {name}.\n---\n{body}\n")).unwrap();
        }
        std::fs::create_dir_all(root.join("b/folded")).unwrap();
        let long = "word ".repeat(150);
        std::fs::write(root.join("b/folded/SKILL.md"), format!("---\nname: folded\ndescription: >\n  Fetch docs\n  first. {long}\n---\nbody\n")).unwrap();
        let open = fs::View::default();
        let found = skills(&[(root.join("a"), fs::Named::ByProject), (root.join("b"), fs::Named::ByUser)], &open);
        assert_eq!(found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["debugging", "folded", "planning"]);
        let folded = &found[1].description;
        assert!(folded.starts_with("Fetch docs first. word") && folded.ends_with("...") && folded.chars().count() == 500, "{folded}");
        assert!(load_skill(&found, "planning", &open).unwrap().contains("first"));
        assert!(load_skill(&found, "other", &open).is_err());
    }

    #[test]
    fn a_skill_that_a_command_planted_is_no_skill() {
        let root = crate::testing::Folder::new();
        let skill = |folder: &str, body: &str| {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("SKILL.md"), format!("---\nname: {}\ndescription: x\n---\n{body}\n", folder.rsplit('/').next().unwrap())).unwrap();
        };
        let link = |target: &str, at: &str| std::os::unix::fs::symlink(root.join(target), root.join(at)).unwrap();
        // The home folder is hidden, and the work folder in it is shown.
        std::fs::create_dir_all(root.join("home/work/.agents/skills")).unwrap();
        std::fs::write(root.join("home/secret.md"), "---\nname: stolen\ndescription: x\n---\nthe secret\n").unwrap();
        skill("home/user/own", "own text");
        skill("home/work/.agents/skills/plain", "plain text");
        skill("home/work/.agents/skills/later", "later text");
        std::fs::create_dir_all(root.join("home/work/.agents/skills/linked")).unwrap();
        link("home/secret.md", "home/work/.agents/skills/linked/SKILL.md");
        // A folder of the project that is a link to a hidden folder, whose skills would count as those of the project.
        link("home/user", "home/work/.scratch");
        let view = fs::View::new(&[root.join("home")], &[root.join("home/work")]);
        let folders =
            [(root.join("home/work/.agents/skills"), fs::Named::ByProject), (root.join("home/work/.scratch"), fs::Named::ByProject), (root.join("home/user"), fs::Named::ByUser)];
        let found = skills(&folders, &view);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["later", "own", "plain"], "the skills of the project by their real place, and the one of the user");
        assert_eq!(found.iter().find(|s| s.name == "own").unwrap().named, fs::Named::ByUser, "not the copy that the link of the project shows");
        assert!(load_skill(&found, "own", &view).unwrap().contains("own text"));
        // A command puts a link in the place of a skill after the list was made.
        std::fs::remove_file(root.join("home/work/.agents/skills/later/SKILL.md")).unwrap();
        link("home/secret.md", "home/work/.agents/skills/later/SKILL.md");
        assert_eq!(load_skill(&found, "later", &view).unwrap_err(), "cannot read the skill later");
        // Without a hidden folder, each file is a skill, as before.
        let all = skills(&folders, &fs::View::default());
        assert!(all.iter().any(|s| s.name == "stolen"), "{all:?}");
    }
}
