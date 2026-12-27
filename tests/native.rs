//! `crewhand run` end to end: the binary with a native config, a scripted model server, a policy hook,
//! a hook after the answer, a command tool and the JSON output.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

// The helpers of the tests of the crate.
#[path = "../src/testing.rs"]
#[expect(dead_code, reason = "these tests need a part of them")]
mod testing;
use testing::{Folder, Response, http, script, serve, stream, tool_calls, tool_texts};

type Bodies = Arc<Mutex<Vec<Value>>>;

/// A model server that answers each request with the next entry of `script`: tool calls, or a
/// text with its finish reason. It keeps each body.
async fn model(script: Vec<Value>) -> (String, Bodies) {
    let bodies = Bodies::default();
    let seen = bodies.clone();
    let url = serve(move |request| {
        let mut seen = seen.lock().unwrap();
        let step = seen.len();
        seen.push(request.body);
        Response::Send(answer(script.get(step).unwrap_or(&json!({"text": "out of script"})), step))
    })
    .await;
    (url, bodies)
}

fn answer(entry: &Value, step: usize) -> String {
    let (delta, finish) = match entry.get("calls") {
        Some(calls) => {
            let calls = calls.as_array().unwrap().iter().map(|c| (c[0].as_str().unwrap().to_string(), c[1].to_string()));
            (json!({"tool_calls": tool_calls(&format!("c{step}-"), calls)}), "tool_calls")
        }
        None => (json!({"content": entry["text"]}), entry["finish"].as_str().unwrap_or("stop")),
    };
    let usage = json!({"prompt_tokens": 100, "completion_tokens": 5});
    stream(&[json!({"choices": [{"index": 0, "delta": delta}]}), json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": usage})])
}

/// The folder of a run, with an empty work folder in it.
fn run_folder() -> Folder {
    let root = Folder::new();
    std::fs::create_dir(root.join("work")).unwrap();
    root
}

/// `crewhand run` with a config and a task, in the work folder of `root`, with a JSON outcome.
fn worker(root: &Folder, config: &str, task: &str) -> tokio::process::Command {
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), task).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"));
    command.arg("run").arg("-c").arg(root.join("crewhand.yaml")).arg("--cwd").arg(root.join("work")).arg("--task").arg(root.join("task.md"));
    command.args(["--output", "json"]).env("HOME", root.as_path()).kill_on_drop(true);
    command
}

/// Waits for the end of a worker. The result is its JSON outcome and what it wrote to standard error.
async fn outcome(mut worker: tokio::process::Command, status: i32) -> (Value, String) {
    let out = tokio::time::timeout(Duration::from_secs(60), worker.output()).await.unwrap().unwrap();
    read_outcome(&out, status)
}

fn read_outcome(out: &std::process::Output, status: i32) -> (Value, String) {
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(status), "{stderr}");
    (serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout))), stderr)
}

/// A config with a policy hook, a hook after the answer and a command tool, as programs in `root`.
fn config_with_hooks(url: &str, root: &std::path::Path) -> String {
    format!(
        "endpoint: {{base_url: '{url}/v1', idle_timeout_ms: 10000}}
agent: {{model: m, persona: You are a tester.}}
sandbox: {{runner: unsandboxed}}
sessions: {{dir: '{root}/sessions'}}
skills: {{project: [], global: []}}
instructions: {{global: [], names: []}}
hooks:
  - {{event: before_tool, command: ['{root}/policy'], tools: [write, edit]}}
  - {{event: after_answer, command: ['{root}/again']}}
tools:
  - name: ask_lead
    description: Ask the lead.
    parameters: {{type: object, properties: {{question: {{type: string}}}}, required: [question]}}
    command: ['{root}/ask']
",
        root = root.display()
    )
}

