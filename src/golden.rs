//! Golden transcripts of the agent loop. Each scenario runs real agents against a scripted model
//! server, a fake sandbox runner and a fake MCP server, and captures the request bodies, the
//! session records and the result of each turn. The files in `tests/golden` must stay byte for
//! byte. `CREWHAND_UPDATE_GOLDEN=1` writes them anew, and the skill `golden-transcripts` says when
//! that is right.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::agent::{Agent, Profile, Shared, Stop};
use crate::config::{Compaction, Config, ContinueAfterLimit, HookEvent, HookSpec, McpServer, Model, Role, ToolSpec};
use crate::hooks::{Extension, FromConfig};
use crate::session::{Session, read_text};

/// What a scripted model answers at one step: tool calls, a text, or an error status.
/// `prompt` is the number of prompt tokens that the answer reports.
struct Script {
    lead: Vec<Value>,
    helper: Vec<Value>,
}

type Bodies = Arc<Mutex<Vec<(String, Value)>>>;

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = socket.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&raw).to_string();
        if let Some((head, rest)) = text.split_once("\r\n\r\n") {
            let length: usize = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
            if rest.len() >= length {
                return rest.get(..length).and_then(|body| serde_json::from_str(body).ok());
            }
        }
    }
}

fn system_of(body: &Value) -> String {
    body["messages"][0]["content"].as_str().unwrap_or("").to_string()
}

fn job_in(body: &Value) -> String {
    let id = Regex::new(r"bash-[0-9a-f]{16}").unwrap();
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .find_map(|m| id.find(m["content"].as_str().unwrap_or("")).map(|f| f.as_str().to_string()))
        .unwrap_or_default()
}

async fn model_server(listener: tokio::net::TcpListener, script: Arc<Script>, bodies: Bodies) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let script = script.clone();
        let bodies = bodies.clone();
        tokio::spawn(async move {
            let Some(body) = read_request(&mut socket).await else { return };
            let helper = system_of(&body).contains("You are a helper.");
            let who = if helper { "helper" } else { "lead" };
            bodies.lock().unwrap().push((who.to_string(), body.clone()));
            let step = body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count();
            let answer = scripted(&script, &body, helper, step);
            if helper {
                // The helper answers late, so that the steps of the lead come in one order.
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.write_all(reply(&answer, &body, step).as_bytes()).await;
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.shutdown().await;
        });
    }
}

fn scripted(script: &Script, body: &Value, helper: bool, step: usize) -> Value {
    if crate::compact::is_summary_request(body) {
        return json!({"text": "SUMMARY-1"});
    }
    let list = if helper { &script.helper } else { &script.lead };
    let answer = list.get(step).cloned().unwrap_or(json!({"text": "out of script"}));
    // A step of a compacted history can answer otherwise.
    match answer.get("compacted") {
        Some(other) if body.to_string().contains("<compacted-summary>") => other.clone(),
        _ => answer,
    }
}

fn reply(answer: &Value, body: &Value, step: usize) -> String {
    if let Some(status) = answer["status"].as_u64() {
        let text = answer["body"].as_str().unwrap_or("");
        return format!("HTTP/1.1 {status} Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
    }
    let mut delta = json!({"role": "assistant"});
    let finish = match answer.get("calls") {
        Some(list) => {
            let job = job_in(body);
            let calls: Vec<Value> = list
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let args = c[1].as_str().map_or_else(|| c[1].to_string(), str::to_string).replace("$JOB", &job);
                    json!({"index": i, "id": format!("c{step}-{i}"), "type": "function", "function": {"name": c[0], "arguments": args}})
                })
                .collect();
            delta["tool_calls"] = json!(calls);
            "tool_calls"
        }
        None => {
            delta["content"] = answer["text"].clone();
            answer["finish"].as_str().unwrap_or("stop")
        }
    };
    if let Some(reasoning) = answer["reasoning"].as_str() {
        delta["reasoning_content"] = json!(reasoning);
    }
    let prompt = answer["prompt"].as_u64().unwrap_or(10);
    // As a router does: each chunk names the model that answered and the provider that served it.
    let (model, provider) = (format!("{}-2026", body["model"].as_str().unwrap_or("")), "scripted");
    let events = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"model": model, "provider": provider, "choices": [{"index": 0, "delta": delta}]}),
        json!({"model": model, "provider": provider, "choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": {"prompt_tokens": prompt, "completion_tokens": 3}})
    );
    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}")
}

