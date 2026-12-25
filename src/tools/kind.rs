//! The kinds of tools, and the one table of the built-in tools: for each its name, whether it
//! only reads, and its schema. A tool name from the model is parsed here once, into a `Tool`. The
//! rest of the harness works with that type, and no other place matches a tool name. It also owns
//! the other names of parameters that a call of a built-in tool may use (`fix_names`).

use serde_json::{Value, json};

use super::{schema, string};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
    Bash,
    Read,
    Glob,
    Grep,
    JobOutput,
    JobKill,
    JobList,
    TodoWrite,
    Skill,
    WorkingDirectory,
    Write,
    Edit,
    ReadImage,
    ListMcpResources,
    ListMcpResourceTemplates,
    ReadMcpResource,
    WaitAgent,
    ListAgents,
    SendMessage,
}

/// Whether a call only reads. The calls of one answer that only read run at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Change,
}

/// What happens to a long result of a tool. `tools::output` keeps it in a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongOutput {
    /// The dispatch keeps a long result in a file and gives the model its digest.
    Digest,
    /// The tool handles a long output itself, as a command streams it into a file.
    Own,
    /// The result goes to the model whole: the tool has its own limit, or its text is the point.
    Whole,
}

/// One row of the table. The schema of the resource tools names the MCP servers that offer resources.
pub struct Spec {
    pub tool: Builtin,
    pub name: &'static str,
    pub access: Access,
    pub long: LongOutput,
    schema: fn(&[String]) -> Value,
}

pub const TABLE: [Spec; 19] = [
    Spec { tool: Builtin::Bash, name: "bash", access: Access::Change, long: LongOutput::Own, schema: schema_bash },
    Spec { tool: Builtin::Read, name: "read", access: Access::Read, long: LongOutput::Whole, schema: schema_read },
    Spec { tool: Builtin::Glob, name: "glob", access: Access::Read, long: LongOutput::Digest, schema: schema_glob },
    Spec { tool: Builtin::Grep, name: "grep", access: Access::Read, long: LongOutput::Digest, schema: schema_grep },
    Spec { tool: Builtin::JobOutput, name: "job_output", access: Access::Read, long: LongOutput::Own, schema: schema_job_output },
    Spec { tool: Builtin::JobKill, name: "job_kill", access: Access::Change, long: LongOutput::Whole, schema: schema_job_kill },
    Spec { tool: Builtin::JobList, name: "job_list", access: Access::Read, long: LongOutput::Whole, schema: schema_job_list },
    Spec { tool: Builtin::TodoWrite, name: "todo_write", access: Access::Change, long: LongOutput::Whole, schema: schema_todo_write },
    Spec { tool: Builtin::Skill, name: "skill", access: Access::Read, long: LongOutput::Whole, schema: schema_skill },
    Spec { tool: Builtin::WorkingDirectory, name: "working_directory", access: Access::Change, long: LongOutput::Whole, schema: schema_working_directory },
    Spec { tool: Builtin::Write, name: "write", access: Access::Change, long: LongOutput::Whole, schema: schema_write },
    Spec { tool: Builtin::Edit, name: "edit", access: Access::Change, long: LongOutput::Whole, schema: schema_edit },
    Spec { tool: Builtin::ReadImage, name: "read_image", access: Access::Change, long: LongOutput::Whole, schema: schema_read_image },
    Spec { tool: Builtin::ListMcpResources, name: "list_mcp_resources", access: Access::Read, long: LongOutput::Digest, schema: schema_list_mcp_resources },
    Spec {
        tool: Builtin::ListMcpResourceTemplates,
        name: "list_mcp_resource_templates",
        access: Access::Read,
        long: LongOutput::Digest,
        schema: schema_list_mcp_resource_templates,
    },
    Spec { tool: Builtin::ReadMcpResource, name: "read_mcp_resource", access: Access::Read, long: LongOutput::Digest, schema: schema_read_mcp_resource },
    Spec { tool: Builtin::WaitAgent, name: "wait_agent", access: Access::Change, long: LongOutput::Whole, schema: schema_wait_agent },
    Spec { tool: Builtin::ListAgents, name: "list_agents", access: Access::Change, long: LongOutput::Whole, schema: schema_list_agents },
    Spec { tool: Builtin::SendMessage, name: "send_message", access: Access::Change, long: LongOutput::Whole, schema: schema_send_message },
];

