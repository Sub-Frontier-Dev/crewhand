# Session files

Each agent of a worker writes one session file: `SESSIONS/ID/session.v4.jsonl.zstd`. `SESSIONS` is `sessions.dir` of the config. The id of a main agent starts with `session-`. A helper has a plain UUID, so a search for the session of a worker never finds a helper.

Other programs read these files, such as scratchcrew, so a field must not change its meaning. The number in the file name is the version of the format.

## The file

Each record is one line of JSON, compressed as a zstd frame of its own. The frames of a file decode as one text, so `zstd -dc FILE` shows all records, and a reader sees each record as soon as it is written. A crash can cut off the last frame. The records before it stay. When the session goes on, crewhand first removes the part of the frame, so that `zstd -dc FILE` also shows the records that come later. A file of an earlier version can hold a broken frame in the middle. crewhand skips it and reads the records behind it, but `zstd -dc` stops there. Only one process at a time may write to a session, so do not resume it while its worker still runs.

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
| `assistant/message` | the parts of an answer (`reasoning`, `text`, `tool-call`), the field of the reasoning, the finish reason, the token usage, the names of the model and the provider that served it (`servedModel`, `servedProvider`), the headers that `endpoint.record_headers` names (`servedHeaders`), and the verdict on the reasoning of the answer before it (`reasoningReplay`) |
| `tool/call` | `callId`, `name`, and the arguments as the model wrote them |
| `tool/result` | `toolCallId`, `isError` and the text of the result. `arguments` holds the arguments that the call ran with, if they differ from those of `tool/call`, for example after a correction by a hook or of a wrong name of a parameter. |
| `compaction/start`, `compaction/end` | a compaction and whether it failed |
| `compaction/prune` | a shorter text for an earlier tool result |
| `compaction/summary` | the summary, its usage, the kept records and the checkpoint message |
| `todo/write` | the task list of the model |
| `agent/cwd` | the new folder after `working_directory` |
| `subagent/catalog` | a helper: its session id, name, label, start tool and folder |

## Token usage

The report of a turn is the text of its last `assistant/message`. It spans several records when the length limit of the model cut an answer (finish reason `length`, no tool call) and crewhand asked for the rest. Then the report is the kept part of each cut answer and the text of the answer after them. The kept part is the whole lines, or the whole text if it has no whole line. If the session stops before the rest comes, a resume reads the kept part back from these records. The outcome of `crewhand run` holds the report joined.

The `usage` of an `assistant/message` and of a `compaction/summary` is `{"inputTokens", "outputTokens", "cacheReadTokens"}`. `inputTokens` does not hold the cached tokens. `outputTokens` is the whole answer, thinking included.

`reasoningTokens` is the part of `outputTokens` that the model server counted as reasoning. It comes from `usage.completion_tokens_details.reasoning_tokens` of the answer. The field is there only when the server reported the count, and it is never more than `outputTokens`. A server that does not report it leaves the field out. A reader then has the `reasoning` part of the message, and can estimate the split from the length of its text. A session of an older crewhand has no such field either.

## The model that answered

`request/header` and `request/context` hold the model of the config. `servedModel` of an `assistant/message` is the `model` field of the answer, the name that the server gives the model that answered. It is often the full name of an alias, such as a name with a date. `servedProvider` is the `provider` field of the answer. A router, such as OpenRouter, names there the provider that it chose for the request. If the answer names no model or no provider, the record leaves out its field. A different name in `servedModel` is no fault: it is the same model under its full name, or the model that a router chose.

`servedHeaders` holds the headers of the answer that `endpoint.record_headers` names, as `{NAME: VALUE}` under the names of the config. A gateway can name there the request or the server behind it. Several values of one header are joined with `, `, and a value is cut after 512 bytes. A header that the answer did not have is not in the map, and without any such header the record leaves out the field. crewhand reads the head of the answer, not the trailers after a stream. So a header that a server sends only as a trailer is not recorded.

## The replay of reasoning

crewhand sends the reasoning of each earlier answer back to the model server, unless the model has `reasoning_history: drop`. A server can still drop it, for example a gateway that sends some requests to a backend that does not read the field. The model then does not see what it thought before. It decides again in each step, and the work takes much longer. crewhand measures this from the numbers that it has.

A server that counts the reasoning of an answer shows it in the prompt tokens of the next request. The prompt grows by the reasoning, besides the new messages. crewhand knows the bytes of each request body without its reasoning. It turns the new bytes into tokens with the bytes per token of the first request of the agent, which holds no reasoning. What is left of the growth is what the server counted of the reasoning.

- A step gets the verdict `counted` when the server counted at least half of the reasoning, and `not-counted` when it counted less.
- A step gets no verdict when its answer has less than 500 reasoning tokens, when the new messages are too large for the reasoning to show beside them, when the server reports no prompt tokens, or when the prompt jumps by more than the reasoning could explain. A compaction, an image, another model and a continued session start the comparison anew.
- The verdict of the session starts as `cannot-tell`. It turns when 3 steps in a row with a verdict agree. At each turn to `not-counted`, crewhand prints one warning on standard error, with `crewhand:` in front. A turn back to `counted` after it gets one line too.

The `assistant/message` of each request that gave a verdict holds it in `reasoningReplay`:

```json
"reasoningReplay": {"step": 6, "verdict": "not-counted", "reasoningTokens": 6216, "countedTokens": 199, "bytesPerToken": 3.86,
  "session": "not-counted", "countedSteps": 0, "notCountedSteps": 3, "turned": true}
```

| Field | Meaning |
|---|---|
| `step` | The step of the answer whose reasoning went back. |
| `verdict` | `counted` or `not-counted`. |
| `reasoningTokens` | The reasoning tokens of that answer: the count of the server, or the share of the reasoning in the bytes of the answer if the server reports none. |
| `countedTokens` | The tokens of the growth that the measure gives to the reasoning. It can be below 0. |
| `bytesPerToken` | The bytes per token that turn the new bytes into tokens. |
| `session` | The verdict of the session after this step: `counted`, `not-counted` or `cannot-tell`. |
| `countedSteps`, `notCountedSteps` | The steps of the session with each verdict so far. |
| `turned` | `true` when the verdict of the session turned with this step. Left out otherwise. |

A program that watches a worker while it runs reads the session file as it grows and looks at the last `reasoningReplay`. `session` is the verdict so far, `turned` marks the moment of a change, and the two counts tell a short stretch from a whole session. At the end, the outcome of `crewhand run` holds the same verdict for the main agent (see [the command line](cli.md)). A continued session goes on from its last `reasoningReplay`.

## Continuing a session

`crewhand run --resume ID` reads the records back into the history: the messages, the folder, the prompt tokens of the last request and the helpers. A tool call without a result, for example after a stop, gets a closing result, so that the history stays valid for the model server.

## Readers to keep working

The orchestrator [scratchcrew](https://github.com/Sub-Frontier-Dev/scratchcrew) reads these files for its dashboard and its worker commands. It finds a session by a mark in its input and sums the tokens. It reads the kinds `session`, `system/message`, `user/message`, `step/start`, `request/header`, `request/context`, `assistant/message`, `tool/result` and `compaction/summary`. A change of one of them must keep it working.
