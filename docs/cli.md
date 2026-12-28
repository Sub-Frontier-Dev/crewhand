# The command line

## crewhand run

`crewhand run` runs one turn of a worker and exits. A turn is the work from one message of the user to the final answer of the model. The task comes from standard input, or from `--task FILE`.

    crewhand run -c base.yaml -c coder.yaml --cwd /path/to/repo --output json < task.md

| Option | Meaning |
|---|---|
| `-c`, `--config FILE` | A configuration file in YAML or JSON. crewhand merges several files in their order. See [configuration](config.md). |
| `--model ID` | The model of the agent, in place of `agent.model`. |
| `--effort LEVEL` | The thinking level, in place of `agent.effort`. |
| `--cwd DIR` | The work folder. Default: the current folder. |
| `--read-only` | Commands and file tools cannot change files. |
| `--resume ID` | Continue the session with this id. The input is the next message of the user. |
| `--task FILE` | Read the task from a file. |
| `-` | Names standard input as the source of the task. It changes nothing, because without `--task` the task comes from there. |
| `--output text\|json` | `text` (default): the final answer on standard output, errors on standard error. `json`: one JSON object on standard output. |

With `--output json` the result looks like this:

```json
{"status": "completed", "report": "…", "error": null, "session_id": "session-…",
 "usage": {"requests": 12, "input_tokens": 80000, "cached_tokens": 60000, "output_tokens": 3000}, "server": null}
```

`status` is `completed`, `malformed`, `failed`, `no_service`, `refused`, `timed_out` or `stopped`. A worker that cannot start its turn, for example with an unknown `--resume` id, gives `failed` and `session_id: null`. With exit status 2, there is no JSON. If `session_id` is not `null`, the session stays, whatever the status, and `--resume` can continue it, for example with the message "Go on." after a turn that did not complete. `usage` counts the requests and the tokens of the main agent in this turn.

`report_cut` is `true` when the report is not whole: the length limit of the model cut it, and its rest did not arrive. This has one of three causes:

- The setting `notes.continue_after_limit` is off, so crewhand did not ask for the rest.
- The model gave an empty answer to the request for the rest.
- The limit cut more answers than this setting allows, in a row or in the whole task.

`report` then holds what came. The status stays `completed` and the exit status stays 0, so a caller that needs a whole report must read this field. It is there only when it is `true`. With `--output text`, a line on standard error says the same.

If the limit cut the report and the model then wrote the rest, `report` holds the answers joined, and there is no `report_cut`. The join is plain: the whole lines of the cut answer, then the next answer. If the cut answer has no whole line, its text stays as it is, and the next answer follows it without a line break. What the model wrote again stands there twice.

If the turn stops before the rest comes, for example at a time limit, `report` is empty, and `--resume` goes on with it. If `notes.continue_after_limit` is on, crewhand then joins the first answer of the resumed session as the rest. If the model calls a tool after a cut answer, the text of that answer is no part of the report. A message then tells the model to write its report whole. crewhand does not see whether the model did so, so it does not set `report_cut` in this case.

With `no_service` and `refused`, `server` says what the model server did, so that a caller can act on the right endpoint. With each other status, it is `null`.

```json
{"status": "refused", "report": "", "error": "the model server answered 402 Payment Required: …", "session_id": "session-…",
 "usage": {"requests": 3, "input_tokens": 9000, "cached_tokens": 0, "output_tokens": 200},
 "server": {"endpoint": "main", "http_status": 402, "message": "Insufficient credits", "retry_after_secs": null}}
```

| Field of `server` | Meaning |
|---|---|
| `endpoint` | The `name` of the endpoint of the request. |
| `http_status` | The error status of the last answer of the server. `null` if the last try got no answer with an error status, for example without a connection or with a broken stream. |
| `message` | The `error.message` of that answer, or the start of its text. Without such an answer, it says what went wrong. |
| `retry_after_secs` | The wait that the server asked for in its last answer, with `Retry-After` or `retry-after-ms`. `null` if it asked for none. |

`reasoning_replay` says whether the model server counted the reasoning that went back with the earlier answers of the main agent. If the server drops the reasoning, the model decides again in each step, and the work takes much longer. The field is there only when at least one step of the session allowed a verdict. [Sessions](sessions.md) says how crewhand measures it.

```json
"reasoning_replay": {"verdict": "not-counted", "counted_steps": 2, "not_counted_steps": 66, "turns_to_not_counted": 1}
```

| Field of `reasoning_replay` | Meaning |
|---|---|
| `verdict` | The verdict of the session: `counted` or `not-counted`, the last one that several steps in a row agreed on. It is `cannot-tell` before that. |
| `counted_steps`, `not_counted_steps` | The steps of the whole session with each verdict. A short stretch without replay shows as a few steps not counted among many counted ones. |
| `turns_to_not_counted` | How often the verdict of the session changed to `not-counted`. At each such change, crewhand prints one warning on standard error. |

A Rust reader with an older version of the crate `crewhand-protocol` ignores the field. If its version does not know the word of the verdict, it reads the field as none, and the rest of the outcome stays.

## Exit status

A Rust program reads the outcome and the exit status with the types `run::Outcome` and `run::Exit` of the crate `crewhand-protocol` of this repository. A `status` word that its version of the crate does not know reads there as an unknown status, which counts as a failed turn. Use a crewhand and a crate of matching versions.

| Status | Meaning |
|---|---|
| 0 | The turn completed. |
| 1 | The model server refused the request itself, for example with 400, 404, 413 or 422, or crewhand failed, or the worker could not start. |
| 2 | The command line or the configuration is wrong, the task is empty, or crewhand cannot read the task or use the work folder. |
| 3 | The model wrote tool calls that are not JSON too many times in a row. |
| 4 | The model server gave no answer in all tries of `retry`: no connection, a broken stream, 429 or 5xx. The session stays, and `--resume` can go on when the server serves again. With `--output json`, the status is `no_service`. If the server asks for a wait longer than `retry.max_server_wait_ms`, crewhand ends the tries at once. |
| 5 | The model server refused the request for reasons of the account: 401, 402 or 403. The key, the credit or the plan of the endpoint does not allow it, or a content filter of the server blocks it. crewhand does not try again, because the next try fails the same way. But if the server sends `Retry-After` or `retry-after-ms` with a 401, 402 or 403, crewhand tries again, because the server says when the refusal ends. The session stays, and `--resume` can go on after a person changed the account. With `--output json`, the status is `refused`. |
| 124 | The turn reached `limits.turn_timeout_secs`. The session stays. |
| 130, 143 | Stopped by SIGINT or SIGTERM. The session stays. With `--output json`, the status is `stopped`. |

## Other commands

`crewhand help`, `crewhand --help` and `crewhand -h` show the options. `crewhand --version` and `crewhand -V` show the version. Any other command line is a usage error, with exit status 2.
