---
name: rust
description: Rust rules for crewhand. They cover errors with anyhow, panics, enums and structs in place of strings and JSON values, modules with one job, decisions apart from effects, processes and async, text for models, tests, clippy, layout and the searches to run on a diff. Use before you write, change or review Rust in this repository.
---

# Rust in crewhand

crewhand is one crate in edition 2024, with a library (`src/lib.rs`) and the binary `crewhand` (`src/main.rs`, which only calls `cli::main`). It uses tokio on one thread, reqwest, serde, serde_json, serde_norway for YAML, globset, regex and anyhow. Read `Cargo.toml` before you add a crate.

These rules take the parts of the [Microsoft Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines) that fit this crate. The guideline ids are in brackets.

## Errors

- A function that can fail returns `anyhow::Result` [M-APP-ERROR]. Add context at each call of the file system, the network or a process: `.with_context(|| format!("cannot read the config {}", file.display()))`. Refuse bad input with `bail!`.
- An error message is lower case and plain English. It names the object that failed. If the user can act, it names the next step, as the messages of `Config::check` do.
- A caller that acts by the kind of failure gets an enum of the kinds, such as `agent::Stop` and `worker::Status`. Never match on the text of an error.
- Do not drop an error. `let _ =` and `.ok()` are only for side work whose failure is harmless. A `let _ =` on a result carries `#[expect(clippy::let_underscore_must_use, reason = "...")]`, and the reason says why the failure is harmless. A closure of `map_err` names the error that it drops, such as `|_elapsed|`. A failure that the user should know of goes to standard error with `crewhand:` in front.
- A value of a config file that does not parse is an error. The config structs use `#[serde(deny_unknown_fields)]`, so a typo is an error, not a default.
- Check first, then act. A command that fails leaves no trace: `start_helper` checks all arguments before it makes the session of the helper.

## Panics

- No `unwrap()` outside tests, also not in `main.rs`.
- `expect` is only for an invariant that this code itself made true. Its message states the invariant, such as `expect("each built-in tool has a row")` [M-PANIC-ON-BUG]. Input, files, the network, processes and the environment never reach an `expect`.
- `v[i]` and `s[a..b]` panic too. On data from outside, use `get`. A byte index into a `str` panics inside a character that is not ASCII.
- A poisoned `Mutex` is no reason to stop. Use `lock().unwrap_or_else(|poisoned| poisoned.into_inner())`.

## Types over strings

- A value with a fixed set of cases is an enum with serde names [M-STRONG-TYPES]: `Permission`, `HookEvent`, `RunnerName`, `Status`, `prompts::Text`, `tools::kind::Tool`. A `String` field whose doc comment lists its allowed words is a missing enum.
- A comparison of our own data with a word is a missing enum: `== "user"`, `contains("done")`. `session::Source` shows the fix: the kinds of the user messages are an enum whose serde words are those of the records.
- `serde_json::Value` belongs at the border: the request body of the model API, the arguments of a tool call, the JSON of an MCP server. A value that code passes on, stores or matches is a struct with `Serialize` and `Deserialize`, as `Config` and the hook input in `hooks/command.rs` are.
- A serde enum gets its words from serde. Do not write a second `fn name` that repeats them.
- A path is a `Path` or a `PathBuf`. Join it with `join`, never with `format!`.
- A time span is a `Duration` in code. In the config it is a whole number with its unit in the name, such as `timeout_secs` or `idle_timeout_ms`.
- Parse at the border. Config files, patches and the output of hooks become typed structs at once. Inner code gets the struct and never the text.

## Modules

- One module has one job. Its first `//!` comment names the job, the rule that it owns and the users of that rule [M-MODULE-DOCS]. `src/config.rs` and `src/hooks/mod.rs` show the form.
- `main.rs` calls `cli::main`. Logic lives in the library, where tests reach it.
- Split a file over 1000 lines or a function over 60 lines by job before you add to it. Do the split in a commit of its own. clippy refuses a function over 60 lines outside tests, and CI refuses a file over 1000 lines.
- Make an item `pub` only if another module uses it, or if it is part of the library API (`config`, `hooks`, `worker`, `cli`, `prompts`, `tools`). Inside the crate, prefer `pub(crate)` or `pub(super)`. The compiler refuses a `pub` item that no user of the library can reach (`unreachable_pub` in `Cargo.toml`).
- A limit, a field name or an exit status is a rule. It exists once, as a named constant of the module that owns it: `cli::USAGE`, `worker::TERMINATED`, `HookSpec::DEFAULT_TIMEOUT_SECS`.
- One question has one function. Before you write a predicate or a helper, search for one that answers the same question: the home folder (`config::home`, `config::expand_home`), a child process (`process::run`), the kind of a tool name (`Tool::parse`).

## Decisions apart from effects

