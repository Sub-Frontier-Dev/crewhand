# Hooks and command tools

A hook is a program that runs at one point of the loop of an agent. A command tool is a program that the model can call as a tool. Both are entries of the config. They let you guard, steer and extend your workers without changing crewhand.

## Common rules

- `command` is the program and its arguments. No shell runs it. Use `[sh, -c, '...']` if you need a shell. A relative program path such as `./policy.sh` starts in the folder where `crewhand run` starts.
- The program starts in the work folder of the worker. It gets one JSON object on its standard input, and answers on its standard output.
- It runs in a process group of its own. After `timeout_secs` the group gets SIGTERM, and SIGKILL 3 seconds later. The default is 30 for a hook and 600 for a tool. The least is 1.
- It may print at most `tool_output.file_bytes` bytes on each of standard output and standard error. A program that prints more fails.
- An answer is one JSON object. An empty output means "nothing to do". An answer with an unknown field counts as a broken answer.
- `helpers: false` keeps the entry from the helpers of the main agent. The default is `true`.
- Several hooks of one event run in the order of the config.

## before_tool

Runs right before a tool call, after the harness checked the arguments against the schema of the tool. The hook allows or denies the call. A denied call does not run, and the model gets `Error: REASON` as its result.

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

Output, one of:

```json
{"decision": "allow"}
{"decision": "deny", "reason": "The path is outside the folders of this task."}
```

An empty output allows the call.

**The hook fails closed.** If the program cannot start, ends with a status other than 0, passes its time limit, or prints something else, the call is denied, and the model reads that the hook could not check it. The first hook that denies a call decides, and the others do not run.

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

Runs after each answer of the model without tool calls, before that answer becomes the final answer. If helpers still work, the agent waits for them first, and the hook sees the answer that comes after. An answer has no tool, so an `after_answer` hook has no `tools` list. The hook can send a message. The agent then goes on with it as the next user message.

Input:

```json
{"event": "after_answer", "session_id": "…", "cwd": "/work", "text": "Status: done …", "cut_at_limit": false}
```

`cut_at_limit` is true if the answer stopped at the length limit of the model.

Output: `{"continue": "MESSAGE"}`, or an empty output to accept the answer.

The hook fails open. If several hooks send a message, the first one counts. A hook that always sends a message keeps the agent in a loop, so the program must decide when the answer is good enough, for example with a count in a file.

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