impl Builtin {
    pub fn spec(self) -> &'static Spec {
        TABLE.iter().find(|s| s.tool == self).expect("each built-in tool has a row")
    }

    pub fn schema(self, servers: &[String]) -> Value {
        (self.spec().schema)(servers)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Builtin(Builtin),
    /// A tool of an MCP server, `mcp__SERVER__TOOL`.
    Mcp {
        server: String,
        tool: String,
    },
    StartHelper(String),
    /// A tool that an extension adds, such as a tool of the config that a program runs.
    Custom(String),
}

impl Tool {
    pub fn parse(name: &str) -> Option<Tool> {
        if let Some(spec) = TABLE.iter().find(|s| s.name == name) {
            return Some(Tool::Builtin(spec.tool));
        }
        if let Some(rest) = name.strip_prefix("mcp__") {
            let (server, tool) = rest.split_once("__")?;
            return Some(Tool::Mcp { server: server.to_string(), tool: tool.to_string() });
        }
        if name.starts_with("start_") {
            return Some(Tool::StartHelper(name.to_string()));
        }
        (!name.is_empty()).then(|| Tool::Custom(name.to_string()))
    }

    /// Whether an added tool, of the config or of an extension, may have the name `name`: no
    /// built-in, MCP or helper tool has it, and it is not empty.
    pub fn is_custom(name: &str) -> bool {
        Tool::parse(name) == Some(Tool::Custom(name.to_string()))
    }

    pub fn name(&self) -> String {
        match self {
            Tool::Builtin(b) => b.spec().name.to_string(),
            Tool::Mcp { server, tool } => format!("mcp__{server}__{tool}"),
            Tool::StartHelper(name) | Tool::Custom(name) => name.clone(),
        }
    }

    /// MCP tools only read: their servers answer each call alone. Helpers and added tools change
    /// the state of the agent, or may.
    pub fn access(&self) -> Access {
        match self {
            Tool::Builtin(b) => b.spec().access,
            Tool::Mcp { .. } => Access::Read,
            Tool::StartHelper(_) | Tool::Custom(_) => Access::Change,
        }
    }

    /// MCP tools and the tools of programs have no limit of their own, so their long results get a digest.
    pub fn long_output(&self) -> LongOutput {
        match self {
            Tool::Builtin(b) => b.spec().long,
            Tool::Mcp { .. } | Tool::Custom(_) => LongOutput::Digest,
            Tool::StartHelper(_) => LongOutput::Whole,
        }
    }

    pub fn is(&self, tool: Builtin) -> bool {
        *self == Tool::Builtin(tool)
    }
}

/// Names that models give a parameter of a built-in tool in place of the name of its schema.
const ALIASES: [(&str, &str); 1] = [("path", "file_path")];

/// The arguments of a call of a built-in tool with each name that its schema does not know put
/// right, where the name has one reading: an alias of a parameter, or a parameter in another
/// style, such as `filePath` for `file_path`, and the call lacks that parameter. None if no name
/// changes. `parameters` is the schema of the arguments.
pub fn fix_names(parameters: &Value, args: &Value) -> Option<Value> {
    let (Some(known), Some(given)) = (parameters["properties"].as_object(), args.as_object()) else { return None };
    let fold = |name: &str| name.replace('_', "").to_lowercase();
    let meant = |key: &str| {
        let mut found = known.keys().filter(|p| !given.contains_key(*p) && (fold(p) == fold(key) || ALIASES.contains(&(key, p.as_str()))));
        found.next().filter(|_| found.next().is_none())
    };
    let moves: Vec<(&String, &String)> = given.keys().filter(|k| !known.contains_key(*k)).filter_map(|k| meant(k).map(|p| (k, p))).collect();
    // Two names for one parameter have no single reading.
    let moves: Vec<&(&String, &String)> = moves.iter().filter(|(_, to)| moves.iter().filter(|(_, other)| other == to).count() == 1).collect();
    if moves.is_empty() {
        return None;
    }
    let mut fixed = given.clone();
    for (from, to) in moves {
        if let Some(value) = fixed.remove(*from) {
            fixed.insert((*to).clone(), value);
        }
    }
    Some(Value::Object(fixed))
}