- A choice between cases is a pure function of plain inputs, with a table test. The caller gathers the inputs, calls the function and acts on the result. `Continue::decide` in `hooks/notes.rs`, `compact::spec` and `TmpView::map` show the form.
- A function that reads files, starts processes or awaits, and also decides, has no unit test for its decision. If you fix a bug in such a function, first move the decision out.
- A `match` on an enum of this crate names each variant. It has no `_` arm. Then the compiler names each place that a new variant must reach. A `_` arm is fine on outside data, such as a string or a number.

## Processes and async

- The runtime has one thread. Work that blocks, such as a file tool, runs on the blocking pool (`dispatch::blocking`) with a time limit.
- Start a program with `Command::new(program).args(..)`. Never build a shell line from values. The only shell lines are the commands of the bash tool, which the model writes.
- A child process other than a command of the bash tool goes through `process::run`: its own process group, its input written while its output is read, a time limit, and a stop of the whole group. Code that cannot await uses `process::run_blocking`, and a call of git uses `process::git`. Never wait for a child with `output()` or `status()` of the standard library: they have no time limit.
- Do not hold a `std::sync::Mutex` guard across an `.await`.
- A hook or a tool handler returns a boxed future (`hooks::Pending`) and is `Send + Sync`, because helpers run as spawned tasks.

## Text for models

- No prompt text in Rust. A text that a model reads is a file in `prompts/`, named in the table of `src/prompts.rs`, with placeholders that the code fills. The config can replace it by name. The exceptions: the description of a tool lives with its schema in `tools/kind.rs`, and a short result or error of a tool next to the code that gives it.
- Text for a model has no capitals for stress and no history.

## Tests

- Unit tests sit in `#[cfg(test)] mod tests` at the end of the file that they test. Tests of the binary go into `tests/`, as `tests/native.rs` does.
- A test gives an input and checks the output. Write the expected value by hand, from the specification or a real sample. Never compute it with the code under test [M-TAUTOLOGICAL-TESTS].
- Test the cases that a normal run does not reach: a missing setting and its default, an unknown key, a hook that fails, a link, a restart of a session.
- A test makes its folder below `std::env::temp_dir()` with a random name, and removes it at the end.
- A behavior of the loop gets a case against a scripted model server: a unit test in `agent/mod.rs`, or a golden scenario in `golden.rs`.
- `unwrap()` is fine in tests.

## Lints and layout

- `cargo clippy --all-targets` shows no warning. Fix the cause. If a lint is wrong in one place, put `#[expect(clippy::name, reason = "...")]` on the smallest item. Never use `#[allow]`.
- The table `[lints.clippy]` in `Cargo.toml` holds the rules of this skill that clippy can check, each as `deny`: no `unwrap`, no panic macro, no catch-all arm on an enum, no dropped result, no index into a slice or a JSON value, no byte index into a `str`, no cast that can cut a number. `clippy.toml` lets tests use `unwrap`, `expect` and `panic!`.
- Run `cargo fmt` before you commit. `rustfmt.toml` holds the settings, with lines up to 180 characters, and the CI checks them.
- Each `pub` item has a `///` comment of one short sentence that says what it is. Comments follow `AGENTS.md`: why, never history.
- After you move, insert or split a function, read the doc comment above each changed item. A comment that now sits above the wrong item is a common slip of an edit.

## Check the diff

Run these searches on `git diff -U0 -- src` before you commit. Each hit needs a reason that the rules above allow.

| Search the added lines for | It can mean |
|---|---|
| `serde_json::Value`, `json!(` | an untyped value past the border |
| `== "`, `.contains("`, `starts_with("` on our own data | a missing enum |
| `_ =>` | a catch-all arm on an enum of this crate |
| `.ok()`, `.ok()?` | a dropped error, without a comment why |
| `.expect(` | a message without an invariant |
| `scratchcrew`, `delegate`, `SCRATCHCREW_` | knowledge of one orchestrator |
| a sentence in a string literal outside `tools/kind.rs` and the tests | prompt text in Rust |
| `Command::new` outside `process.rs`, `tools/bash.rs` and a probe | a second wrapper of processes |
| a number literal that is a limit or an exit status | a second copy of a rule |

Then count: `wc -l` on each changed file, and the lines of each function that you changed.

## Crates

- Look up the API of a crate at the version in `Cargo.lock` before you call it, in the source of the crate in the cargo registry. Do not write a signature from memory.
- Add a crate only if the standard library and the crates of `Cargo.toml` cannot do the job. Name the reason in the commit. Its license must allow the use in an AGPL-3 program, such as MIT, Apache-2.0, BSD or MPL-2.0.

## Sources

- [Microsoft Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines), MIT license. We took no text, only the ids above.
- [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/), for names and the newtype pattern.
- [Clippy lints](https://rust-lang.github.io/rust-clippy/master/), for the meaning of a warning.
