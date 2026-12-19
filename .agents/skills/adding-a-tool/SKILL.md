---
name: adding-a-tool
description: How to add or change a built-in tool of crewhand, a tool that runs in the harness itself, such as read or bash. It covers the one table of tools, access and parallel calls, the schema and its byte budget, the dispatch, the paths and the /tmp view, hooks, and the tests and goldens to update. Use before you add, rename or change a built-in tool. For a tool that a program runs, use the tools section of the config instead.
---

# Adding a built-in tool

First ask whether it must be built in. A tool that a program can do, with no state of the agent, is a command tool of the config (`tools:` in `docs/hooks.md`). It needs no code. A tool of another service is an MCP server. Build a tool into the harness only if it needs the state of the agent, such as its history, its jobs or its helpers, or if every user of crewhand needs it.

## 1. The table

`src/tools/kind.rs` holds one row per built-in tool: the `Builtin` variant, the name for the model, its `Access`, and its schema function. No other place matches a tool name. `Tool::parse` reads a name into a `Tool` once, and all code works with that type.

- Add the variant to `Builtin` and a row to `TABLE`. The compiler then names each `match` that must handle it. Do not add a `_` arm to get past it.
- `Access::Read` means the tool changes nothing, not the files, not the agent. Calls of one answer that only read run at the same time, so a tool with `Read` must be safe to run next to itself. Anything else is `Access::Change` and runs alone, in order.
- The name must not start with `mcp__` or `start_`, which name MCP tools and helper tools.

## 2. The schema

- The description is one or two short sentences. Each request carries every schema, and small models follow a short rule better than a long one. The test in `src/tools/mod.rs` holds the tools of a coder under a byte budget. Do not raise the budget to fit a long text. Make the text shorter.
- Name the parameters as common coding agents name them (`file_path`, `pattern`, `command`), so that prompts written for other harnesses work. A call with a name in another style, such as `filePath`, or with a name of `ALIASES` in `kind.rs` gets the name of the schema when that has one reading (`fix_names`). Add an alias there, not a second parameter, so that the schema stays small.
- Set `"additionalProperties": false` and list the required fields. `tools::check_args` checks each call against the schema before it runs, and a wrong argument gives a tool error that names it.

## 3. The code

- The code of the tool goes into `src/tools`, in the module of its kind (`fs.rs` for files, `bash.rs` for commands), or a new module with one job.
- Its arm goes into `src/agent/dispatch.rs`: `run_reading` for `Access::Read`, `execute` for `Access::Change`. A tool that reads files or walks folders runs through `dispatch::blocking`, which puts it on the blocking pool with a time limit.
- A tool that takes a path: add its keys to `TmpView::map_args` in `src/tools/tmp.rs`, so that /tmp means the same for the tool and for bash. A tool that writes checks the place with `fs::may_write`.
- Errors are `anyhow` errors. The dispatch turns them into `Error: ...` for the model. A short result or error text stays next to the code. A longer text for the model goes into `prompts/`.
- The `before_tool` hooks see the call before it runs, and the `after_tool` hooks after. Nothing to do for that, but say in `docs/hooks.md` what the arguments of the tool are if a policy hook must read a path.

## 4. The system prompt

If the model needs a rule to use the tool well, add a text to `prompts/` and to the table of `src/prompts.rs`, and add it in `agent/prompt.rs::rules` under the condition that the agent has the tool. Prefer a check in the harness over a rule in the prompt.

## 5. Tests

- A unit test of the tool code, next to it.
- `a_name_is_parsed_once_into_its_kind` in `kind.rs` lists the tools that only read. Update it on purpose.
- The schema budget test in `tools/mod.rs`.
- A new tool changes the tool list of each request, so every golden transcript changes. That is a change for scratchcrew. Read `.agents/skills/golden-transcripts/SKILL.md` before you update them, and name the change in the commit.
- If scratchcrew must not get the tool, it needs a config switch that is off by default. Then the goldens stay as they are.

## 6. Docs

Add the tool to the list in `README.md` and to `docs/architecture.md` if it changes the loop.
