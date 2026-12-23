---
name: golden-transcripts
description: What the golden transcripts in tests/golden capture, how to read a failing one, and when and how to write them anew. Use when a golden test fails, before a refactor of the loop, and before a change that is meant to change what a model sees or what a session records.
---

# Golden transcripts

Each test `golden_*` in `src/golden.rs` runs real agents against a scripted model server, with a fake orchestrator whose programs are hooks and a command tool of the config, a fake sandbox runner and a fake MCP server. It captures three things and compares them with `tests/golden/NAME.json`:

- `requests`: every request body of each agent, so the system prompt, the tool schemas, the history and the settings of the request.
- `sessions`: every record of every session file.
- `results`: the outcome of each turn, and the answers file of ask_planner.

Times, ids, job ids and the temporary folder are normalized, nothing else. The scenarios start from `base_config` in `src/golden.rs`, a config in the form that an orchestrator writes for a worker. It is not the config that scratchcrew writes: no test here reads that one, and the test scripts of scratchcrew are the check of the real config. So a golden is what a worker with such a config sends and records.

## A golden fails

The failure shows the first line that differs, with the golden and the new text. Then decide:

- A refactor must not change a golden. Find the cause in your change and fix it. Do not update the golden.
- A change that is meant to change behavior changes the golden in the places that it explains, and nowhere else. Write the golden anew (below), and read the whole diff of `tests/golden` line by line. Each changed line must follow from the change.

## Write them anew

```sh
CREWHAND_UPDATE_GOLDEN=1 cargo test golden
cargo test golden
git diff --stat tests/golden
git diff tests/golden
```

A changed golden is a change for scratchcrew. Before you commit it:

- Run the test scripts of scratchcrew with crewhand as the harness of its workers (below).
- Name in the commit message what changed for the model or the session, and why.
- Put the golden update in the same commit as the change that causes it, and in no other commit.

## A new scenario

Add a test with a `Scenario`: the answers of the lead and of a helper as JSON (`calls`, `text`, `finish`, `reasoning`, `prompt`, `status`), a setup function that changes the config, such as its hooks and tools, the permission and an optional second turn. Run it with `CREWHAND_UPDATE_GOLDEN=1` once, read the new file whole, and check each request and record by hand before you commit it.

## The test scripts of scratchcrew

They are in `worker/tests` of the repository scratchcrew, and they need its binary `scratchcrew`. The environment variable `CREWHAND_BIN` tells scratchcrew which crewhand to start. Build both and run the scripts:

```sh
(cd ../scratchcrew/app && cargo build --release --locked)
cargo build --release
cd ../scratchcrew
for s in worker-rules ask-planner review-loop sandbox sandbox-workers run; do
  CREWHAND_BIN=$OLDPWD/target/release/crewhand worker/tests/$s.sh || echo "FAIL $s"
done
```

Each script ends with an `ok:` line. Run them after each change of the session format, of a field of the config that scratchcrew writes, or of a text that the workers of scratchcrew see.