async fn mcp_server(listener: tokio::net::TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        tokio::spawn(async move {
            let Some(message) = read_request(&mut socket).await else { return };
            let id = message["id"].clone();
            let result = match message["method"].as_str().unwrap_or("") {
                "initialize" => json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}, "resources": {}}, "instructions": "FAKE MCP: use lookup."}),
                "tools/list" => {
                    json!({"tools": [{"name": "lookup", "description": "Look up a name.", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}}]})
                }
                "tools/call" => json!({"content": [{"type": "text", "text": format!("LOOKUP {}", message["params"]["arguments"])}], "isError": false}),
                "resources/list" => json!({"resources": [{"uri": "x://a", "name": "a"}]}),
                "resources/read" => json!({"contents": [{"uri": message["params"]["uri"], "text": "RESOURCE A"}]}),
                _ => Value::Null,
            };
            let reply = if id.is_null() {
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                let text = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
            };
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.write_all(reply.as_bytes()).await;
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.shutdown().await;
        });
    }
}

/// An orchestrator as programs of the config: a `before_tool` hook that denies a path in `/x/`,
/// an `after_tool` hook that adds notes, and the command tool `ask_planner`, which writes its
/// answer to the file that its last argument names.
const FAKE_POLICY: &str = r#"#!/bin/sh
case "$1" in
  fence) case $(cat) in *'"/x/'*) echo '{"decision": "deny", "reason": "The path is outside the folders of this task."}' ;; esac ;;
  notes)
    case $(cat) in
      *'Unresolved reference: UserRepo'*) echo '{"note": "Code find: UserRepo is defined in lib-x at X.kt"}' ;;
      *javap*) echo '{"note": "Code index: use the project lib-x for this library, not the files."}' ;;
      *'http://'*) echo '{"note": "Code index: this reads the source of a repository by hand."}' ;;
    esac ;;
  ask)
    case $(cat) in
      *'"short"'*) echo "Ask a whole question: what the task says, what you found, and the choices." ;;
      *) printf '## Answer 1\n\nAnswer: Use findActive.\n' >>"$2"; echo "Answer: Use findActive." ;;
    esac ;;
esac
exit 0
"#;

const FAKE_RUNNER: &str = "#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done\n[ \"$#\" -gt 0 ] || exit 0\nshift\nexec \"$@\"\n";

struct Env {
    root: PathBuf,
    bin: PathBuf,
    mcp_url: String,
}

const RULE_FACTS: &str = "Check each fact of your final answer before you give it: in a file, a command output, the code index or a page that you read in this session. Do not state a class, a method, a default value or a version of a library from memory. If you could not check a fact, say so.";

/// The config that every scenario starts from, as an orchestrator writes it for a worker: its
/// provider name, its rule about facts, and skill folders and instruction files in `.agent` next to
/// the shared places in `.agents`.
fn base_config(model_url: &str) -> Config {
    let own = PathBuf::from(std::env::var_os("HOME").expect("the hermetic home")).join(".agent");
    let mut c = Config::default();
    c.endpoint.name = "router".into();
    c.prompts.insert("rule-facts".into(), RULE_FACTS.into());
    c.skills.project = vec![".agent/skills".into(), ".agents/skills".into()];
    c.skills.global = vec![own.join("skills"), "~/.agents/skills".into()];
    c.instructions.global = vec![own.join("AGENTS.md"), "~/.agents/AGENTS.md".into()];
    c.endpoint.base_url = model_url.to_string();
    c.endpoint.idle_timeout_ms = 20_000;
    c.models = vec![Model { id: "m".into(), context_window: 100_000, max_tokens: Some(1000), ..Model::default() }];
    c.agent.persona = "You are a coder.".into();
    c.agent.model = "m".into();
    c
}

struct Scenario {
    name: &'static str,
    lead: &'static str,
    helper: &'static str,
    setup: fn(&mut Config, &Env),
    writable: bool,
    then: Option<&'static str>,
}

fn none(_: &mut Config, _: &Env) {}

