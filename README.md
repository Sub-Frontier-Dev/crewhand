# crewhand

crewhand is a small program that runs one LLM agent for one task, without a screen and without a person at the keyboard.

A worker is one agent. It sends your task to a model, runs the tools that the model asks for, and prints a report when it is done. Any program can start workers: a shell script, a CI job or an orchestrator.

## Who it is for

crewhand is for people who start many agents from a program and want each one to be light, safe and easy to steer.

It is not an interactive coding assistant. It has no chat window and no prompts for a person. If you want to run many workers with plans, checks and reviews, use [scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew). It is built on crewhand.

## Why it exists

Big agent harnesses carry a lot of code that an unattended worker never uses, such as a terminal interface. A crewhand worker needs about ten megabytes of memory. A harness built on Node.js often needs a few hundred. With the same computer, you can run many more workers.

## Status

crewhand is young. The config can still change before version 1.0.

## Requirements

- Linux. Windows is not supported and will not be. macOS is not supported, because the sandbox needs bubblewrap.
- [Rust](https://rustup.rs), to build it. `rust-toolchain.toml` names the version, and rustup installs it on the first build.
- [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`), which runs the commands of the model in a sandbox. [docs/isolation.md](docs/isolation.md) says what it does and how to check it.
- git. It is optional. crewhand uses it to find the root of a project and to skip ignored files in searches.
- A model server with the OpenAI chat completions API, such as vLLM, llama.cpp, Ollama, LM Studio or a cloud provider.

## Install

```sh
git clone https://github.com/Sub-Frontier-Dev/crewhand
cd crewhand
cargo install --path . --locked
```

This puts the program `crewhand` in `~/.cargo/bin`. Run `crewhand --version` to check it.

Each release also has a built program for Linux on x86-64 and a container image:

- The page [Releases](https://github.com/Sub-Frontier-Dev/crewhand/releases) has the file `crewhand-VERSION-x86_64-unknown-linux-gnu.tar.gz` and its SHA-256 sum. The program needs glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and Fedora 40.
- The image `ghcr.io/sub-frontier-dev/crewhand:VERSION` holds the program with bubblewrap and git. A container must allow user namespaces, or bubblewrap cannot start there.

To build a fixed version from source, check out its tag first, such as `git checkout v0.1.0`.

## A first run

Start your model server first. Then write a config. Change the address and the model name to match your server:

```sh
mkdir demo && cd demo
cat > crewhand.yaml <<'EOF'
endpoint:
  base_url: http://127.0.0.1:8000/v1
agent:
  model: YOUR-MODEL-NAME
  persona: You are a coder. Do the task, check your work, and report what you did.
EOF
echo "Create a file hello.txt that says hello." | crewhand run -c crewhand.yaml
```

The worker works in the current folder. When it is done, it prints its report on standard output, for example:

```text
I created hello.txt with the text "hello".
```

For a result that a program can read, add `--output json`:

```json
{"status":"completed","report":"I created hello.txt with the text \"hello\".","error":null,"session_id":"session-…","usage":{"requests":2,"input_tokens":1200,"cached_tokens":0,"output_tokens":80},"server":null}
```

The session of the worker is saved as a file, and `crewhand run --resume ID` continues it. See [docs/cli.md](docs/cli.md).

## What it does

- Talks to any OpenAI-compatible server, with streaming and retries.
- Gives the model tools to run commands, read and change files, and search. Commands run in a sandbox.
- Supports MCP servers, skills, and helpers: more agents in the same process, each with its own role.
- Lets your own programs guard and steer a worker with hooks, and add tools to it.
- Keeps long tool output in a file and shows the model a short digest.
- Compacts the history when it gets long, and stops a model that repeats the same call.
- Writes one session file for each agent.

## Documents

- [docs/config.md](docs/config.md): every setting of the config.
- [docs/cli.md](docs/cli.md): the command line, the JSON output and the exit statuses.
- [docs/isolation.md](docs/isolation.md): what the sandbox does and does not protect.
- [docs/hooks.md](docs/hooks.md): hooks and command tools.
- [docs/sessions.md](docs/sessions.md): the session files.
- [docs/architecture.md](docs/architecture.md): how the code is built.
- [examples/crewhand.yaml](examples/crewhand.yaml): a config with comments.
- [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

GNU Affero General Public License, version 3 only. See [LICENSE](LICENSE).
