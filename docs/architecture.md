# Architecture

crewhand is a Rust crate with a library and the binary `crewhand`. A second, small crate of the same repository, `crewhand-protocol`, holds the types of the data that other programs read, such as the records of a session file. This page shows how one turn runs and what each module is for. [AGENTS.md](../AGENTS.md) gives the rule for where new code goes.

## The front door

```
crewhand run -c FILE... -> cli.rs -> Config (config.rs, with the types of crewhand-protocol) -> worker::run
```

`cli.rs` builds a `worker::Setup`: the configuration, the work folder, the permission, the sandbox runner and extra extensions. Code that uses crewhand as a library builds one too. `worker::run` connects the MCP servers, adds the hooks of the configuration, builds the agent, runs one turn between the `run_start` and `run_end` hooks, and gives a `worker::Outcome`. `worker::drive` runs it on a runtime of one thread, handles SIGTERM and SIGINT, and stops every child process at the end.

## One turn

`agent::Agent::run_turn` repeats these steps until the model answers without a tool call:

1. Wait until the endpoint has a place for this agent (`agent/gate.rs`). Then deliver the waiting notices, such as the end of a background job or of a helper. While the rest of a cut report is due, the notices wait.
2. If the history is too long, compact it (`compact.rs`). If it is enough to cut the long tool results, do only that. Otherwise summarize the older messages, with a request that looks like the last one so that the server can use its prompt cache. The `before_compact` and `after_compact` hooks run around a summary.
3. Send the request (`llm.rs`): the system prompt, the history and the tool schemas, streamed, with retries. The wire format of the server (`wire/`) makes the body and reads the answer.
4. Judge from the prompt tokens whether the server counted the reasoning of the answer before (`replay.rs`). Record the answer and the verdict in the session (`session.rs`).
5. If the length limit cut an answer without calls, ask the model for the rest (`agent/cut.rs`). If helpers still run, wait for a notice of one of them. Otherwise ask the `after_answer` hooks. An answer without calls ends the turn, unless one of these gives the model a new message.
6. Run each tool call through the repeat guard (`repeat.rs`), the check of the arguments against the schema, the `before_tool` hooks, the tool, and the `after_tool` hooks. Calls in a row that only read run at the same time. The results keep the order of the calls.

## Modules

| Module | Job |
|---|---|
| `cli.rs` | The command line and its exit statuses. |
| `config.rs` | The configuration: the reading of its files and the check of each setting. The settings and their defaults are types of the crate `crewhand-protocol`. |
| `worker.rs` | The start of one worker, its outcome and the signals. |
| `agent/` | The loop of one agent, its tool calls, its helpers and its system prompt, and the order of the agents at an endpoint. |
| `hooks/` | The hook and extension traits, the hooks that run programs, and the built-in notes. |
| `tools/` | The built-in tools. `kind.rs` is the one table of their names, access and schemas. |
| `llm.rs` | The connection to the model server: one streamed request, with retries. |
| `wire/` | The wire formats. The agent, the compaction and the session use one generic form of a message and an answer. Each family of servers maps that form to its own request body and reads its own answers back into it. |
| `session.rs` | The session file: its writer and its replay. The types of the records are in the crate `crewhand-protocol`. See [sessions](sessions.md). |
| `compact.rs` | The compaction of the history. |
| `repeat.rs` | The guard against repeated identical calls. |
| `replay.rs` | The measure of whether the model server counted the reasoning that went back, and its warning. |
| `process.rs` | Child processes in their own groups, with time limits. |
| `prompts.rs` | The texts for the model, from the folder `prompts/`. |

## Helpers

A helper is another agent in the same process, with its own session, persona, model and folder. The main agent starts it with a `start_ROLE` tool. The helper runs at the same time as the main agent, and its final answer comes back to the main agent as a notice. A continued session restores its helpers, and each waits for a message.

## Tests

- Unit tests are at the end of each file, or in a file `tests.rs` of the module.
- `golden.rs` runs whole scenarios against a scripted model server and compares every request, every session record and the result of each turn with the files in `tests/golden`. These files must not change by accident. See [the golden transcripts guide](../.agents/skills/golden-transcripts/SKILL.md).
- `tests/native.rs` runs the binary with a configuration, hooks and a command tool.

## Known limits

- If the write of a session record fails, crewhand prints the error, and the turn goes on. After a full disk, you cannot continue a session from its last steps.
- The library API is not stable before version 1. If you use crewhand as a library, pin a version.