fn schema_bash(_: &[String]) -> Value {
    schema(
        "bash",
        "Run a bash command in the sandbox. Returns its output (if long: its start, lines that look like a failure, its end and the file that keeps it whole) and `[exit code: N]` when it fails. Each call starts a new shell: use `workdir`, not `cd`. A command that runs past `timeoutMs` keeps running as a background job.",
        json!({"type": "object", "properties": {
                "command": string("The command."),
                "description": string("What it does, in 5 to 10 words."),
                "workdir": string("Folder to run in. Default: the current folder."),
                "timeoutMs": {"type": "number", "description": "Default 120000, at most 600000."},
                "run_in_background": {"type": "boolean", "description": "Return a job id at once."}
            }, "required": ["command"], "additionalProperties": false}),
    )
}

fn schema_read(_: &[String]) -> Value {
    schema(
        "read",
        "Read text files with line numbers. Give `file_path` for one file, or `paths` for up to 16 files at once. Use offset and limit for a part of a long file.",
        json!({"type": "object", "properties": {
                "file_path": string("One file."),
                "paths": {"type": "array", "items": {"type": "string"}, "maxItems": 16, "description": "Several files, each from its start."},
                "offset": {"type": "number", "description": "First line, from 1."},
                "limit": {"type": "number", "description": "Most lines. Default 2000."},
                "whole": {"type": "boolean", "description": "All of a long file. Only when you need every line."}
            }, "additionalProperties": false}),
    )
}

fn schema_glob(_: &[String]) -> Value {
    schema(
        "glob",
        "Find files by name pattern, such as `**/*.ts` or `src/*.kt`. A pattern without `/` matches at any depth. Newest first.",
        json!({"type": "object", "properties": {
                "pattern": string("The pattern."),
                "path": string("Folder to search. Default: the current folder.")
            }, "required": ["pattern"], "additionalProperties": false}),
    )
}

fn schema_grep(_: &[String]) -> Value {
    schema(
        "grep",
        "Search file contents with a regular expression. Returns matching lines with line numbers, grouped by file.",
        json!({"type": "object", "properties": {
                "pattern": string("The regular expression. `a|b` matches either."),
                "path": string("File or folder. Default: the current folder."),
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Several files or folders."},
                "include": string("File name filter, such as `*.ts`."),
                "context": {"type": "number", "description": "Lines to show around each match."},
                "limit": {"type": "number", "description": "Most matches to show."},
                "output": {"type": "string", "enum": ["lines", "files", "count"], "description": "`files`: matches per file. `count`: the total."}
            }, "required": ["pattern"], "additionalProperties": false}),
    )
}

fn schema_job_output(_: &[String]) -> Value {
    schema(
        "job_output",
        "Read the output of a background job. With `wait`, wait for its end.",
        json!({"type": "object", "properties": {
                "job_id": string("The job id."),
                "wait": {"type": "boolean"},
                "wait_for": string("A regex: wait until a new output line matches it, or the job ends."),
                "timeout_ms": {"type": "number", "description": "Most time to wait. Default 30000."}
            }, "required": ["job_id"], "additionalProperties": false}),
    )
}

fn schema_job_kill(_: &[String]) -> Value {
    schema(
        "job_kill",
        "Stop a background job.",
        json!({"type": "object", "properties": {"job_id": string("The job id."), "reason": string("Why.")}, "required": ["job_id"], "additionalProperties": false}),
    )
}

