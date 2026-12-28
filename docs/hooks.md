# Hooks and command tools

An agent works in a loop: it asks the model, runs the tools that the model calls, and asks again, until the model answers without a tool call. A hook is a program that runs at one point of this loop. A command tool is a program that the model can call as a tool. Both are entries of the configuration. With them you can guard, steer and extend your workers without a change of crewhand.

A worker has one main agent. The main agent can start helpers, which are more agents in the same process (see [helpers](config.md#helpers)). Each agent has its own session and its own loop.

## Common rules

- `command` is the program and its arguments. No shell runs it. If you need a shell, use `[sh, -c, '...']`. A relative program path such as `./policy.sh` starts in the folder where `crewhand run` starts.
- The program starts in the work folder of the worker. It gets one JSON object on its standard input, and answers on its standard output. It runs outside the sandbox, and the commands of the worker can write the work folder. So keep the program and each script that it loads outside the work folder, and give their full paths.
- The program runs in a process group of its own. After `timeout_secs` the group gets SIGTERM, and SIGKILL 3 seconds later. The default is 30 for a hook and 600 for a command tool. The smallest value is 1.
- The program can print at most `tool_output.file_bytes` bytes on each of standard output and standard error. A program that prints more fails.
- The answer of a hook is one JSON object. An empty output means "nothing to do". An answer with an unknown field counts as a broken answer. The answer of a command tool is plain text.
- A program written in Rust can use the types of the crate `crewhand-protocol` of this repository. `hooks::Heard` reads the input of a hook, and `hooks::ToolCall` reads the input of a command tool. `hooks::Decision`, `hooks::Note`, `hooks::Next`, `hooks::ForSummary`, `hooks::AfterSummary` and `hooks::Nothing` write the answers of hooks.
- `helpers: false` keeps the entry from the helpers of the main agent. The default is `true`.
- Several hooks of one event run in the order of the configuration.

## before_tool

Before each tool call, crewhand checks the arguments against the schema of the tool and then runs the hook. It does not check the arguments of an MCP tool, because the MCP server does that. The hook allows, corrects or denies the call. A denied call does not run, and the model gets `Error: REASON` as its result.

```yaml
hooks:
  - event: before_tool
    command: [./policy.sh]
    tools: [write, edit, bash, 'mcp__*']   # glob patterns of tool names. Empty or missing: all tools.
```

Input:

```json
{"event": "before_tool", "session_id": "session-…", "cwd": "/work/sub", "tool": "write",
 "arguments": {"file_path": "/work/sub/a.txt", "content": "…"}}
```

`cwd` is the current folder of the agent. A relative path in the arguments starts there. If the configuration names a folder for the `/tmp` of the commands (`sandbox.tmp_dir`), the hook gets a path under `/tmp` of a built-in tool as a path in that folder.

A built-in tool also takes a wrong name of a parameter if the name has one meaning and the call lacks the right name. Such a name is an alias, such as `path` for `file_path`, or the same name in another style, such as `filePath` or `timeout_ms`. The hook sees the right name, so a guard needs to know only the names of the schema.

The output is one of these:

```json
{"decision": "allow"}
{"decision": "allow", "arguments": {"file_path": "/work/sub/b.txt", "content": "…"}}
{"decision": "deny", "reason": "The path is outside the folders of this task."}
```

An empty output allows the call.

An allow with `arguments` corrects the call: it runs with these arguments in place of its own. They replace all arguments, so give each one that the call needs. crewhand checks them against the schema of the tool again, except for an MCP tool. If they do not fit, it denies the call. crewhand does not map a path in them to the `/tmp` folder of the commands again, so give the path in the form that the hook got. crewhand does not tell the model about the correction. The call of the model stays in its history, and the session records the arguments that ran (see [sessions](sessions.md)). The `after_tool` hooks see the corrected arguments.

Every hook sees the arguments that run. A hook sees the call as the hooks before it left it. After a correction, crewhand asks each other hook again, with the new arguments, also the hooks that came earlier in the order. So a guard always judges the final call, whatever its place in the list. crewhand does not ask a hook again about its own correction. If a call is already right, a hook that corrects calls must allow it or give the same arguments back. Otherwise two such hooks can change the call until crewhand denies it. If the hooks change one call more than 8 times, they disagree, and crewhand denies the call.

The hook fails closed. If the program cannot start, ends with a status other than 0, passes its time limit, or prints anything other than one of the answers above, crewhand denies the call, and the model reads that the hook could not check it. An `arguments` value that is not a JSON object also counts as a broken answer. The first hook that denies a call decides, and the hooks after it do not run.

## after_tool

crewhand runs the hook after each tool call, also after a denied call or an unknown tool, but not after a call whose arguments are not JSON. The hook can add a note to the result. The model reads the result, an empty line and the note.

Input:

```json
{"event": "after_tool", "session_id": "…", "cwd": "/work", "tool": "bash",
 "arguments": {"command": "cargo build"}, "result": "error[E0412]: cannot find type `Config` …", "is_error": false, "ran": true}
```

`ran` is false for a call that did not run: a hook or crewhand refused it, and `result` says why.

Output: `{"note": "TEXT"}`, or an empty output for no note.

The hook fails open: after a failure, crewhand prints a warning on standard error, and the result stays as it is. Each hook sees the result with the notes of the hooks before it.

## after_answer

crewhand runs the hook after an answer of the model without tool calls, before that answer becomes the final answer. If the length limit of the model cut the answer and crewhand asks for the rest, the hook does not run yet. If helpers still work, the agent waits for them first, and the hook sees the answer that comes after. The hook can send a message. The agent then goes on with it as the next user message. An answer has no tool, so an `after_answer` hook has no `tools` list.

Input:

```json
{"event": "after_answer", "session_id": "…", "cwd": "/work", "text": "Status: done …", "cut_at_limit": false}
```

If no hook sends a message, the turn ends with the report in `text`. If `notes.continue_after_limit` is on and the length limit of the model cuts the report, crewhand first asks for the rest. When no more rest comes, the hook runs, and `text` holds the answers joined. If the limit cut the report and its rest did not arrive, `cut_at_limit` is true.

Output: `{"continue": "MESSAGE"}`, or an empty output to accept the answer.

The hook fails open. If several hooks send a message, the first one counts. A hook that always sends a message keeps the agent in a loop, so the program must decide when the answer is good enough, for example with a count in a file.

## before_compact and after_compact

crewhand compacts a long history. First it cuts long tool results to their start and end. If that is not enough, the model writes a summary, and the summary replaces the older messages. These hooks run around such a summary, not around a cut of tool results. They run for helpers too, unless the entry has `helpers: false`.

After a summary, the model has:

- The system prompt, which never leaves the history.
- The summary.
- The newest messages, up to a share of the context window, with long tool results cut.
- The facts of the session and the list of skills, again.

Everything older is only in the summary, in the words of the model: the task, the instruction files such as `AGENTS.md`, and the task list of `todo_write`. A hook can bring back what must not get lost.

`before_compact` runs before the request for the summary. It can add instructions for the summary, such as "Keep the path of each file that you changed." They go after the request.

```json
{"event": "before_compact", "session_id": "…", "cwd": "/work"}
```

Output: `{"instructions": "TEXT"}`, or an empty output.

`after_compact` runs after the summary replaced the older messages. It gets the summary, and it can add a message, which the model reads after the summary and the facts of the session. For example, give it the key part of the task.

```json
{"event": "after_compact", "session_id": "…", "cwd": "/work", "summary": "## Primary Request and Intent …"}
```

Output: `{"message": "TEXT"}`, or an empty output.

Both hooks fail open. If several hooks give a text, the model reads all the texts, in the order of the hooks. A hook cannot stop a compaction, because without it the next request can be too long for the context window. Each hook delays the compaction by its time limit at most. A hook of these events has no `tools` list.

## run_start and run_end

A run is one call of `crewhand run`, also with `--resume`. `run_start` runs before the first request of the main agent. `run_end` runs after the turn of the main agent ended, before crewhand prints the outcome. Helpers have no runs of their own. Use these hooks to write a log, to measure the time or to tell someone. They cannot change the run.

Input of `run_start`:

```json
{"event": "run_start", "session_id": "session-…", "cwd": "/work"}
```

Input of `run_end`:

```json
{"event": "run_end", "session_id": "session-…", "cwd": "/work", "status": "completed", "text": "Status: done …"}
```

`status` is one of `completed`, `malformed`, `failed`, `no_service`, `refused` and `timed_out`, as in the outcome of `crewhand run` (see [the command line](cli.md)). `text` is the report, empty unless the turn completed. If the length limit of the model cut the report and its rest did not arrive, the input also has `cut_at_limit`, as `true`. If the turn did not complete, the input also has `error`.

Output: nothing, or `{}`.

The hooks fail open: after a failure, crewhand prints a warning on standard error, and the run goes on as it is. A hook of these events has no `tools` list. If a signal stops crewhand, `run_end` does not run, because the caller that sent the signal wants the worker to end at once.

## Command tools

A command tool is a tool for the model that a program runs.

```yaml
tools:
  - name: ask_lead
    description: Ask the lead of your team one question, and wait for the answer.
    parameters:
      type: object
      properties: {question: {type: string, description: The question, with its facts.}}
      required: [question]
    command: [./ask-lead.sh]
    timeout_secs: 900
    helpers: false
```

The name must not be the name of a built-in tool, and it must not start with `mcp__` or `start_`. `parameters` is a JSON schema. Without it the tool takes no arguments.

Input:

```json
{"tool": "ask_lead", "arguments": {"question": "…"}, "cwd": "/work", "session_id": "…"}
```

Output: the standard output is the result, as plain text. If the program ends with a status other than 0, the model gets a tool error with the last 3 lines of the standard error. If the program passes its time limit, the tool error names the limit.

A command tool runs alone, not at the same time as other calls of the same answer, because it can change something.

## Hooks in Rust

Code that uses crewhand as a library can add hooks and tools in Rust. Implement the trait `hooks::Extension` and pass it in `worker::Setup::extensions`. Its hooks run before those of the configuration.
