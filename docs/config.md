# The config

`crewhand run -c FILE` reads a config in YAML. JSON works too. You can give several `-c` files. They merge in order: maps merge key by key, and every other value, lists too, replaces the one before.

An unknown field is an error, so a typo never turns into a default. [examples/crewhand.yaml](../examples/crewhand.yaml) is a whole example.

## The smallest config

Only two settings are required:

```yaml
endpoint:
  base_url: http://127.0.0.1:8000/v1
agent:
  model: my-model
```

Most people also set these:

| Setting | Why |
|---|---|
| `endpoint.api_key_env` | The key of a cloud server. |
| `agent.persona` | Tells the agent who it is and how to work. |
| `agent.effort` | The thinking level of the model. |
| `models` | The context window of your model, so that compaction starts at the right time. |
| `permission` | `read-only` for a worker that must not change files. |
| `helpers` | Roles that the main agent can start. |
| `hooks` | Programs that guard or steer the worker. See [hooks](hooks.md). |

## Paths

A relative path in the config starts in the folder where `crewhand run` starts, not in `--cwd`. This holds for the path of a program too, if it has a `/` in it. `~/` names the home folder.

Exceptions: `skills.project` is relative to the project. `sandbox.own_places`, `sandbox.hidden` and `sandbox.shown` must be full paths.

## endpoint

The model server. It must offer `POST {base_url}/chat/completions` with streaming.

| Field | Default | Meaning |
|---|---|---|
| `base_url` | (required) | The URL before `/chat/completions`, such as `http://127.0.0.1:8000/v1`. |
| `api_key_env` | none | The environment variable that holds the API key. It is sent as `Authorization: Bearer KEY`. An empty value sends no key. Do not also set an `Authorization` header. |
| `headers` | none | More HTTP headers, as a map. |
| `idle_timeout_ms` | 300000 | How long the server may send nothing before the try counts as failed. |
| `parallel` | 16 | How many requests the server serves at once. If more agents run on it, they take turns by whole turns, so that each keeps its prompt cache. Use 1 for a server with one request slot. It counts for each endpoint alone, so agents on different endpoints do not wait for each other. One of `endpoints` without it has no limit. |
| `retry.max` | 3 | More tries after an error that can pass: no connection, a broken stream, 429 or 5xx. |
| `retry.first_delay_ms`, `retry.max_delay_ms` | 1000, 30000 | The wait before the next try. It doubles up to the maximum. Each wait is a random part of it, from half to all, so that the workers of one server do not all try again at the same moment. |
| `retry.max_server_wait_ms` | 300000 | The longest wait that the server may ask for with `Retry-After` (seconds or an HTTP date) or `retry-after-ms`. A shorter one counts when it is longer than the own wait. A longer one ends the tries at once, with the exit status 4 and the wait in the outcome. |
| `thinking_budget.field`, `thinking_budget.by_effort` | none | A request field that gets a token budget for each thinking level. |
| `extra_body` | none | Fields that go into each request body as they are, such as `top_k`. They replace a field of crewhand with the same name. |
| `send_store` | the wire format decides | `true`: each request says `"store": false`, so that the server keeps no copy of the conversation. Set it to `false` for a server that refuses a field that it does not know. Without it, each wire format but `mistral` sends the field. |
| `session_header` | none | A header that carries the session id, for servers that route by session. One name, or a list of names that all carry the id. See below. |
| `session_body_fields` | none | Fields of the request body that carry the session id, such as `prompt_cache_key`. See below. |
| `session_scope` | `own` | Whose session id a helper sends: `own` or `root`. See below. |
| `record_headers` | none | Names of headers of an answer that the session records with it, such as the id that a gateway gives each request. A reader can then find out what served an answer. See [sessions](sessions.md). |
| `wire` | `openai` | The wire format of the server: `openai`, `mistral`, `deepseek`, `qwen` or `glm`. It decides the form of each request body. See below. |
| `name` | `default` | The name of the server in the session records. |

### Session affinity

A router or a gateway can send the requests of one conversation to the same backend, so that the backend finds the conversation in its prompt cache. It needs a value that names the conversation. crewhand sends the session id of the agent for it, in the forms that the server reads:

