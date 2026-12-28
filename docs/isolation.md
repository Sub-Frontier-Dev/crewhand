# Isolation

crewhand limits what the commands of a model can change. It does not hide your files from them. Read this page before you run a worker on a computer that holds secrets.

## What the sandbox does

The model can run shell commands with the tool `bash`. By default each command runs inside [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) with this view of the computer:

- The whole file system is there, but read-only.
- The work folder is writable. With `--read-only` it is read-only too.
- `/tmp` is a new, empty folder for each command.
- The command has its own process ids and its own `/proc`. It cannot see or signal other processes of the user.
- The command has no terminal, so it cannot type into the shell that started crewhand.
- It does not get the variables that hold the keys of the model servers and MCP servers (`api_key_env` and `bearer_env`).
- When crewhand stops, the command stops too.

## What it does not do

With the built-in runner, a command can do all of this:

- **Read the whole file system of the user**, including the home folder. That holds SSH keys, tokens and the files of other projects.
- **Use the network without limits.** A command can send what it reads to any address.
- **Read every other variable** of the shell that started crewhand. Start it from a shell without secrets.
- **Use as much CPU, memory and disk as it likes.**

Only writes are limited. Do not run a worker with the built-in runner on a task or a model that you do not trust, on a computer with secrets that it can reach.

## The file tools and other programs

The tools `read`, `write`, `edit`, `glob` and `grep` do not run in the sandbox. They run inside the crewhand process and apply their own rules:

- They can read any file that the user can read, except the folders in `sandbox.hidden`. They read no file of `/proc`, because there they see the crewhand process and not the processes of the commands.
- They write only in the work folder and in the `/tmp` of the commands. They check the real place of the path after all links. If the commands run in the sandbox and `sandbox.tmp_dir` names no folder, the commands have a `/tmp` of their own, and the file tools write only in the work folder.
- To list the files of a repository, `glob` and `grep` ask git. crewhand turns off each setting by which a repository makes git start a program or fetch.

The tool `skill`, the list of skills and the instruction files are read by crewhand too. The section [skills and instructions](config.md#skills-and-instructions) gives their rules.

Hooks, command tools and MCP servers started by crewhand are normal programs of the user. The sandbox does not apply to them. They start in the work folder, where the commands of the worker can write. So name each of their programs and scripts by a full path outside the work folder, and use no program that loads code from its current folder. Start crewhand with a `PATH` that has no empty and no relative entry, because crewhand finds `git` and such programs through it.

## How to get more isolation

- **A runner program of your own.** Set `sandbox.runner` to a list: a program that gets the arguments of bwrap and runs the command. Your wrapper can hide the home folder, cut the network or add limits. Then list the hidden folders in `sandbox.hidden`, so the file tools hide them too. See [sandbox](config.md#sandbox).
- **A container or a virtual machine.** Run the whole crewhand process inside one, and give it only the files that the task needs.
- **A separate user** with no access to your files.
- **[scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew)**, which starts crewhand workers with a wrapper that hides the home folder and shows only the folders that a worker needs.

## If bwrap does not work

With the default runner `auto`, a worker whose computer cannot run bwrap still starts, but no command runs. The model gets this error for each `bash` call: `no sandbox is available for commands (no runner and no bwrap), so the command does not run`. With `runner: bwrap`, the worker does not start.

Check that bwrap works. This is the test that crewhand uses:

```sh
bwrap --ro-bind / / true && echo works
```

If it prints nothing, read the error that it shows. A common cause is that the system blocks user namespaces for normal users. Some Linux distributions do this, for example Ubuntu 24.04 with AppArmor. An administrator can allow it for bwrap.

## No sandbox

`sandbox.runner: unsandboxed` runs each command as `bash -c` with all rights of the user. Use it only inside a container or a virtual machine that is the sandbox already.
