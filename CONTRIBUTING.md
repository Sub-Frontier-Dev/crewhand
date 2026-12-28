# Contributing

Thank you for your interest in crewhand. Bug reports, fixes and ideas are welcome.

## Build and test

You need Rust and git. `rust-toolchain.toml` names the Rust version, and rustup installs it on the first build. To run a worker by hand, you also need `bwrap` (bubblewrap). See the [README](README.md).

```sh
cargo build
cargo test
cargo clippy --all-targets
cargo fmt --all --check
```

The tests need no model server. They use a scripted fake server.

A change of the dependencies must also pass `cargo deny check`, from [cargo-deny](https://github.com/EmbarkStudios/cargo-deny). The file `deny.toml` holds its rules: the licenses that fit the AGPL-3.0, the security advisories, and crates.io as the only source.

## How the code is laid out

- `src/cli.rs`: the command line.
- `crewhand-protocol/src/config.rs`: every setting and its default. `src/config.rs`: the reading of a configuration and its checks.
- `src/worker.rs` and `src/agent/`: the start of a worker and the loop of an agent.
- `src/tools/`: the built-in tools, with one table of them in `kind.rs`.
- `src/hooks/`: the points where other code can act on the loop.

[docs/architecture.md](docs/architecture.md) explains more.

## Your pull request

The repository is public, and so is each pull request, issue and comment, for good. Put no secret, no local path, no host name and no personal data into them, also not in a log that you paste.

Fork the repository and open a pull request against `main`. CI runs on it without any secret, and it leaves out no check for a fork. For a first pull request, a maintainer may have to approve the run of CI.

## A good pull request

- It does one thing, and it says why in the description.
- It has a test. For a bug, the test fails without the fix. It covers the whole class of inputs that fail the same way, not only the case that you saw.
- It keeps the tests green, and `cargo clippy --all-targets` shows no warning.
- It updates the documents that it touches: the files in `docs/`, the [README](README.md) and [examples/crewhand.yaml](examples/crewhand.yaml).
- It leaves the files in `tests/golden` as they are, unless it changes on purpose what a worker sends to a model or writes to a session file. The pull request then says so.
- The core of crewhand knows no single orchestrator. A feature for one orchestrator becomes a general mechanism, such as a setting or a hook.
- Comments say why the code does something. The code shows what it does.

## Releases

A release is a tag `vX.Y.Z` on `main`. The workflow `.github/workflows/release.yml` runs the checks of CI at that tag, builds the program and the container image, and publishes both. To make one:

1. Set `version` in `Cargo.toml` to `X.Y.Z`, run `cargo build` so that `Cargo.lock` follows, and merge that change.
2. Tag the merged commit with `vX.Y.Z` and push the tag.

The workflow refuses a tag that differs from the version in `Cargo.toml`. If you start the workflow by hand, without a tag, it builds everything and publishes nothing.

A version before 1.0.0 becomes a prerelease on GitHub. A version with a suffix, such as `1.2.0-rc.1`, becomes one too.

## Changes written with AI

Changes written with the help of an AI tool are welcome. A person must understand each line and must run the tests before you send the change. You are responsible for what you send.

Name no AI tool as an author or co-author. A commit or a pull request has no `Co-Authored-By` line for a tool, and no line such as "Generated with". This also holds if your tool adds such a line by default. The developer who submits a change is its author and is responsible for all of it.

[AGENTS.md](AGENTS.md) holds the stricter rules for AI agents that work on this repository.

## License

When you contribute, you agree that your work is under the license of the project, the GNU Affero General Public License, version 3 only.