#[tokio::test]
async fn a_worker_with_hooks_and_a_command_tool_gives_json() {
    let root = run_folder();
    // The policy hook denies writes. The answer hook asks for one more look, once.
    script(&root.join("policy"), "#!/bin/sh\ncase $(cat) in *'\"tool\":\"write\"'*) echo '{\"decision\": \"deny\", \"reason\": \"no writes in this test\"}' ;; esac\n");
    script(
        &root.join("again"),
        &format!("#!/bin/sh\ncat >/dev/null\n[ -e '{0}/asked' ] && exit 0\ntouch '{0}/asked'\necho '{{\"continue\": \"Check once more.\"}}'\n", root.display()),
    );
    script(&root.join("ask"), "#!/bin/sh\ncat >/dev/null\necho 'Because the lead says so.'\n");

    let steps = vec![
        json!({"calls": [["write", {"file_path": "x.txt", "content": "x"}], ["ask_lead", {"question": "Why?"}], ["bash", {"command": "echo hi from bash"}]]}),
        json!({"text": "first answer"}),
        json!({"text": "done"}),
    ];
    let (url, bodies) = model(steps).await;
    let (outcome, _) = outcome(worker(&root, &config_with_hooks(&url, &root), "Test the hooks.\n"), 0).await;
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["report"], "done");
    assert_eq!(outcome["usage"]["requests"], 3);
    let session = outcome["session_id"].as_str().unwrap();
    assert!(root.join("sessions").join(session).join("session.v4.jsonl.zstd").is_file());

    let bodies = bodies.lock().unwrap();
    let results = tool_texts(&bodies[1]);
    assert_eq!(results[0], "Error: no writes in this test");
    assert_eq!(results[1], "Because the lead says so.");
    assert!(results[2].starts_with("hi from bash"), "{results:?}");
    assert!(!root.join("work/x.txt").exists());
    let last_user = bodies[2]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap().clone();
    assert_eq!(last_user["content"], "Check once more.");
    let tools: Vec<&str> = bodies[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
    assert!(tools.contains(&"ask_lead") && tools.contains(&"bash"), "{tools:?}");
    let system = bodies[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("You are a tester.") && !system.contains("code index"), "the native rules name no tool of an orchestrator");
}

#[tokio::test]
async fn the_outcome_and_the_hook_of_the_end_say_that_the_report_is_cut() {
    let cut = json!({"text": "Status: done\n\nOne.\nTw", "finish": "length"});
    for (rest, report, is_cut) in [("Two.", "Status: done\n\nOne.\nTwo.", None), ("", "Status: done\n\nOne.", Some(true))] {
        let root = run_folder();
        script(&root.join("keep"), "#!/bin/sh\ncat > \"$1\"\n");
        let (url, _) = model(vec![cut.clone(), json!({"text": rest})]).await;
        let config = format!(
            "endpoint: {{base_url: '{url}/v1', idle_timeout_ms: 10000}}
agent: {{model: m}}
sandbox: {{runner: unsandboxed}}
sessions: {{dir: '{root}/sessions'}}
skills: {{project: [], global: []}}
instructions: {{global: [], names: []}}
notes: {{continue_after_limit: {{}}}}
hooks:
  - {{event: run_end, command: ['{root}/keep', '{root}/end.json']}}
",
            root = root.display()
        );
        let (outcome, stderr) = outcome(worker(&root, &config, "Write it.\n"), 0).await;
        assert_eq!((&outcome["status"], &outcome["report"]), (&json!("completed"), &json!(report)));
        assert_eq!(outcome.get("report_cut").and_then(Value::as_bool), is_cut, "{outcome}");
        assert_eq!(stderr.contains("its end is missing"), is_cut.is_some(), "{stderr}");
        let end: Value = serde_json::from_str(&std::fs::read_to_string(root.join("end.json")).unwrap()).unwrap();
        assert_eq!((end["text"].as_str(), end.get("cut_at_limit").and_then(Value::as_bool)), (Some(report), is_cut), "{end}");
    }
}

#[tokio::test]
async fn a_time_limit_during_the_rest_of_a_report_leaves_it_to_a_resume() {
    let root = run_folder();
    let step = std::sync::atomic::AtomicUsize::new(0);
    // The limit cuts the first answer, the second never comes, and the third is the rest.
    let url = serve(move |_| match step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
        0 => Response::Send(answer(&json!({"text": "Status: done\n\nOne.\nTw", "finish": "length"}), 0)),
        1 => Response::Hold(String::new()),
        _ => Response::Send(answer(&json!({"text": "Two."}), 2)),
    })
    .await;
    let config = format!(
        "endpoint: {{base_url: '{url}/v1'}}\nagent: {{model: m}}\nsessions: {{dir: '{}/sessions'}}\nlimits: {{turn_timeout_secs: 2}}\nnotes: {{continue_after_limit: {{}}}}\n",
        root.display()
    );
    let (stopped, _) = outcome(worker(&root, &config, "Write it.\n"), 124).await;
    assert_eq!((&stopped["status"], &stopped["report"], stopped.get("report_cut")), (&json!("timed_out"), &json!(""), None));
    let mut again = worker(&root, &config, "Go on.\n");
    again.args(["--resume", stopped["session_id"].as_str().unwrap()]);
    let (whole, _) = outcome(again, 0).await;
    assert_eq!((&whole["report"], whole.get("report_cut")), (&json!("Status: done\n\nOne.\nTwo."), None));
}