fn schema_job_list(_: &[String]) -> Value {
    schema("job_list", "List the background jobs.", json!({"type": "object", "properties": {}, "additionalProperties": false}))
}

fn schema_todo_write(_: &[String]) -> Value {
    schema(
        "todo_write",
        "Write your task list. Each call replaces the whole list.",
        json!({"type": "object", "properties": {"todos": {"type": "array", "items": {"type": "object", "properties": {
                "content": string("The task."),
                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
            }, "required": ["content", "status"], "additionalProperties": false}}}, "required": ["todos"], "additionalProperties": false}),
    )
}

fn schema_skill(_: &[String]) -> Value {
    schema(
        "skill",
        "Load a skill from the list of skills.",
        json!({"type": "object", "properties": {"name": string("The skill name.")}, "required": ["name"], "additionalProperties": false}),
    )
}

fn schema_working_directory(_: &[String]) -> Value {
    schema(
        "working_directory",
        "Show the current folder, or change it with `cd`. Relative paths of all tools start there.",
        json!({"type": "object", "properties": {"cd": string("Folder to enter. Omit to show the current one.")}, "additionalProperties": false}),
    )
}

fn schema_write(_: &[String]) -> Value {
    schema(
        "write",
        "Write a whole file. Read a file before you replace it. For a small change, use edit.",
        json!({"type": "object", "properties": {
                "file_path": string("The file."),
                "content": string("The whole new text.")
            }, "required": ["file_path", "content"], "additionalProperties": false}),
    )
}

fn schema_edit(_: &[String]) -> Value {
    schema(
        "edit",
        "Replace an exact text in a file. `old_string` must occur once, or set `replace_all`. Read the file first.",
        json!({"type": "object", "properties": {
                "file_path": string("The file."),
                "old_string": string("The exact text to replace."),
                "new_string": string("The new text. Empty deletes."),
                "replace_all": {"type": "boolean"}
            }, "required": ["file_path", "old_string", "new_string"], "additionalProperties": false}),
    )
}

fn schema_read_image(_: &[String]) -> Value {
    schema(
        "read_image",
        "Look at a PNG, JPEG, WebP or GIF file.",
        json!({"type": "object", "properties": {"file_path": string("The image file.")}, "required": ["file_path"], "additionalProperties": false}),
    )
}

fn schema_list_mcp_resources(servers: &[String]) -> Value {
    let server = json!({"type": "string", "enum": servers, "description": "The MCP server."});
    schema(
        "list_mcp_resources",
        "List the resources of an MCP server.",
        json!({"type": "object", "properties": {"server": server, "cursor": string("From the last answer, for the next page.")}, "required": ["server"], "additionalProperties": false}),
    )
}

fn schema_list_mcp_resource_templates(servers: &[String]) -> Value {
    let server = json!({"type": "string", "enum": servers, "description": "The MCP server."});
    schema(
        "list_mcp_resource_templates",
        "List the resource templates of an MCP server.",
        json!({"type": "object", "properties": {"server": server, "cursor": string("From the last answer, for the next page.")}, "required": ["server"], "additionalProperties": false}),
    )
}

fn schema_read_mcp_resource(servers: &[String]) -> Value {
    let server = json!({"type": "string", "enum": servers, "description": "The MCP server."});
    schema(
        "read_mcp_resource",
        "Read one resource of an MCP server.",
        json!({"type": "object", "properties": {"server": server, "uri": string("The resource URI.")}, "required": ["server", "uri"], "additionalProperties": false}),
    )
}

fn schema_wait_agent(_: &[String]) -> Value {
    schema(
        "wait_agent",
        "Wait until a helper ends or sends a message. `timedOut: false` means a message is waiting for you.",
        json!({"type": "object", "properties": {"timeout_ms": {"type": "integer", "description": "10000 to 3600000. Default 30000."}}, "additionalProperties": false}),
    )
}

fn schema_list_agents(_: &[String]) -> Value {
    schema("list_agents", "List your helpers and whether they run.", json!({"type": "object", "properties": {}, "additionalProperties": false}))
}

