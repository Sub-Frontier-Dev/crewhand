# Hooks and command tools

A hook is a program that runs at one point of the loop of an agent. A command tool is a program that the model can call as a tool. Both are entries of the config. They let you guard, steer and extend your workers without changing crewhand.

## Common rules

- `command` is the program and its arguments. No shell runs it. Use `[sh, -c, '...']` if you need a shell. A relative program path such as `./policy.sh` starts in the folder where `crewhand run` starts.
- The program starts in the work folder of the worker. It gets one JSON object on its standard input, and answers on its standard output. It runs outside the sandbox, and the commands of the worker can write the work folder. So keep the program and each script that it loads outside the work folder, and give their full paths.
- It runs in a process group of its own. After `timeout_secs` the group gets SIGTERM, and SIGKILL 3 seconds later. The default is 30 for a hook and 600 for a tool. The least is 1.
- It may print at most `tool_output.file_bytes` bytes on each of standard output and standard error. A program that prints more fails.
- An answer is one JSON object. An empty output means "nothing to do". An answer with an unknown field counts as a broken answer.
- A hook written in Rust can use the types of the crate `crewhand-protocol` of this repository: `hooks::Heard` reads the input, `hooks::ToolCall` reads the input of a command tool, and `hooks::Decision` and its siblings write the answers.
- `helpers: false` keeps the entry from the helpers of the main agent. The default is `true`.
- Several hooks of one event run in the order of the config.

## before_tool

Runs right before a tool call, after the harness checked the arguments against the schema of the tool. The hook allows, corrects or denies the call. A denied call does not run, and the model gets `Error: REASON` as its result.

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

`cwd` is the current folder of the agent. A relative path in the arguments starts there. A path under /tmp is already mapped to the /tmp folder of the commands, if the config names one.

A built-in tool also takes a wrong name of a parameter if the name has one meaning: an alias such as `path` for `file_path`, or the same name in another style, such as `filePath` or `timeout_ms`. The call must lack the right name. The hook sees the right name, so a guard needs to know only the names of the schema.

Output, one of:

```json
{"decision": "allow"}
{"decision": "allow", "arguments": {"file_path": "/work/sub/b.txt", "content": "…"}}
{"decision": "deny", "reason": "The path is outside the folders of this task."}
```

An empty output allows the call.

An allow with `arguments` corrects the call: it runs with these arguments in place of its own. They replace all arguments, so give each one that the call needs. crewhand checks them against the schema of the tool again, and denies the call if they do not fit. crewhand does not map a path in them to the /tmp folder of the commands again, so give the path in the form that the hook got. The model is not told: its own call stays in its history, and the session records the arguments that ran (see [sessions](sessions.md)). The `after_tool` hooks see the arguments that ran.

**Every hook sees the arguments that run.** A hook sees the call as the hooks before it left it. After a correction, crewhand asks each other hook again, with the new arguments, also the hooks that came earlier in the order. So a guard always judges the final call, whatever its place in the list. A hook is not asked again about its own correction, but a correcting hook should allow a call that is already right, unchanged. If the hooks change one call more than 8 times, they disagree, and the call is denied.

**The hook fails closed.** If the program cannot start, ends with a status other than 0, passes its time limit, or prints something else, the call is denied, and the model reads that the hook could not check it. An `arguments` value that is not a JSON object counts as something else. The first hook that denies a call decides, and the others do not run.

## after_tool

Runs after each tool call, also after a denied call or an unknown tool, but not after a call whose arguments are not JSON. The hook can add a note to the result. The model reads the result, an empty line and the note.

Input:

```json
{"event": "after_tool", "session_id": "…", "cwd": "/work", "tool": "bash",
 "arguments": {"command": "cargo build"}, "result": "error[E0412]: cannot find type `Config` …", "is_error": false, "ran": true}
```

`ran` is false for a call that did not run: a hook or the harness refused it, and `result` says why.

Output: `{"note": "TEXT"}`, or an empty output for no note.

The hook fails open: a failure prints a warning on standard error, and the result stays as it is. Each hook sees the result with the notes of the hooks before it.

## after_answer