#[tokio::test]
async fn the_hooks_of_a_run_hear_its_start_and_its_end_and_their_failures_only_warn() {
    let root = run_folder();
    script(&root.join("keep"), "#!/bin/sh\ncat > \"$1\"\n");
    script(&root.join("rubbish"), "#!/bin/sh\ncat >/dev/null\necho 'not json'\n");
    script(&root.join("fails"), "#!/bin/sh\ncat >/dev/null\nexit 3\n");
    script(&root.join("hangs"), "#!/bin/sh\nsleep 30\n");
    script(&root.join("asks"), "#!/bin/sh\ncat >/dev/null\necho '{\"continue\": \"no\"}'\n");
    let (url, _) = model(vec![json!({"text": "all done"})]).await;
    let config = format!(
        "endpoint: {{base_url: '{url}/v1', idle_timeout_ms: 10000}}
agent: {{model: m}}
sandbox: {{runner: unsandboxed}}
sessions: {{dir: '{root}/sessions'}}
skills: {{project: [], global: []}}
instructions: {{global: [], names: []}}
hooks:
  - {{event: run_start, command: ['{root}/rubbish']}}
  - {{event: run_start, command: ['{root}/hangs'], timeout_secs: 1}}
  - {{event: run_start, command: ['{root}/keep', '{root}/start.json']}}
  - {{event: run_end, command: ['{root}/fails']}}
  - {{event: run_end, command: ['{root}/asks']}}
  - {{event: run_end, command: ['{root}/keep', '{root}/end.json']}}
",
        root = root.display()
    );
    let (outcome, stderr) = outcome(worker(&root, &config, "Say done.\n"), 0).await;
    assert_eq!(outcome["report"], "all done", "a hook of the end cannot send a message");
    let session = outcome["session_id"].as_str().unwrap();
    let read = |name: &str| serde_json::from_str::<Value>(&std::fs::read_to_string(root.join(name)).unwrap()).unwrap();
    let work = root.join("work");
    assert_eq!(read("start.json"), json!({"event": "run_start", "session_id": session, "cwd": work}));
    assert_eq!(read("end.json"), json!({"event": "run_end", "session_id": session, "cwd": work, "status": "completed", "text": "all done"}));
    for (hook, why) in [("rubbish", "not valid"), ("hangs", "did not end within 1 s"), ("fails", "status 3"), ("asks", "unknown field")] {
        assert!(stderr.lines().any(|l| l.contains(&format!("{}/{hook}", root.display())) && l.contains(why)), "{hook}: {stderr}");
    }
}

