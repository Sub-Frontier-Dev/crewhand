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
| `-` | Names standard input as the source of the task. It changes nothing: without `--task`, the task comes from there anyway. |
| `--output text\|json` | `text` (default): the final answer on standard output, errors on standard error. `json`: one JSON object on standard output. |

With `--output json` the result looks like this:

```json
{"status": "completed", "report": "…", "error": null, "session_id": "session-…",
 "usage": {"requests": 12, "input_tokens": 80000, "cached_tokens": 60000, "output_tokens": 3000}, "server": null}
```

`status` is `completed`, `malformed`, `failed`, `no_service`, `refused`, `timed_out` or `stopped`. A worker that cannot start its turn, for example with an unknown `--resume` id, gives `failed` and `session_id: null`. Only a wrong command line or config (exit status 2) gives no JSON. After any status but `completed`, the session stays, and `--resume` can continue it with a message such as "Go on.". `usage` counts the requests of the main agent in this turn.

`report_cut` is `true` when the report is not whole: the length limit of the model cut it, and its rest did not arrive. The model gave an empty answer to the request for the rest, or the limit cut more answers than `notes.continue_after_limit` allows, in a row or in the whole task. `report` then holds what came. The status stays `completed` and the exit status stays 0, so a caller that needs a whole report must read this field. It is there only when it is `true`. With `--output text`, a line on standard error says the same.

If the limit cut the report and the model then wrote the rest, `report` holds the answers joined, and there is no `report_cut`. The join is plain: the whole lines of the cut answer, then the next answer. If the cut answer has no whole line, its text stays as it is, and the next answer follows it without a line break. What the model wrote again stands there twice.

If the turn stops before the rest comes, for example at a time limit, `report` is empty, and `--resume` goes on with it: the first answer of the resumed session is then joined as the rest. If the model calls a tool after a cut answer, the text of that answer is no part of the report. A message then tells the model to write its report whole. crewhand does not see whether the model did so, so `report_cut` is not set in this case.

With `no_service` and `refused`, `server` says what the model server did, so that a caller can act on the right endpoint. Otherwise it is `null`.

```json
{"status": "refused", "report": "", "error": "the model server answered 402 Payment Required: …", "session_id": "session-…",
 "usage": {"requests": 3, "input_tokens": 9000, "cached_tokens": 0, "output_tokens": 200},
 "server": {"endpoint": "main", "http_status": 402, "message": "Insufficient credits", "retry_after_secs": null}}
```

| Field of `server` | Meaning |
|---|---|
| `endpoint` | The `name` of the endpoint of the request. |
| `http_status` | The status of the last answer of the server. `null` if no answer came, for example without a connection. |
| `message` | The `error.message` of the answer, or the start of its text. Without an answer, what went wrong. |
| `retry_after_secs` | The wait that the server asked for in its last answer, with `Retry-After` or `retry-after-ms`. `null` if it asked for none. |

`reasoning_replay` says whether the model server counted the reasoning that went back with the earlier answers of the main agent. A server that drops it gives a worker that decides again in each step, and the work takes much longer. The field is there only when at least one step allowed a verdict. [Sessions](sessions.md) says how crewhand measures it.

```json
"reasoning_replay": {"verdict": "not-counted", "counted_steps": 2, "not_counted_steps": 66, "turns_to_not_counted": 1}
```

| Field of `reasoning_replay` | Meaning |
|---|---|
| `verdict` | `counted`, `not-counted` or `cannot-tell`: the last verdict of the session, which several steps in a row agreed on. |
| `counted_steps`, `not_counted_steps` | The steps of the whole session with each verdict. A short stretch without replay shows as a few steps not counted among many counted ones. |
| `turns_to_not_counted` | How often the verdict turned to `not-counted`. At each turn, crewhand prints one warning on standard error. |

A reader with an older version of the crate leaves the field out. A verdict word that its version does not know makes the field read as none, and the rest of the outcome stays.

## Exit status

A Rust program reads the outcome and the exit status with the types `run::Outcome` and `run::Exit` of the crate `crewhand-protocol` of this repository. A `status` word that its version of the crate does not know reads there as an unknown status, which counts as a failed turn. Use a crewhand and a crate of matching versions.

| Status | Meaning |
|---|---|
| 0 | The turn completed. |
| 1 | The model server refused the request itself, such as with 400, 404, 413 or 422, or the harness failed, or the worker could not start. |
| 2 | The command line or the config is wrong. |
| 3 | The model wrote tool calls that are not JSON too many times in a row. |
| 4 | The model server gave no answer in all tries of `retry`: no connection, a broken stream, 429 or 5xx. The session stays, and a resume can go on when the server serves again. With `--output json`, the status is `no_service`. A server that asks for a wait longer than `retry.max_server_wait_ms` ends the tries at once. |
| 5 | The model server refused the request for reasons of the account: 401, 402 or 403. The key, the credit or the plan of the endpoint does not allow it, or a content filter of the server blocks it. crewhand does not try again, because the next try fails the same way. The session stays, and a resume can go on after a person changed the account. With `--output json`, the status is `refused`. A 401, 402 or 403 with a `Retry-After` header counts as an error that can pass, because the server says when the refusal ends. |
| 124 | The turn reached `limits.turn_timeout_secs`. The session stays. |
| 130, 143 | Stopped by SIGINT or SIGTERM. The session stays. With `--output json`, the status is `stopped`. |

## Other commands

`crewhand help` shows the options. `crewhand --version` shows the version. Any other command line is a usage error, with exit status 2.