fn scenario_tmp(scenario: &Scenario, root: &Path, work: &Path) -> crate::tools::tmp::TmpView {
    use crate::tools::tmp::TmpView;
    match scenario.name {
        "own_tmp" | "long_output" => {
            let own = root.join("own-tmp");
            std::fs::create_dir_all(&own).unwrap();
            TmpView { own: Some(own), var_tmp: None, sandboxed: true, real: vec![work.to_path_buf()] }
        }
        "own_var_tmp" => {
            let own = root.join("own-tmp");
            std::fs::create_dir_all(own.join(".var-tmp")).unwrap();
            TmpView { var_tmp: Some(own.join(".var-tmp")), own: Some(own), sandboxed: true, real: vec![work.to_path_buf()] }
        }
        "tmp_without_own" | "var_tmp_without_own" => TmpView { own: None, var_tmp: None, sandboxed: true, real: vec![work.to_path_buf()] },
        _ => TmpView::default(),
    }
}

static HOME: Once = Once::new();

/// One home folder for all tests, without instruction files or skills of the user.
fn hermetic_home() {
    HOME.call_once(|| {
        let home = std::env::temp_dir().join(format!("crewhand-golden-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        // SAFETY: this runs once, before the first golden scenario starts a worker. Another test
        // thread that reads the environment at the same moment can still race with the write, which
        // these tests accept.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("CREWHAND_MALFORMED");
        }
    });
}

fn turn_result(result: Result<String, Stop>) -> Value {
    match result {
        Ok(text) => json!({"exit": 0, "report": text}),
        Err(Stop::Malformed(text)) => json!({"exit": 1, "error": text}),
        Err(Stop::Failed(e)) => match e.downcast_ref::<crate::llm::Unserved>() {
            Some(server) => json!({"exit": 1, "error": format!("{e:#}"), "why": server.why, "server": server.server()}),
            None => json!({"exit": 1, "error": format!("{e:#}")}),
        },
    }
}

fn records(sessions: &Path) -> Value {
    let mut files: Vec<(bool, String, Vec<Value>)> = Vec::new();
    for entry in std::fs::read_dir(sessions).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let text = read_text(&entry.path().join(crate::session::FILE)).unwrap_or_default();
        let lines: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let created = lines.first().map(|l| l["createdAt"].as_u64().unwrap_or(0)).unwrap_or(0);
        files.push((!name.starts_with("session-"), format!("{created:020}"), lines));
    }
    files.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Value::Array(files.into_iter().map(|(_, _, lines)| Value::Array(lines)).collect())
}

