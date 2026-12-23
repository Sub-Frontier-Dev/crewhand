---
name: extending-the-harness
description: How to add a config field, a hook event, a built-in note, an extension or a text for the model to crewhand, so that it stays usable by any orchestrator. It covers the config as the one home of settings, the hook protocol for programs, the Extension trait for Rust code, prompt files, and how a feature for scratchcrew reaches scratchcrew through the config that it writes. Use before you add any setting, hook or prompt text.
---

# Extending the harness

crewhand has one interface for every caller: the config (its types in `crewhand-protocol/src/config.rs`, its checks in `src/config.rs`), the hooks (`src/hooks`), and the command line (`src/cli.rs`). A feature is a mechanism there. An orchestrator uses it through the config that it writes, and so does scratchcrew.

## 1. Decide where the feature goes

Answer in order, and stop at the first yes.

1. Can a program outside crewhand do it, with the input of a hook? Then it is a hook or a command tool in the config of the user, and crewhand needs no change. Say so in `docs/hooks.md` if the case is common.
2. Is it a policy, a note or a message at a point of the loop that the hooks do not reach yet? Then it is a new hook event (step 3).
3. Is it a value that changes how the core works, such as a limit or a folder? Then it is a config field (step 2).
4. Does it need the state of an agent in Rust, such as counters across calls? Then it is a hook in Rust: a built-in note in `hooks/notes.rs` that the config turns on, or an `Extension` for code that embeds crewhand.

A feature that only scratchcrew needs is still built as one of these, and scratchcrew writes it into the config of its workers. Nothing in crewhand changes for scratchcrew alone.

## 2. A config field

- Add the field to the struct of its section in `crewhand-protocol/src/config.rs`, with `///` text that says what it is and its unit (`_secs`, `_ms`). The sections use `#[serde(deny_unknown_fields, default)]`.
- A default that is not the zero of its type goes into the `Default` of the struct, or into a named constant. Never `Option` as "no limit": give a finite default.
- Add the rule of a valid value to `Config::check`, with an error that names the field and the next step.
- Read the field where it acts. Do not copy it into a second struct.
- Add it to `docs/config.md` and, if a user is likely to set it, to `examples/crewhand.yaml`. The test `the_example_config_is_valid` reads the example.
- If scratchcrew should set the field, change the config that it writes (`app/src/crewhand.rs` of scratchcrew) in a commit of that repository.

## 3. A hook event

The events are the variants of `hooks::Event` in `crewhand-protocol/src/hooks.rs`, which the config knows as `HookEvent`. A new event needs all of these:

- A variant of `hooks::Event` in `crewhand-protocol/src/hooks.rs`.
- A method of the `Hook` trait in `src/hooks/mod.rs` with a default that does nothing, and a method of `Hooks` that asks each hook in order. Decide how the answers of several hooks combine, and write it in the doc comment: the first denial wins, notes add up, the first message is sent.
- The call in the loop (`src/agent`).
- The input and output structs in `crewhand-protocol/src/hooks.rs`, typed, with `deny_unknown_fields` on the output, a new field of the input also in its owned twin `Heard`, and the method of `CommandHook` in `src/hooks/command.rs`. A hook that guards fails closed. A hook that adds text fails open with a warning.
- The section of the event in `docs/hooks.md`, with an example of its input and output.
- A test in `hooks/command.rs` with a script that keeps its input, so the test checks what the program got.

## 4. A text for the model

- Put the text into a file `prompts/NAME.md`, with one final newline and `{placeholders}` in lower case. Add a variant to the table in `src/prompts.rs`, with the placeholders in its doc comment.
- Fill it with `Prompts::fill` where it is used. The config can replace it by name, and `Prompts::check` holds a replacement to the same placeholders.
- Write the text neutral: no name of an orchestrator, a tool of one service or a language. A text that scratchcrew needs in its own words goes into the config that scratchcrew writes, as a replacement under `prompts`, as its `rule-facts` does.
- A model reads the whole system prompt, not one file. After a change, read a golden transcript from its system prompt on. Each line must apply to the agent that gets it, be possible with its tools, and agree with every other line.
- Write one instruction in each sentence, with the condition before the command. Use a list in place of a sentence with three or more parts.
- A new text that the workers of scratchcrew see changes the golden transcripts. Read `.agents/skills/golden-transcripts/SKILL.md`.

## 5. An extension in Rust

`hooks::Extension` makes the hooks and tools of each agent. `worker::Setup::extensions` takes extensions besides those of the config, and their hooks run first. `FromConfig` in `hooks/mod.rs`, which makes the hooks and tools of the config, is the example. Use it for code that embeds crewhand as a library. A feature for every user belongs in the config instead.

A tool of an extension needs a name that `tools::kind::Tool::is_custom` accepts, as a tool of the config does. `Hooks::new` leaves out, with a warning, a tool with the name of a built-in, MCP or helper tool, and a tool whose name an earlier extension took.

## 6. Check

- `cargo test` and `cargo clippy --all-targets`.
- The golden transcripts pass unchanged, unless the change is meant for scratchcrew too.
- `docs/` and `README.md` name the new field, event or text.