fn schema_send_message(_: &[String]) -> Value {
    schema(
        "send_message",
        "Send a message to a helper. A helper that has ended goes on with it.",
        json!({"type": "object", "properties": {"agent": string("The helper name."), "message": string("The message.")}, "required": ["agent", "message"], "additionalProperties": false}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parameter_name_with_one_reading_is_put_right() {
        let fixed = |tool: Builtin, args: Value| fix_names(&tool.schema(&[])["parameters"], &args);
        for (tool, args, want) in [
            (Builtin::Read, json!({"path": "a.txt"}), json!({"file_path": "a.txt"})),
            (Builtin::Read, json!({"path": "a.txt", "offset": 3}), json!({"file_path": "a.txt", "offset": 3})),
            (Builtin::Read, json!({"filePath": "a.txt"}), json!({"file_path": "a.txt"})),
            (Builtin::Write, json!({"path": "a.txt", "content": "x"}), json!({"file_path": "a.txt", "content": "x"})),
            (
                Builtin::Edit,
                json!({"filePath": "a", "oldString": "x", "newString": "y", "replaceAll": true}),
                json!({"file_path": "a", "old_string": "x", "new_string": "y", "replace_all": true}),
            ),
            (Builtin::ReadImage, json!({"path": "a.png"}), json!({"file_path": "a.png"})),
            (Builtin::Bash, json!({"command": "ls", "timeout_ms": 5}), json!({"command": "ls", "timeoutMs": 5})),
            (Builtin::JobOutput, json!({"jobId": "j", "timeoutMs": 5}), json!({"job_id": "j", "timeout_ms": 5})),
        ] {
            assert_eq!(fixed(tool, args.clone()), Some(want), "{} {args}", tool.spec().name);
        }
        for (tool, args, why) in [
            (Builtin::Grep, json!({"pattern": "x", "path": "src"}), "a name that the schema knows"),
            (Builtin::Read, json!({"file_path": "a.txt", "path": "b.txt"}), "the parameter is there already"),
            (Builtin::Read, json!({"path": "a.txt", "filePath": "b.txt"}), "two names for one parameter"),
            (Builtin::Read, json!({"file": "a.txt"}), "a name of no parameter"),
            (Builtin::Bash, json!({"cmd": "ls"}), "a name of no parameter"),
            (Builtin::Read, json!("a.txt"), "arguments that are no object"),
        ] {
            assert_eq!(fixed(tool, args.clone()), None, "{why}: {args}");
        }
    }

    #[test]
    fn a_name_is_parsed_once_into_its_kind() {
        for spec in &TABLE {
            assert_eq!(Tool::parse(spec.name), Some(Tool::Builtin(spec.tool)));
            assert_eq!(Tool::parse(spec.name).unwrap().name(), spec.name);
            assert_eq!(spec.tool.schema(&["web".into()])["name"], spec.name, "the schema of {}", spec.name);
        }
        assert_eq!(Tool::parse("mcp__web__search_graph"), Some(Tool::Mcp { server: "web".into(), tool: "search_graph".into() }));
        assert_eq!(Tool::parse("start_researcher"), Some(Tool::StartHelper("start_researcher".into())));
        assert_eq!(Tool::parse("ask_planner"), Some(Tool::Custom("ask_planner".into())));
        assert_eq!(Tool::parse(""), None);
        assert_eq!(Tool::parse("mcp__web"), None);
        let reading: Vec<&str> = TABLE.iter().filter(|s| s.access == Access::Read).map(|s| s.name).collect();
        assert_eq!(reading, ["read", "glob", "grep", "job_output", "job_list", "skill", "list_mcp_resources", "list_mcp_resource_templates", "read_mcp_resource"]);
        assert_eq!(Tool::parse("mcp__web__lookup").unwrap().access(), Access::Read);
        assert_eq!(Tool::parse("start_x").unwrap().access(), Access::Change);
    }
}