- `session_header` puts the id into each header that it names. Servers read different headers, so a list such as `[x-session-affinity, x-session-id]` covers several. The check refuses a header that gets another value too: one of `headers`, `Authorization` beside `api_key_env`, and `Content-Type`.
- `session_body_fields` puts the id into each body field that it names, as a top-level text field. Some servers read a cache key there, such as `prompt_cache_key` of the API of OpenAI. The check refuses a field that the body of crewhand already uses, a field of `extra_body` or of `thinking_budget`, and a name given twice. A server that refuses a field that it does not know refuses the request. The wire format `mistral` takes no such field.

`session_scope` decides whose id a helper sends:

- `own`, the default: each agent sends the id of its own session. A router can send the lead and each helper to other backends. Each agent keeps its prefix in the cache of the backend that has it, and the load of one worker spreads.
- `root`: a helper sends the id of the session of the agent that started it. A router that routes by the id keeps the whole worker on one backend. A helper shares only the start of its prompt with the lead, such as the tool schemas, so the gain in the cache is small. All requests of the worker then go to one backend, and a server that limits the requests per key can send the rest elsewhere.

The session file and the hooks keep the own id of each agent in both cases.

### Wire formats

The wire format is a setting of the endpoint, because the server software decides the form of a request, not the model. The same model can run on two servers with two forms. Each format is the chat completions API with the values of one family of servers. So a server of a family needs no other setting for its form.

A format decides four things. The first is the form of the reasoning of an earlier answer that marked no form, such as an answer in an older session. The second is whether a request says `"store": false`. The third is the table of thinking levels to effort words. The fourth is the field of the output limit: `max_completion_tokens`, the name of the current API of OpenAI, or `max_tokens`, the older name. Some servers read only one of them and ignore the other. Each table except that of `openai` holds the five levels `low`, `medium`, `high`, `xhigh` and `max`. Two levels can send the same word. The list below names the word of each level. Another level, such as `off` or `none`, sends no word.

Each format reads the same answers. An answer marks the form of its reasoning: a field such as `reasoning_content` or `reasoning`, or parts of type `thinking`. The name of the field depends on the server that answers. The same model can use `reasoning_content` on one server and `reasoning` on another. Each format except `mistral` sends that reasoning back in the form that the answer marked.

- `openai`, the default, for most servers: vLLM, llama.cpp, SGLang, Ollama, LM Studio, OpenRouter and most cloud providers. Reasoning without a form goes back in `reasoning_content`. Each request says `"store": false`. Each thinking level goes as the effort word of the same name. The output limit goes in `max_completion_tokens`.
- `mistral`, for the API of Mistral. The reasoning of each earlier answer goes back as a part of type `thinking` in the content of its message, whatever form it was recorded in. No request says `store`. The server takes only the effort words `low`, `high` and `max`. So `medium` sends `low`, and `xhigh` sends `max`. The output limit goes in `max_completion_tokens`, which the server takes. The server refuses a reasoning field such as `reasoning_content` and the field `store`. So a model of this endpoint can only set `reasoning_field` to `thinking`, and the endpoint cannot set `send_store` to `true`.
- `deepseek`, for DeepSeek, on its own API or on a gateway. Reasoning without a form goes back in `reasoning_content`. Each request says `"store": false`. The effort words are `low`, `high` and `max`. So `medium` sends `low`, and `xhigh` sends `max`. The output limit goes in `max_tokens`, because the own API of DeepSeek ignores `max_completion_tokens`.
- `qwen`, for the Qwen models. Reasoning without a form goes back in `reasoning_content`. Each request says `"store": false`. The effort words are `low`, `high` and `xhigh`. So `medium` sends `low`, and `max` sends `xhigh`, the top word of the server. The output limit goes in `max_tokens`, because the API of Alibaba reads only that field for several Qwen models.
- `glm`, for the GLM models. Reasoning without a form goes back in `reasoning_content`. Each request says `"store": false`. The effort words are `low`, `high` and `max`, and the server reads every other word as `max`. So `medium` sends `low`, and `xhigh` sends `max`. These models always reason, and the server refuses the effort word `none`. So no level sends it. The output limit goes in `max_tokens`, because the own API of Z.ai ignores `max_completion_tokens`.

