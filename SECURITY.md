# Security

## What counts as a security problem

crewhand runs commands that a model writes, and it limits what they can do. [docs/isolation.md](docs/isolation.md) says what is protected and what is not. Read it first.

These are security problems:

- A command or a file tool escapes the sandbox. For example, it writes outside the work folder and the temporary folder (see [the page on isolation](docs/isolation.md)).
- A file tool reads or changes something that the configuration hides, such as a folder in `sandbox.hidden`.
- A check that must stop a call fails open. For example, a `before_tool` hook fails and the call still runs.

These are not security problems:

- With the built-in runner, a command reads files in the home folder, uses the network, or changes files through a service that the user can reach. The page on isolation says so.
- A model does something harmful inside the work folder.

## How to report

Use a private security advisory of GitHub. Open the tab "Security" of the repository and choose "Report a vulnerability". Do not open a public issue for a security problem.

Say which version you used, how to repeat the problem, and what you expected to happen. We will answer as soon as we can.

The advisory stays private between you and the maintainers until they release a fix. If you put a secret into the repository, an issue or a pull request by mistake, tell the maintainers in the same way and replace the secret at once, because the history of a public repository keeps it.
