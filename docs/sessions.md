# Session files

Each agent of a worker writes one session file: `SESSIONS/ID/session.v4.jsonl.zstd`. `SESSIONS` is `sessions.dir` of the config. The id of a main agent starts with `session-`. A helper has a plain UUID, so a search for the session of a worker never finds a helper.

Other programs read these files, such as scratchcrew, so a field must not change its meaning. The number in the file name is the version of the format.

## The file

Each record is one line of JSON, compressed as a zstd frame of its own. The frames of a file decode as one text, so `zstd -dc FILE` shows all records, and a reader sees each record as soon as it is written. A frame that a crash cut off ends the text, and the records before it stay.

Each record is `{"type": KIND, "seq": N, "time": MS, "data": {...}}`. The first line is the head of the session: `{"type": "session", "version": 4, "id": ..., "createdAt": ..., "cwd": ..., "isSeeded": false, "delegationDepth": 0 or 1}`. The head of the session of a worker also holds `"labels": {NAME: TEXT, ...}` if the config sets `sessions.labels`.

The crate `crewhand-protocol` of this repository holds each record kind as a type, in `crewhand-protocol/src/session.rs`. The writer and the reader of crewhand use these types, and another program can use the crate to read a session file. A reader takes a missing field as empty or zero. It leaves out a record of a kind that it does not know, and a record with a field in another form than the type names. The number of such a record still counts.

## Record kinds

| Kind | Data |
|---|---|
| `system/message` | the system prompt, at the start |
| `user/message` | `content`, and `source.kind`: `user`, `instructions`, `runtime-context`, `skill-catalog`, `notice` or `image` |
| `turn/start`, `turn/end` | `turn`, and at the end `reason`: `{"kind": "completed"}` or `{"kind": "error", "error": {"message", "code"}}`. `code` names the kind of the error, if it has one: `MALFORMED_RESPONSE`, `NO_SERVICE` or `REFUSED`, the last two as the statuses `no_service` and `refused` of `crewhand run`. A reader with the types of `crewhand-protocol` still sees the end of the turn when a newer writer names a code or a kind that it does not know: such a code reads as none, and such a kind as another reason |
| `step/start`, `step/end` | `turn`, `step` |
| `request/header` | the settings of the requests (`provider`, `model`, `reasoningEffort`, `maxTokens`) and the tool schemas, when they change |
| `request/context` | `provider`, `model`, `contextWindow` |
| `assistant/message` | the parts of an answer (`reasoning`, `text`, `tool-call`), the field of the reasoning, the finish reason, the token usage, the names of the model and the provider that served it (`servedModel`, `servedProvider`), and the headers that `endpoint.record_headers` names (`servedHeaders`) |
| `tool/call` | `callId`, `name`, and the arguments as the model wrote them |
| `tool/result` | `toolCallId`, `isError` and the text of the result. `arguments` holds the arguments that the call ran with, if they differ from those of `tool/call`, for example after a correction by a hook or of a wrong name of a parameter. |
| `compaction/start`, `compaction/end` | a compaction and whether it failed |
| `compaction/prune` | a shorter text for an earlier tool result |
| `compaction/summary` | the summary, its usage, the kept records and the checkpoint message |
| `todo/write` | the task list of the model |
| `agent/cwd` | the new folder after `working_directory` |
| `subagent/catalog` | a helper: its session id, name, label, start tool and folder |

## Token usage

The `usage` of an `assistant/message` and of a `compaction/summary` is `{"inputTokens", "outputTokens", "cacheReadTokens"}`. `inputTokens` does not hold the cached tokens. `outputTokens` is the whole answer, thinking included.

`reasoningTokens` is the part of `outputTokens` that the model server counted as reasoning. It comes from `usage.completion_tokens_details.reasoning_tokens` of the answer. The field is there only when the server reported the count, and it is never more than `outputTokens`. A server that does not report it leaves the field out. A reader then has the `reasoning` part of the message, and can estimate the split from the length of its text. A session of an older crewhand has no such field either.

## The model that answered

`request/header` and `request/context` hold the model of the config. `servedModel` of an `assistant/message` is the `model` field of the answer, the name that the server gives the model that answered. It is often the full name of an alias, such as a name with a date. `servedProvider` is the `provider` field of the answer. A router, such as OpenRouter, names there the provider that it chose for the request. If the answer names no model or no provider, the record leaves out its field. A different name in `servedModel` is no fault: it is the same model under its full name, or the model that a router chose.

`servedHeaders` holds the headers of the answer that `endpoint.record_headers` names, as `{NAME: VALUE}` under the names of the config. A gateway can name there the request or the server behind it. Several values of one header are joined with `, `, and a value is cut after 512 bytes. A header that the answer did not have is not in the map, and without any such header the record leaves out the field. crewhand reads the head of the answer, not the trailers after a stream. So a header that a server sends only as a trailer is not recorded.

## Continuing a session

`crewhand run --resume ID` reads the records back into the history: the messages, the folder, the prompt tokens of the last request and the helpers. A tool call without a result, for example after a stop, gets a closing result, so that the history stays valid for the model server.

## Readers to keep working

The orchestrator [scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew) reads these files for its dashboard and its worker commands. It finds a session by a mark in its input and sums the tokens. It reads the kinds `session`, `system/message`, `user/message`, `step/start`, `request/header`, `request/context`, `assistant/message`, `tool/result` and `compaction/summary`. A change of one of them must keep it working.