A setting of the endpoint or the model wins over what the wire format decides: `reasoning_field`, `reasoning_history`, `max_tokens_field`, `send_store`, `efforts`, `thinking_budget` and `extra_body`. A `reasoning_field` also wins over the form that an answer marked. A table of `efforts` replaces the table of the wire format. A level that the table does not hold sends no effort word.

## endpoints

More model servers. It is a list with the fields of `endpoint`. Each entry needs its own `name`. A model uses one of them through its field `endpoint`. A model without one uses the main endpoint.

## models

What crewhand knows about each model. A model that is not listed gets a window of 131072 tokens and no other limit.

| Field | Default | Meaning |
|---|---|---|
| `id` | | The model name that the server knows. |
| `name` | the `id` | The name of this entry. An agent or a helper role names its model by it. Two entries with one `id` and two names use one model of the server in two ways, each with its own window, limits and endpoint. No two entries have the same name. |
| `context_window` | 131072 | The size of the context in tokens. Compaction and the context note use it. |
| `max_tokens` | none | The most tokens of one answer. |
| `max_tokens_field` | the wire format decides | The request field of `max_tokens`: `max_tokens` or `max_completion_tokens`. Set it for a server that reads another field than the wire format sends. A server ignores the field that it does not read, and the limit then has no effect. |
| `efforts` | none | Maps a thinking level to the `reasoning_effort` word of the server. `null` sends no word. Without a map, the table of the wire format of the endpoint decides. It holds `low`, `medium`, `high`, `xhigh` and `max`, and the section on wire formats names the word of each. Another level sends no word. `openai` has no table and sends the level as it is. |
| `images` | false | The model takes images, so the agent gets the tool `read_image`. |
| `compaction.headroom_tokens` | an eighth of the window, from 6144 to 65536 | Tokens that stay free below the window, besides the answer. |
| `compaction.summary_max_tokens` | 8192 | The most tokens of a summary. |
| `compaction.end_above_tokens` | none | At the end of a turn, a longer history is compacted at once, while the server still has its prompt cache. Set it for a turn that a long pause follows. |
| `compaction.start_above_tokens` | none | When a run goes on with a session (`--resume`), a longer history is compacted before the new message. Set it for a run that follows a long pause and brings a new job. It does not count for helpers. |
| `reasoning_history` | `keep` | `keep` sends the reasoning of earlier answers back. `drop` leaves it out. The session records it either way. |
| `reasoning_field` | the field that the server used | The field that carries the reasoning back: `reasoning_content`, `reasoning` or `reasoning_text`. Or `thinking`, for a server that sends and takes the reasoning as parts of type `thinking` in the content of a message. An endpoint with the wire format `mistral` takes only `thinking`. A list, such as `[reasoning_content, reasoning]`, sends the reasoning in each of its fields. See below. |
| `endpoint` | the main endpoint | The `name` of one of `endpoints`. |

### Reasoning in several fields

A gateway can send the requests of one model to several backends, and two backends can read the reasoning of earlier answers from different fields. Then `reasoning_field: [reasoning_content, reasoning]` sends it in both, whatever field the answer came in. Use it only for such a server:

- A server that reads both fields would count the reasoning twice. vLLM takes `reasoning` and reads `reasoning_content` only when `reasoning` is missing, so it counts it once. llama.cpp gives each field that it does not know to the chat template, so a template that reads both fields counts it twice.
- A server that refuses a field that it does not know refuses the request.
- A list can name each form once. `thinking` must stand alone, because the reasoning would else be in the content and in a field. The wire format `mistral` takes only `thinking`.

Compaction starts at the smaller of 80% of the window, and the window minus the answer and the headroom. First it cuts long tool results. If that is not enough, a summary replaces the older messages.

## agent

| Field | Default | Meaning |
|---|---|---|
| `model` | (required) | The model of the main agent: the name of an entry of `models`, or a model name of the server that has no entry. `crewhand run --model` replaces it. |
| `effort` | none | The thinking level. `crewhand run --effort` replaces it. |
| `persona` | empty | Text at the start of the system prompt. |
| `skill_dirs` | none | More skill folders for this agent. |
| `write`, `edit` | true | Whether the agent gets the tools `write` and `edit`. |

## permission

`workspace-write` (the default): commands and file tools can write in the work folder and in the `/tmp` of the commands.

