# crewhand

crewhand is a small program that runs one agent of a large language model (LLM) for one task, without a screen and without a person at the keyboard.

A worker is one agent. It sends your task to a model, runs the tools that the model asks for, and prints a report when it is done. Any program can start workers: a shell script, a CI job or an orchestrator.

crewhand is young. The configuration can still change before version 1.0.

## Who it is for

crewhand is for people who start many agents from a program.

It is not an interactive coding assistant. It has no chat window and never asks a person a question. If you want to run many workers with plans, checks and reviews, use [scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew), which is built on crewhand.

## Why it exists

A harness is the program around a model that sends the requests and runs the tools. Big agent harnesses carry a lot of code that an unattended worker never uses, such as a terminal interface. A crewhand worker needs about ten megabytes of memory. A harness built on Node.js often needs a few hundred, so one computer can run many more crewhand workers at the same time.

## Requirements

- Linux. crewhand does not support Windows and will not support it. It does not support macOS, because the sandbox needs bubblewrap.
- [Rust](https://rustup.rs), to build it. `rust-toolchain.toml` names the version, and rustup installs it on the first build.
- [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`), which runs the commands of the model in a sandbox. [docs/isolation.md](docs/isolation.md) says what the sandbox does and how to make sure that bubblewrap works.
- git. It is optional. crewhand uses it to find the root of a project and to skip ignored files in searches.
- A model server with the OpenAI chat completions API, such as vLLM, llama.cpp, Ollama, LM Studio or a cloud provider.

## Install

```sh
git clone https://github.com/Sub-Frontier-Dev/crewhand
cd crewhand
cargo install --path . --locked
```

This puts the program `crewhand` in `~/.cargo/bin`. To make sure that it works, run `crewhand --version`.

Each release also has a built program for Linux on x86-64 and a container image:

- The page [Releases](https://github.com/Sub-Frontier-Dev/crewhand/releases) has the file `crewhand-VERSION-x86_64-unknown-linux-gnu.tar.gz` and its SHA-256 sum. The program needs glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and Fedora 40.
- The image `ghcr.io/sub-frontier-dev/crewhand:VERSION` holds the program with bubblewrap and git. If a container does not allow user namespaces, bubblewrap cannot start there.

To build a fixed version from source, check out its tag before you build, for example with `git checkout v0.1.0`.

## A first run

Start your model server. Then write a configuration file and start a worker with these commands. Replace the address and the model name with those of your server:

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

The worker works in the current folder. At the end it prints its report on standard output, for example:

```text
I created hello.txt with the text "hello".
```

If a program reads the result, add `--output json`:

```json
{"status":"completed","report":"I created hello.txt with the text \"hello\".","error":null,"session_id":"session-…","usage":{"requests":2,"input_tokens":1200,"cached_tokens":0,"output_tokens":80},"server":null}
```

The worker writes its session, the record of all its messages and tool calls, to a file. `crewhand run --resume ID` continues the session. See [docs/cli.md](docs/cli.md).

## What it does

- It works with any server that has the OpenAI chat completions API, with streaming and retries.
- It gives the model tools to run commands, to read and change files, and to search. Commands run in a sandbox.
- It supports MCP servers, skills and helpers. A helper is one more agent in the same process, with its own role.
- Your own programs can guard and steer a worker as hooks, and they can add tools to it.
- crewhand keeps long tool output in a file and shows the model a short digest.
- When the history gets long, it cuts long tool results or replaces the older messages with a summary.
- crewhand refuses a call that the model repeats too often.
- It writes one session file for each agent.

## Documents

- [docs/config.md](docs/config.md): every setting of the configuration.
- [docs/cli.md](docs/cli.md): the command line, the JSON output and the exit statuses.
- [docs/isolation.md](docs/isolation.md): what the sandbox does and does not protect.
- [docs/hooks.md](docs/hooks.md): hooks and command tools.
- [docs/sessions.md](docs/sessions.md): the session files.
- [docs/architecture.md](docs/architecture.md): how the code is built.
- [examples/crewhand.yaml](examples/crewhand.yaml): a configuration file with comments.
- [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

GNU Affero General Public License, version 3 only. See [LICENSE](LICENSE).
