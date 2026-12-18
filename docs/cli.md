# The command line

## crewhand run

Runs one turn of a worker and exits. The task comes from standard input, or from `--task FILE`.

    crewhand run -c base.yaml -c coder.yaml --cwd /path/to/repo --output json < task.md

| Option | Meaning |
|---|---|
| `-c`, `--config FILE` | A config file in YAML or JSON. Several files merge in their order. See [config](config.md). |
| `--model ID` | The model of the agent, in place of `agent.model`. |
| `--effort LEVEL` | The thinking level, in place of `agent.effort`. |
| `--cwd DIR` | The work folder. Default: the current folder. |
| `--read-only` | Commands and file tools cannot change files. |
| `--resume ID` | Continue the session ID. The input is the next message of the user. |
| `--task FILE` | Read the task from a file. |
| `--output text\|json` | `text` (default): the final answer on standard output, errors on standard error. `json`: one JSON object on standard output. |

With `--output json` the result looks like this:

```json
{"status": "completed", "report": "…", "error": null, "session_id": "session-…",
 "usage": {"requests": 12, "input_tokens": 80000, "cached_tokens": 60000, "output_tokens": 3000}}
```

`status` is `completed`, `malformed`, `failed`, `no_service`, `timed_out` or `stopped`. A worker that cannot start its turn, for example with an unknown `--resume` id, gives `failed` and `session_id: null`. Only a wrong command line or config (exit status 2) gives no JSON. After any status but `completed`, the session stays, and `--resume` can continue it with a message such as "Go on.". `usage` counts the requests of the main agent in this turn.

## Exit status

| Status | Meaning |
|---|---|
| 0 | The turn completed. |
| 1 | The model server refused the request or the harness failed, or the worker could not start. |
| 2 | The command line or the config is wrong. |
| 3 | The model wrote tool calls that are not JSON too many times in a row. |
| 4 | The model server gave no answer in all tries of `retry`: no connection, a broken stream, 429 or 5xx. The session stays, and a resume can go on when the server serves again. With `--output json`, the status is `no_service`. |
| 124 | The turn reached `limits.turn_timeout_secs`. The session stays. |
| 130, 143 | Stopped by SIGINT or SIGTERM. The session stays. With `--output json`, the status is `stopped`. |

## Other commands

`crewhand help` shows the options. `crewhand --version` shows the version. Any other command line is a usage error, with exit status 2.