`read-only`: they cannot change files. Each command still gets an empty `/tmp` for scratch files. `crewhand run --read-only` sets it.

With the runner `unsandboxed`, nothing holds a command to this rule.

## helpers

The main agent can start helpers. A helper is an agent in the same process with its own session and context. Its final answer comes back to the main agent as a message.

| Field | Default | Meaning |
|---|---|---|
| `max_active` | 4 | The most helpers that run at once. |
| `control_tools` | true | The main agent also gets `wait_agent`, `list_agents` and `send_message`. |
| `roles[].tool` | | The tool that starts this role. It must start with `start_`. |
| `roles[].model` | that of the main agent | The model of the helper. |
| `roles[].effort` | that of the main agent, or none with a `model` | The thinking level of the helper. A role with a `model` of its own does not take the level of the main agent, because the level belongs to the model. |
| `roles[].persona` | that of the main agent | The persona of the helper. |
| `roles[].hide_tools` | none | Tools that the helper does not get, by the start of their names. A helper never gets the start tools. |
| `roles[].skill_dirs` | none | The skill folders of the helper, in place of those of the main agent. |

## mcp

A list of MCP servers. Their tools appear as `mcp__NAME__TOOL`. A server that offers resources also adds `list_mcp_resources`, `list_mcp_resource_templates` and `read_mcp_resource`.

| Field | Default | Meaning |
|---|---|---|
| `name` | | The name in the tool names. It must not contain `__`. |
| `url` | | A server over streamable HTTP. |
| `headers` | none | HTTP headers for it. |
| `bearer_env` | none | The variable that holds a token for `Authorization: Bearer TOKEN`. An unset or empty variable sends no header. It needs `url`. |
| `command` | | A server over stdio: the program and its arguments. Give `url` or `command`. |
| `timeout_ms` | 120000 | The time limit of one call. |

## sandbox

See [isolation](isolation.md) for what the sandbox protects and what it does not.

| Field | Default | Meaning |
|---|---|---|
| `runner` | `auto` | `auto`: bwrap if it works, else no command runs. `bwrap`: the worker does not start without bwrap. `unsandboxed`: no sandbox. A list: a program that takes the arguments of bwrap, such as a wrapper. |
| `failure_signatures` | none | Texts in the output of a command that mean the sandbox failed, not the command. |
| `tmp_dir` | none | A folder that the runner binds to `/tmp` for the commands. The file tools map `/tmp` to it, so that both see the same files. |
| `var_tmp_dir` | none | The same for `/var/tmp`. |
| `own_places` | none | Folders under `/tmp` or `/var/tmp` that the commands see at their own place. Full paths. |
| `hidden` | none | Folders that the runner hides from the commands. The file tools hide them too. It needs a runner program that really hides them. Full paths. Do not hide a folder inside a folder that the commands can write: a command can move the folder above it, and the hidden folder is then at a place that nothing hides. |
| `shown` | none | Folders inside hidden ones that the sandbox shows. Full paths. |

## skills and instructions

| Field | Default | Meaning |
|---|---|---|
| `skills.project` | `[.agents/skills]` | Skill folders relative to the root of the project. The root is the git repository, else the work folder. |
| `skills.global` | `[~/.agents/skills]` | Skill folders outside the project. |
| `instructions.global` | `[~/.agents/AGENTS.md]` | Instruction files that go to the model first. |
| `instructions.names` | `AGENTS.md`, `CLAUDE.md`, `AGENTS.local.md`, `CLAUDE.local.md` | Instruction files in each folder from the project root down to the work folder. |

A skill is a folder with a `SKILL.md` file. The file starts with YAML front matter that holds `name` and `description`. The model sees the list of skills and loads one with the tool `skill`.

crewhand reads the skills and the instruction files itself, outside the sandbox of the commands. So these rules hold for them:

- A skill or an instruction file of the project counts by its real place, as for the tool `read`. If a link leads to a folder of `sandbox.hidden`, crewhand does not read the file.
- A file that `skills.global` or `instructions.global` names can lie in a hidden folder. A link on the way to it must then lie in a hidden folder too, or belong to root, such as a link of the system. A command of the worker can make neither.
- crewhand reads no file of `/proc`, no pipe and no device. It reads at most the first 256 KB of a file, and it marks a longer file as cut. It looks at the first 1000 folders of a skill folder, by name.