Runs after an answer of the model without tool calls, before that answer becomes the final answer. It does not run after an answer that the length limit cut if crewhand asks for the rest. If helpers still work, the agent waits for them first, and the hook sees the answer that comes after. An answer has no tool, so an `after_answer` hook has no `tools` list. The hook can send a message. The agent then goes on with it as the next user message.

Input:

```json
{"event": "after_answer", "session_id": "…", "cwd": "/work", "text": "Status: done …", "cut_at_limit": false}
```

`text` is the report that the turn would end with. If `continue_after_limit` is on and the length limit of the model cuts the report, crewhand first asks for the rest. The hook runs when no more rest comes, and `text` holds the answers joined. `cut_at_limit` is true if the limit cut the report and its rest did not arrive.

Output: `{"continue": "MESSAGE"}`, or an empty output to accept the answer.

The hook fails open. If several hooks send a message, the first one counts. A hook that always sends a message keeps the agent in a loop, so the program must decide when the answer is good enough, for example with a count in a file.

## before_compact and after_compact

A long history gets compacted. First crewhand cuts long tool results to their start and end. If that is not enough, the model writes a summary, and the summary replaces the older messages. These hooks run around such a summary, not around a cut of tool results. They run for helpers too, unless `helpers: false`.

After a summary, the model has:

- the system prompt, which never leaves the history,
- the summary,
- the newest messages, up to a share of the context window, with long tool results cut,
- the facts of the session and the list of skills, again.

Everything older is only in the summary, in the words of the model: the task, the instruction files such as `AGENTS.md`, and the task list of `todo_write`. A hook can bring back what must not get lost.

`before_compact` runs before the request for the summary. It can add instructions for the summary, such as "Keep the path of each file that you changed." They go after the request.

```json
{"event": "before_compact", "session_id": "…", "cwd": "/work"}
```

Output: `{"instructions": "TEXT"}`, or an empty output.

`after_compact` runs after the summary replaced the older messages. It gets the summary, and it can add a message, which the model reads after the summary and the facts of the session. Give it the key part of the task, for example.

```json
{"event": "after_compact", "session_id": "…", "cwd": "/work", "summary": "## Primary Request and Intent …"}
```

Output: `{"message": "TEXT"}`, or an empty output.

Both fail open. The texts of several hooks add up, in their order. A hook cannot stop a compaction, because the next request would not fit the context window. The time limit of each hook delays the compaction at most. A hook of these events has no `tools` list.

## run_start and run_end

A run is one call of `crewhand run`, also with `--resume`. `run_start` runs before the first request of the main agent. `run_end` runs when its turn has ended, before crewhand prints the outcome. Helpers have no runs of their own. Use them to log, to time or to tell someone. The hooks cannot change the run.

Input of `run_start`:

```json
{"event": "run_start", "session_id": "session-…", "cwd": "/work"}
```

Input of `run_end`:

```json
{"event": "run_end", "session_id": "session-…", "cwd": "/work", "status": "completed", "text": "Status: done …"}
```

`status` is one of `completed`, `malformed`, `failed`, `no_service`, `refused` and `timed_out`, as in the outcome of `crewhand run`. `text` is the report, empty unless the turn completed. `cut_at_limit` is there, as `true`, if the length limit of the model cut the report and its rest did not arrive. A turn that did not complete also has `error`.

Output: nothing, or `{}`.

The hooks fail open: a failure prints a warning on standard error, and the run goes on as it is. A hook of these events has no `tools` list. `run_end` does not run when a signal stops crewhand, because the caller that sent the signal wants the worker to end now.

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

The name must not be the name of a built-in tool, start with `mcp__` or start with `start_`. `parameters` is a JSON schema. Without it the tool takes no arguments.

Input:

```json
{"tool": "ask_lead", "arguments": {"question": "…"}, "cwd": "/work", "session_id": "…"}
```

Output: the standard output is the result, as plain text. If the program ends with a status other than 0, or passes its time limit, the model gets a tool error with the last lines of the standard error.

A command tool runs alone, not at the same time as other calls of the same answer, because it may change something.

## Hooks in Rust

Code that uses crewhand as a library can add hooks and tools in Rust. Implement the trait `hooks::Extension` and pass it in `worker::Setup::extensions`. Its hooks run before those of the config.