#[test]
fn a_wrong_config_exits_with_the_usage_status() {
    let root = Folder::new();
    std::fs::write(root.join("bad.yaml"), "agent: {model: m, modle: x}\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_crewhand")).args(["run", "-c"]).arg(root.join("bad.yaml")).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("modle"));
    // A worker that cannot start its turn still gives one JSON outcome.
    std::fs::write(root.join("ok.yaml"), format!("endpoint: {{base_url: 'http://127.0.0.1:1/v1'}}\nagent: {{model: m}}\nsessions: {{dir: '{}'}}\n", root.join("s").display()))
        .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
        .args(["run", "-c"])
        .arg(root.join("ok.yaml"))
        .args(["--resume", "session-none", "--output", "json", "--task"])
        .arg(root.join("ok.yaml"))
        .arg("--cwd")
        .arg(root.as_path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((outcome["status"].clone(), outcome["session_id"].clone()), (json!("failed"), Value::Null));
    assert!(outcome["error"].as_str().unwrap().contains("no session session-none"));
    let help = std::process::Command::new(env!("CARGO_BIN_EXE_crewhand")).arg("help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("crewhand run"));
}

#[tokio::test]
async fn a_model_server_that_is_gone_ends_the_turn_with_4_and_keeps_its_session() {
    let root = run_folder();
    // No server has this port once its listener is gone.
    let url = format!("http://{}", tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap());
    let config = format!(
        "endpoint: {{base_url: '{url}/v1', retry: {{max: 1, first_delay_ms: 10, max_delay_ms: 10}}}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\n",
        root = root.display()
    );
    let (outcome, _) = outcome(worker(&root, &config, "Wait.\n"), 4).await;
    assert_eq!(outcome["status"], "no_service");
    assert!(outcome["session_id"].as_str().is_some_and(|id| id.starts_with("session-")), "{outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("(after 2 tries)"), "{outcome}");
    assert_eq!((&outcome["server"]["endpoint"], &outcome["server"]["http_status"]), (&json!("default"), &Value::Null), "{outcome}");
}

#[tokio::test]
async fn a_refusal_for_reasons_of_the_account_ends_the_turn_with_5_and_names_what_the_server_said() {
    let root = run_folder();
    let requests = Arc::new(Mutex::new(0));
    let seen = requests.clone();
    let url = serve(move |_| {
        *seen.lock().unwrap() += 1;
        Response::Send(http("402 Payment Required", "application/json", "", r#"{"error":{"message":"Insufficient credits","code":402}}"#))
    })
    .await;
    let config = format!(
        "endpoint: {{name: paid, base_url: '{url}/v1', retry: {{max: 3, first_delay_ms: 10, max_delay_ms: 10}}}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\n",
        root = root.display()
    );
    let (outcome, _) = outcome(worker(&root, &config, "Work.\n"), 5).await;
    assert_eq!(outcome["status"], "refused");
    assert_eq!(outcome["server"], json!({"endpoint": "paid", "http_status": 402, "message": "Insufficient credits", "retry_after_secs": null}));
    assert!(outcome["session_id"].as_str().is_some_and(|id| id.starts_with("session-")), "{outcome}");
    assert_eq!(*requests.lock().unwrap(), 1, "a refusal gets no other try");
}

#[tokio::test]
async fn a_model_whose_calls_stay_malformed_ends_the_turn_with_3() {
    let root = run_folder();
    let calls = json!({"tool_calls": tool_calls("c", [("bash".to_string(), "{\"command\": \"ls".to_string())])});
    let broken = stream(&[json!({"choices": [{"index": 0, "delta": calls}]}), json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})]);
    let url = serve(move |_| Response::Send(broken.clone())).await;
    let config = format!("endpoint: {{base_url: '{url}/v1'}}\nagent: {{model: m}}\nsessions: {{dir: '{}/sessions'}}\n", root.display());
    let (outcome, _) = outcome(worker(&root, &config, "Work.\n"), 3).await;
    assert_eq!((&outcome["status"], &outcome["report"], &outcome["server"]), (&json!("malformed"), &json!(""), &Value::Null));
    assert!(outcome["error"].as_str().unwrap().contains("bash") && outcome["session_id"].is_string(), "{outcome}");
}

#[tokio::test]
async fn a_turn_past_its_time_limit_stops_with_124_and_keeps_its_session() {
    let root = run_folder();
    // A model server that takes the request and never answers.
    let url = serve(|_| Response::Hold(String::new())).await;
    let config =
        format!("endpoint: {{base_url: '{url}/v1'}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\nlimits: {{turn_timeout_secs: 1}}\n", root = root.display());
    let started = std::time::Instant::now();
    let (outcome, _) = outcome(worker(&root, &config, "Wait.\n"), 124).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(outcome["status"], "timed_out");
    assert!(outcome["error"].as_str().unwrap().contains("time limit of 1 s"));
    let session = outcome["session_id"].as_str().unwrap();
    assert!(root.join("sessions").join(session).join("session.v4.jsonl.zstd").is_file(), "the session stays for a resume");
}

#[tokio::test]
async fn a_stop_by_a_signal_still_gives_a_json_outcome_with_the_session() {
    let root = run_folder();
    // The first request gets a tool call, the second no answer.
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let first = std::sync::atomic::AtomicBool::new(true);
    let url = serve(move |_| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Response::Send(answer(&json!({"calls": [["todo_write", {"todos": []}]]}), 0));
        }
        // The test may have stopped waiting for the request.
        asked_tx.send(()).ok();
        Response::Hold(String::new())
    })
    .await;
    let config = format!("endpoint: {{base_url: '{url}/v1'}}\nagent: {{model: m}}\nsessions: {{dir: '{}/sessions'}}\n", root.display());
    let mut worker = worker(&root, &config, "Wait.\n");
    let child = worker.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    // Once the request is out, the session exists.
    tokio::time::timeout(Duration::from_secs(20), asked.recv()).await.unwrap();
    let sent = std::process::Command::new("kill").args(["-TERM", &child.id().unwrap().to_string()]).status().unwrap();
    assert!(sent.success(), "kill -TERM failed");
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output()).await.unwrap().unwrap();
    let (outcome, _) = read_outcome(&out, 143);
    assert_eq!(outcome["status"], "stopped");
    assert_eq!((outcome["usage"]["requests"].clone(), outcome["usage"]["input_tokens"].clone()), (json!(1), json!(100)), "the tokens so far");
    let session = outcome["session_id"].as_str().expect("the session of the stopped turn");
    assert!(root.join("sessions").join(session).is_dir());
}