If crewhand does not read such a file, it says so on standard error.

## sessions

| Field | Default | Meaning |
|---|---|---|
| `sessions.dir` | `$XDG_STATE_HOME/crewhand/sessions`, else `~/.local/state/crewhand/sessions` | The folder of the session files. See [sessions](sessions.md). Keep it outside the work folder, where a command can change the files. |
| `sessions.labels` | none | Names with a text each, such as `role: reviewer`. They go into the head of the session file of the worker as they are, so that a reader of the file knows what the session is for. crewhand does not read them, and the sessions of helpers have none. |

## notes

| Field | Default | Meaning |
|---|---|---|
| `time_after_secs` | none | After this many seconds of work, one note on the time. |
| `context` | false | A note when the context passes 50, 70 and 85 percent of the window. |
| `continue_after_limit.row`, `.times` | off. With `{}`: 2, 8 | When an answer stops at the length limit, a message asks the model to go on. The whole lines of the cut answer, or its text if it has no whole line, stay in the report, in front of the next answer. If the model calls a tool first, they do not, and a message asks for a whole report. If the rest does not arrive, the outcome has `report_cut`. At most `row` times in a row and `times` times in one task. |

## limits

| Field | Default | Meaning |
|---|---|---|
| `malformed_in_row` | 3 | A tool call whose arguments are not JSON gets a tool error. After this many such answers in a row, the turn ends with the status `malformed`. 0 ends it at the first one. |
| `turn_timeout_secs` | none | The most seconds of one turn. After that, the turn stops as at SIGTERM. The status is `timed_out`, and the exit status is 124. Without it, crewhand sets no limit, and the program that starts the worker must hold one. |
| `command_wait_ms` | 600000 | The most milliseconds that a call of `bash` waits for its command, whatever the call asks for. A command that passes them goes on as a background job, and the model gets the output so far. A lower value gives the model the control back sooner when a command hangs. From 1000 to 600000. |

## tool_output

A long tool output is kept whole in a file, and the model gets a digest: the first lines, the lines from the middle that look like a failure, the last lines, and the path of the file. The model can search the file with `grep` or read it in parts.

An output whose digest would not save at least half of it reaches the model whole. The digest applies to `bash`, `job_output`, `grep`, `glob`, MCP tools and the tools of programs.

The files go to `crewhand-out/` in the `/tmp` of the worker. The commands and the file tools both see them there. crewhand removes the folder at its end.

| Field | Default | Meaning |
|---|---|---|
| `inline_bytes` | 64000 | Output up to this size reaches the model as it is. From 1024 to 64000. |
| `own_limit` | none | Full names of tools that limit their answers themselves, such as `mcp__docs__search`. Their output reaches the model as it is up to 64000 bytes, also above `inline_bytes`. |
| `head_lines`, `tail_lines` | 25, 25 | The first and the last lines in a digest. |
| `match_lines` | 20 | The most lines from the middle in a digest. |
| `match_patterns` | error, fail, fatal, panic, exception, traceback, assert | Regular expressions, without case, for the lines from the middle. |
| `line_chars` | 240 | The most characters of one line in a digest. |
| `file_bytes` | 33554432 | The most bytes of one kept file. |
| `read_call_bytes` | 0 | The most characters of the answer of one `read` call that names several files. The answer says which files to read in another call. 0 keeps the limit of the tool, 100000. |
| `note_repeated_reads` | `true` | A `read` that would give the same text as an earlier answer that the conversation still holds gets a short note in its place. The same call once more gives the text. |
| `read_bytes` | 0 | A `read` without `limit` gives the lines of the first this many bytes, and says how to read on. `whole: true` reads it all. 0 reads up to the 2000 lines of the tool. |

## hooks and tools

Programs that run at points of the loop, and tools that programs run. See [hooks](hooks.md).

## prompts

A map from the name of a text in `prompts/` to a text that replaces it:

```yaml
prompts:
  rule-facts: Check each fact of your final answer in a file or a command output of this session.
  note-time: "You have worked {minutes} minutes. Finish the current step, then report."
```

A replacement must use the same `{placeholders}` as the text it replaces. An unknown name is an error that lists the valid names.
