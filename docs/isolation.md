# Isolation

crewhand limits where the commands of a model can write. It does not hide your files from them. The sandbox keeps a worker from changing files outside its work folder by mistake. It is not built to hold a model that attacks on purpose. Read this page before you run a worker on a computer that holds secrets.

## What the sandbox does

The model can run shell commands with the tool `bash`. By default each command runs inside [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) with this view of the computer:

- The whole file system is there, but read-only.
- The work folder is writable. With `--read-only` it is read-only too.
- `/tmp` is a new folder for each command. When the command starts, it holds only the work folder, if that lies under `/tmp`, the folders of `sandbox.own_places`, and the long outputs that crewhand keeps for the model. The command can read the folders of `sandbox.own_places` and the outputs, but it cannot change them. [tool_output](config.md#tool_output) names a case in which the command does not see the outputs.
- The command has its own process ids and its own `/proc`. It cannot see or signal other processes of the user.
- The command has no terminal, so it cannot type into the shell that started crewhand.
- It does not get the variables that hold the keys of the model servers and MCP servers (`api_key_env` and `bearer_env`).
- When crewhand stops, the command stops too.

## What it does not do

With the built-in runner, a command can do all of this:

- It can read each file outside `/tmp` that the user can read, also in the home folder. That folder holds SSH keys, tokens and the files of other projects.
- It can use the network without limits, so it can send what it reads to any address.
- It can read every other variable of the shell that started crewhand. Start crewhand from a shell without secrets.
- It can talk to each service that the user can reach, on the network or through a socket file. Examples are the socket of Docker or Podman and the session bus of a desktop. Through such a service, a command can change files outside the work folder.
- It can use as much CPU, memory and disk as it likes.

For your files, the sandbox limits only what a command writes itself. If a computer has secrets that a worker can reach, do not run a worker with the built-in runner there on a task or a model that you do not trust.

## The file tools and other programs

The tools `read`, `read_image`, `write`, `edit`, `glob`, `grep` and `skill` do not run in the sandbox. They run inside the crewhand process and apply their own rules:

- They can read any file that the user can read, except the folders in `sandbox.hidden`. A folder of `sandbox.shown` inside a hidden folder stays readable. They read no file of `/proc`, because there they see the crewhand process and not the processes of the commands.
- They write only in the work folder and in the temporary folder. They check the real place of the path after all links. The temporary folder is the folder of `sandbox.tmp_dir`. Without that setting, it is `/tmp` and the folder that the variable `TMPDIR` names. If the commands run in the sandbox without `sandbox.tmp_dir`, the commands have a `/tmp` of their own, and the file tools write only in the work folder.
- To list the files of a repository, `glob` and `grep` ask git. crewhand turns off the settings by which a repository makes git start a program or fetch.
- The tool `skill`, the list of skills and the instruction files follow the rules of [skills and instructions](config.md#skills-and-instructions).

Hooks, command tools and MCP servers that crewhand starts are normal programs of the user. The sandbox does not apply to them. They start in the work folder, where the commands of the worker can write. So name each of their programs and scripts by a full path outside the work folder, and use no program that loads code from its current folder. Start crewhand with a `PATH` that has no empty and no relative entry, because crewhand finds `git` and such programs through it.

## How to get more isolation

- Use a runner program of your own. Set `sandbox.runner` to a list: a program that gets the arguments of bwrap and runs the command. Your program can hide the home folder, cut the network or add limits. Then list the hidden folders in `sandbox.hidden`, so that the file tools hide them too. See [sandbox](config.md#sandbox).
- Use a container or a virtual machine. Run the whole crewhand process inside one, and give it only the files that the task needs.
- Use a separate user with no access to your files.
- Use [scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew). It starts crewhand workers with a runner program that hides the home folder and shows only the folders that a worker needs.

## If bwrap does not work

With the default runner `auto`, a worker whose computer cannot run bwrap still starts, but no command runs. The model gets this error for each `bash` call: `no sandbox is available for commands (no runner and no bwrap), so the command does not run`. With `sandbox.runner: bwrap`, the worker does not start.

To make sure that bwrap works, run the test that crewhand uses:

```sh
bwrap --ro-bind / / true && echo works
```

If it does not print `works`, read the error that it shows. A common cause is that the system blocks user namespaces for normal users. Some Linux distributions do this, for example Ubuntu 24.04 with AppArmor. An administrator can allow it for bwrap.

## No sandbox

`sandbox.runner: unsandboxed` runs each command as `bash -c`, without a sandbox. The command then has all rights of the user. Use this value only inside a container or a virtual machine that is the sandbox already.
