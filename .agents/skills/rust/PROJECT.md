# The Rust rules in crewhand

`SKILL.md` in this folder holds the rules. It is shared with the repository scratchcrew. This file names what belongs to crewhand alone: the crate, the home of each rule and one example of each form.

## The crate

The repository is a workspace of two crates in edition 2024. `crewhand` has a library (`src/lib.rs`) and the binary `crewhand` (`src/main.rs`, which only calls `cli::main`). `crewhand-protocol` holds the types of the data that other programs read or write, such as the records of a session file, with serde and nothing else, so that those programs can compile against it. It uses tokio on one thread, reqwest, serde, serde_json, serde_norway for YAML, globset, regex and anyhow. Read `Cargo.toml` before you add a crate. The lint table is `[workspace.lints]` in the root `Cargo.toml`, for both crates, and `clippy.toml` holds what tests may do. The version stands once too, in `[workspace.package]`. Format with `cargo fmt --all`.

## Homes

| Question | Home |
|---|---|
| The home folder | `config::home`, `config::expand_home` |
| A child process with a time limit | `process::run`. Code that cannot await uses `process::run_blocking`. Only the bash tool and an MCP server over stdio start their child themselves. |
| A call of git | `process::git` |
| The kind of a tool name | `Tool::parse` in `tools/kind.rs` |
| Work that blocks, such as a file tool | `dispatch::blocking`, on the blocking pool with a time limit |
| A script that a test writes and runs | `testing::script` |
| A text that a model reads | a file in `prompts/`, named in the table of `src/prompts.rs`. The config can replace it by name. |

## Examples of each form

- An error message that names the next step: the messages of `Config::check`.
- An enum of the kinds of a failure: `agent::Stop` and `worker::Status`.
- A check before the act: `start_helper` checks all arguments before it makes the session of the helper.
- An invariant in an `expect`: `expect("each built-in tool has a row")`.
- Enums in place of strings: `Permission`, `HookEvent`, `RunnerName`, `Status`, `prompts::Text`, `tools::kind::Tool`. `Source` in `crewhand-protocol` is an enum whose serde words are those of the session records.
- A typed struct in place of a JSON value: `Config`, and the hook input in `crewhand-protocol/src/hooks.rs`.
- A type that another program reads: the records of a session file in `crewhand-protocol/src/session.rs`, and the outcome and the exit statuses of `crewhand run` in `crewhand-protocol/src/run.rs`. A change of a type there is a change for each program that uses the crate.
- A module doc that names its rule: `src/config.rs`, `crewhand-protocol/src/config.rs` and `src/hooks/mod.rs`.
- Named constants: `cli::USAGE`, `worker::TERMINATED`, `HookSpec::DEFAULT_TIMEOUT_SECS`.
- A pure decision with a table test: `Continue::decide` in `hooks/notes.rs`, `compact::spec` and `TmpView::map`.
- A test of the binary: `tests/native.rs`.

## What holds for crewhand alone

- A failure that the user should know of goes to standard error with `crewhand:` in front.
- The borders where a `serde_json::Value` is right: the request body of the model API, the arguments of a tool call, and a schema or a result that an MCP server gives and that goes on to the model as it is.
- The library API is the modules `config`, `hooks`, `worker`, `cli`, `prompts` and `tools`. An item there is `pub`, and each `pub` item has a `///` comment of one short sentence that says what it is.
- The only shell lines are the commands of the bash tool, which the model writes.
- The runtime has one thread. A hook or a tool handler returns a boxed future (`hooks::Pending`) and is `Send + Sync`, because helpers run as spawned tasks.
- Two kinds of text for a model may stand in Rust: the description of a tool lives with its schema in `tools/kind.rs`, and a short result or error of a tool stands next to the code that gives it.
- A behavior of the loop gets a case against a scripted model server: a unit test in `agent/mod.rs`, or a golden scenario in `golden.rs`.
- The code names no orchestrator. `AGENTS.md` has the rule.

## More searches on a diff

Run them on `git diff -U0 -- src`.

| Search the added lines for | It can mean |
|---|---|
| `scratchcrew`, `delegate`, `SCRATCHCREW_` | knowledge of one orchestrator |
| a sentence in a string literal outside `tools/kind.rs` and the tests | prompt text in Rust |
| `Command::new` outside `process.rs`, `tools/bash.rs` and `tools/mcp.rs` | a second wrapper of processes |