fn normalize(text: &str, root: &Path) -> String {
    let mut out = text.replace(&root.display().to_string(), "<ROOT>");
    for (pattern, with) in
        [(r#""(time|createdAt)": \d+"#, r#""$1": 0"#), (r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<UUID>"), (r"bash-[0-9a-f]{16}", "<JOB>")]
    {
        out = Regex::new(pattern).unwrap().replace_all(&out, with).into_owned();
    }
    out
}

fn folders(scenario: &Scenario) -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("crewhand-golden-{}-{}", scenario.name, uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("work/sub")).unwrap();
    let root = root.canonicalize().unwrap();
    let work = root.join("work");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(work.join("a.txt"), "alpha\n").unwrap();
    std::fs::write(work.join("b.txt"), "beta\nalpha two\n").unwrap();
    std::fs::write(work.join("sub/c.txt"), "gamma\n").unwrap();
    std::fs::write(work.join("big.txt"), format!("{}\n", "b".repeat(99)).repeat(200)).unwrap();
    std::fs::write(work.join("img.png"), b"\x89PNG\r\n\x1a\nPIXELS").unwrap();
    std::fs::create_dir_all(work.join(".agent/skills/demo")).unwrap();
    std::fs::write(work.join(".agent/skills/demo/SKILL.md"), "---\nname: demo\ndescription: A demo skill.\n---\nDo the demo.\n").unwrap();
    std::fs::write(root.join("plan.md"), "## Task 1: list\n\nGoal: list users.\n").unwrap();
    // One fixed time for each file, so that the order of glob (newest first) is the same in each run.
    let fixed = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for file in ["a.txt", "b.txt", "sub/c.txt", "big.txt", "img.png", ".agent/skills/demo/SKILL.md"] {
        std::fs::File::options().write(true).open(work.join(file)).unwrap().set_modified(fixed).unwrap();
    }
    crate::testing::script(&bin.join("policy"), FAKE_POLICY);
    crate::testing::script(&bin.join("runner"), FAKE_RUNNER);

    (root, work, bin)
}

/// The model server and the MCP server of a scenario, and the shared state of its worker, with the
/// bodies of the requests that the model server gets.
async fn worker(scenario: &Scenario, root: &Path, work: &Path, bin: &Path) -> (Arc<Shared>, Bodies) {
    let model = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let mcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_url = format!("http://{}/mcp", mcp.local_addr().unwrap());
    let script_data = Arc::new(Script {
        lead: serde_json::from_str(scenario.lead).unwrap(),
        helper: if scenario.helper.is_empty() { Vec::new() } else { serde_json::from_str(scenario.helper).unwrap() },
    });
    let bodies: Bodies = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(model_server(model, script_data, bodies.clone()));
    tokio::spawn(mcp_server(mcp));

    let env = Env { root: root.to_path_buf(), bin: bin.to_path_buf(), mcp_url };
    let mut config = base_config(&model_url);
    (scenario.setup)(&mut config, &env);
    let clients = crate::tools::mcp::connect_all(&config.mcp).await;
    let runner = Some(vec![bin.join("runner").display().to_string()]);
    let extensions: Vec<Arc<dyn Extension>> = vec![Arc::new(FromConfig::new(&config))];
    let prompts = crate::prompts::Prompts::new(&config.prompts);
    let tmp = scenario_tmp(scenario, root, work);
    let output = Arc::new(crate::tools::output::Store::new(&config.tool_output, &tmp, prompts.clone()));
    let shared = Arc::new(Shared {
        gate: Arc::new(crate::agent::gate::Gate::new(config.endpoint.parallel)),
        config,
        extensions,
        prompts,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        mcp: clients,
        cwd: work.to_path_buf(),
        git_root: None,
        sessions: root.join("sessions"),
        writable: scenario.writable,
        runner,
        started: Instant::now() - Duration::from_secs(120),
        tmp,
        view: Default::default(),
        output,
    });
    (shared, bodies)
}

async fn run(scenario: &Scenario) -> String {
    hermetic_home();
    let (root, work, bin) = folders(scenario);
    let (shared, bodies) = worker(scenario, &root, &work, &bin).await;
    let mut results = Vec::new();
    let session = Session::create(&shared.sessions, &work, false).unwrap();
    let mut agent = Agent::new(shared.clone(), Profile::main(&shared.config), session, Vec::new());
    agent.open("The task.".into());
    results.push(turn_result(agent.run_turn(None).await));
    if let Some(input) = scenario.then {
        let id = agent.session.id.clone();
        drop(agent);
        let opened = Session::open(&shared.sessions, &id).unwrap();
        let begin = crate::worker::Begin::Resume(opened, input.to_string());
        let (mut again, input) = crate::worker::agent_for(&shared, begin, &shared.sessions, &work).unwrap();
        results.push(turn_result(again.run_turn(input).await));
    }
    let captured = bodies.lock().unwrap().clone();
    let mut by_agent: HashMap<String, Vec<Value>> = HashMap::new();
    for (who, body) in captured {
        by_agent.entry(who).or_default().push(body);
    }
    let golden = json!({
        "requests": by_agent,
        "sessions": records(&shared.sessions),
        "results": results,
        "answers_file": std::fs::read_to_string(root.join("plan.answers.md")).unwrap_or_default(),
    });
    let text = normalize(&serde_json::to_string_pretty(&golden).unwrap(), &root);
    #[expect(clippy::let_underscore_must_use, reason = "a folder that stays behind does not change the result of the test")]
    let _ = std::fs::remove_dir_all(&root);
    text
}

async fn check(scenario: Scenario) {
    let got = run(&scenario).await;
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(format!("{}.json", scenario.name));
    if std::env::var_os("CREWHAND_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&file).unwrap_or_else(|_| panic!("no golden {}: run with CREWHAND_UPDATE_GOLDEN=1", file.display()));
    if got != want {
        let line = got.lines().zip(want.lines()).position(|(a, b)| a != b).unwrap_or(0);
        let show = |t: &str| t.lines().skip(line.saturating_sub(3)).take(8).collect::<Vec<_>>().join("\n");
        panic!("golden {} differs at line {}:\n--- golden\n{}\n--- now\n{}", scenario.name, line + 1, show(&want), show(&got));
    }
}

fn text(path: PathBuf) -> String {
    path.display().to_string()
}

/// A hook of the program `policy` of the scenario with its first argument `what`.
fn policy_hook(e: &Env, event: HookEvent, what: &str) -> HookSpec {
    HookSpec { event, command: vec![text(e.bin.join("policy")), what.into()], tools: Vec::new(), timeout_secs: 30, helpers: true }
}

fn fence(c: &mut Config, e: &Env) {
    c.hooks.push(policy_hook(e, HookEvent::BeforeTool, "fence"));
}

fn notes(c: &mut Config, e: &Env) {
    c.hooks.push(policy_hook(e, HookEvent::AfterTool, "notes"));
    c.notes.time_after_secs = Some(60);
    c.notes.context = true;
}

fn continue_on(c: &mut Config, _: &Env) {
    c.notes.continue_after_limit = Some(ContinueAfterLimit::default());
}

fn small_window(c: &mut Config, _: &Env) {
    c.models[0].context_window = 10_000;
    c.models[0].compaction = Some(Compaction { headroom_tokens: 1250, summary_max_tokens: 500, end_above_tokens: None });
}

fn helpers(c: &mut Config, _: &Env) {
    c.helpers.roles =
        vec![Role { tool: "start_researcher".into(), model: Some("m".into()), persona: Some("You are a helper.".into()), hide_tools: vec!["mcp__".into()], ..Role::default() }];
    c.helpers.control_tools = true;
}

fn mcp(c: &mut Config, e: &Env) {
    c.mcp = vec![McpServer { name: "web".into(), url: Some(e.mcp_url.clone()), timeout_ms: 5000, ..McpServer::default() }];
}

fn ask(c: &mut Config, e: &Env) {
    c.tools.push(ToolSpec {
        name: "ask_planner".into(),
        description: "Ask the planner of your task a question about the plan, when the task and the code disagree.".into(),
        parameters: json!({"type": "object", "properties": {"question": {"type": "string", "description": "The question, with what the task says and what you found."}},
                           "required": ["question"], "additionalProperties": false}),
        command: vec![text(e.bin.join("policy")), "ask".into(), text(e.root.join("plan.answers.md"))],
        timeout_secs: 60,
        helpers: false,
    });
}

fn images(c: &mut Config, _: &Env) {
    c.models[0].images = true;
}

#[tokio::test]
async fn golden_file_tools_in_order() {
    check(Scenario {
        name: "file_tools",
        lead: r#"[
          {"calls": [["read", {"file_path": "a.txt"}], ["glob", {"pattern": "*.txt"}], ["write", {"file_path": "new.txt", "content": "x\n"}],
                     ["read", {"paths": ["a.txt", "b.txt", "nope.txt"]}], ["grep", {"pattern": "alpha"}], ["edit", {"file_path": "new.txt", "old_string": "x", "new_string": "y"}],
                     ["todo_write", {"todos": [{"content": "one", "status": "in_progress"}]}], ["skill", {"name": "demo"}],
                     ["working_directory", {"cd": "sub"}], ["read", {"file_path": "c.txt"}], ["working_directory", {}]]},
          {"calls": [["read", {"file_path": "new.txt", "offset": 1, "limit": 1}], ["read", {"path": "wrong"}], ["nosuch", {}]]},
          {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_bash_and_jobs() {
    check(Scenario {
        name: "bash_jobs",
        lead: r#"[
          {"calls": [["bash", {"command": "echo hi; echo err >&2", "description": "say hi"}], ["bash", {"command": "exit 3"}],
                     ["bash", {"command": "sleep 0.3; echo bg", "run_in_background": true}]]},
          {"calls": [["job_list", {}], ["job_output", {"job_id": "$JOB", "wait": true, "timeout_ms": 5000}]]},
          {"calls": [["job_kill", {"job_id": "$JOB"}], ["bash", {"command": "pwd", "workdir": "sub"}]]},
          {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_fence_and_repeats() {
    check(Scenario {
        name: "fence_repeats",
        lead: r#"[
          {"calls": [["read", {"file_path": "/x/secret"}], ["read", {"file_path": "a.txt"}], ["write", {"file_path": "/x/out", "content": "no"}],
                     ["write", {"file_path": "../outside.txt", "content": "no"}], ["bash", {"command": "ls", "sandbox_permissions": "danger-full-access"}]]},
          {"calls": [["read", {"file_path": "a.txt"}]]},
          {"calls": [["read", {"file_path": "a.txt"}]]},
          {"text": "done"}]"#,
        helper: "",
        setup: fence,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_read_only_session() {
    check(Scenario {
        name: "read_only",
        lead: r#"[{"calls": [["write", {"file_path": "w.txt", "content": "no"}], ["edit", {"file_path": "a.txt", "old_string": "alpha", "new_string": "x"}], ["read", {"file_path": "a.txt"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: false,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_plugin_notes() {
    check(Scenario {
        name: "plugin_notes",
        lead: r#"[
          {"calls": [["bash", {"command": "echo 'e: Unresolved reference: UserRepo'"}]], "prompt": 55000},
          {"calls": [["bash", {"command": "echo javap -c Foo.class"}]], "prompt": 72000},
          {"calls": [["bash", {"command": "echo curl -s http://example.org/raw/A.java"}]], "prompt": 76000},
          {"calls": [["read", {"file_path": "/tmp/crewhand-golden-missing"}]], "prompt": 79000},
          {"text": "done"}]"#,
        helper: "",
        setup: notes,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_continue_after_limit() {
    check(Scenario {
        name: "continue_after_limit",
        lead: r#"[{"text": "part one", "finish": "length"}, {"text": "part two", "finish": "length"}, {"text": "part three", "finish": "length"}]"#,
        helper: "",
        setup: continue_on,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_malformed_calls() {
    check(Scenario {
        name: "malformed",
        lead: r#"[
          {"calls": [["read", "{\"file_path\": \"a.t"], ["read", {"file_path": "a.txt"}]], "reasoning": "first try"},
          {"calls": [["bash", "{\"command\": \"ls"]]},
          {"calls": [["bash", "{\"command\": \"ls"]]},
          {"calls": [["bash", "{\"command\": \"ls"]]},
          {"calls": [["bash", "{\"command\": \"ls"]]}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: Some("Go on."),
    })
    .await;
}

#[tokio::test]
async fn golden_compaction() {
    check(Scenario {
        name: "compaction",
        lead: r#"[{"calls": [["read", {"file_path": "big.txt"}]], "prompt": 9000}, {"text": "done", "prompt": 100}]"#,
        helper: "",
        setup: small_window,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_context_overflow() {
    check(Scenario {
        name: "overflow",
        lead: r#"[{"calls": [["read", {"file_path": "a.txt"}]], "compacted": {"text": "done after the compaction"}},
                  {"status": 400, "body": "This model's maximum context length is 32768 tokens"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_refused_for_reasons_of_the_account() {
    check(Scenario {
        name: "refused",
        lead: r#"[{"calls": [["read", {"file_path": "a.txt"}]]},
                  {"status": 402, "body": "{\"error\": {\"message\": \"Insufficient credits. Add more credits and retry the request.\", \"code\": 402}}"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_helpers_and_restore() {
    check(Scenario {
        name: "helpers",
        lead: r#"[
          {"calls": [["start_researcher", {"description": "find", "name": "res-a", "prompt": "Find it.", "cwd": "sub"}], ["start_researcher", {"description": "x", "prompt": "y", "name": "Bad Name"}]]},
          {"calls": [["wait_agent", {"timeout_ms": 20000}]]},
          {"calls": [["list_agents", {}]]},
          {"calls": [["send_message", {"agent": "res-a", "message": "More."}], ["send_message", {"agent": "nobody", "message": "x"}]]},
          {"calls": [["wait_agent", {"timeout_ms": 20000}]]},
          {"text": "lead done"},
          {"calls": [["send_message", {"agent": "res-a", "message": "Third."}]]},
          {"calls": [["wait_agent", {"timeout_ms": 20000}]]},
          {"text": "lead done again"}]"#,
        helper: r#"[{"calls": [["read", {"file_path": "c.txt"}]]}, {"text": "helper answer 1"}, {"text": "helper answer 2"}, {"text": "helper answer 3"}]"#,
        setup: helpers,
        writable: true,
        then: Some("Again."),
    })
    .await;
}

#[tokio::test]
async fn golden_resume() {
    check(Scenario {
        name: "resume",
        lead: r#"[{"calls": [["working_directory", {"cd": "sub"}], ["read", {"file_path": "c.txt"}]], "reasoning": "look first"}, {"text": "first done"},
                  {"calls": [["read", {"file_path": "c.txt"}]]}, {"text": "second done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: Some("Next."),
    })
    .await;
}

#[tokio::test]
async fn golden_mcp_tools() {
    check(Scenario {
        name: "mcp",
        lead: r#"[{"calls": [["mcp__web__lookup", {"name": "UserRepo"}], ["list_mcp_resources", {"server": "web"}], ["read_mcp_resource", {"server": "web", "uri": "x://a"}],
                             ["list_mcp_resource_templates", {"server": "web"}], ["mcp__web__missing", {}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: mcp,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_ask_planner() {
    check(Scenario {
        name: "ask_planner",
        lead: r#"[{"calls": [["ask_planner", {"question": "Task 1 says findAll, but the code has only findActive. Which one?"}], ["ask_planner", {"question": "short"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: ask,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_read_image() {
    check(Scenario {
        name: "read_image",
        lead: r#"[{"calls": [["read_image", {"file_path": "img.png"}], ["read_image", {"file_path": "a.txt"}]]}, {"text": "done"}]"#,
        helper: "",
        setup: images,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_own_tmp() {
    check(Scenario {
        name: "own_tmp",
        lead: r#"[{"calls": [["write", {"file_path": "/tmp/canary/p.txt", "content": "canary\n"}], ["read", {"file_path": "/tmp/canary/p.txt"}],
                             ["glob", {"pattern": "*.txt", "path": "/tmp/canary"}], ["grep", {"pattern": "canary", "path": "/tmp"}],
                             ["bash", {"command": "cat p.txt; pwd", "workdir": "/tmp/canary"}], ["edit", {"file_path": "/tmp/canary/p.txt", "old_string": "canary", "new_string": "bird"}],
                             ["read", {"file_path": "/tmp/canary/p.txt"}], ["read", {"file_path": "/tmp/../etc/hostname"}], ["read", {"file_path": "a.txt"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

fn short_inline(config: &mut Config, _: &Env) {
    config.tool_output.inline_bytes = 1024;
}

/// A long output reaches the model as a digest, and the file that keeps it is there for read and grep.
#[tokio::test]
async fn golden_long_output() {
    check(Scenario {
        name: "long_output",
        lead: r#"[{"calls": [["bash", {"command": "seq 1 1000 | sed 's/^200$/test round FAILED/'"}]]},
                  {"calls": [["read", {"file_path": "/tmp/crewhand-out/out-0001.txt", "offset": 199, "limit": 2}], ["grep", {"pattern": "FAILED", "path": "/tmp/crewhand-out"}]]},
                  {"calls": [["bash", {"command": "seq 1 300 | sed 's/^/line /' > big.txt"}], ["grep", {"pattern": "^line", "path": "big.txt"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: short_inline,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_tmp_without_own_folder() {
    check(Scenario {
        name: "tmp_without_own",
        lead: r#"[{"calls": [["write", {"file_path": "/tmp/x.txt", "content": "no"}], ["edit", {"file_path": "/tmp/x.txt", "old_string": "a", "new_string": "b"}],
                             ["read", {"file_path": "/tmp/crewhand-golden-missing"}], ["write", {"file_path": "w.txt", "content": "yes"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_own_var_tmp() {
    check(Scenario {
        name: "own_var_tmp",
        lead: r#"[{"calls": [["write", {"file_path": "/var/tmp/img/a.txt", "content": "image\n"}], ["read", {"file_path": "/var/tmp/img/a.txt"}],
                             ["glob", {"pattern": "*.txt", "path": "/var/tmp"}], ["bash", {"command": "cat a.txt; pwd", "workdir": "/var/tmp/img"}],
                             ["write", {"file_path": "/tmp/t.txt", "content": "tmp\n"}], ["read", {"paths": ["/tmp/t.txt", "/var/tmp/img/a.txt"]}],
                             ["read", {"file_path": "/var/tmp/../log/x"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}

#[tokio::test]
async fn golden_var_tmp_without_own_folder() {
    check(Scenario {
        name: "var_tmp_without_own",
        lead: r#"[{"calls": [["write", {"file_path": "/var/tmp/x.txt", "content": "no"}], ["read", {"file_path": "/var/tmp/crewhand-golden-missing"}]]},
                  {"text": "done"}]"#,
        helper: "",
        setup: none,
        writable: true,
        then: None,
    })
    .await;
}
