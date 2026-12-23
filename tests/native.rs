//! `crewhand run` end to end: the binary with a native config, a scripted model server, a policy hook,
//! a hook after the answer, a command tool and the JSON output.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// The one writer of a script that a test runs, shared with the tests of the crate.
#[path = "../src/testing.rs"]
mod testing;
use testing::script;

async fn read_request(socket: &mut tokio::net::TcpStream) -> Value {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = socket.read(&mut buffer).await.unwrap();
        raw.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&raw).to_string();
        if let Some((head, rest)) = text.split_once("\r\n\r\n") {
            let length: usize = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
            if rest.len() >= length {
                return serde_json::from_str(rest.get(..length).unwrap()).unwrap();
            }
        }
    }
}

/// A model server that answers each request with the next entry of `script`: tool calls or a
/// text. It keeps each body.
async fn model(listener: tokio::net::TcpListener, script: Vec<Value>, bodies: Arc<Mutex<Vec<Value>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let body = read_request(&mut socket).await;
        let step = bodies.lock().unwrap().len();
        bodies.lock().unwrap().push(body);
        let answer = script.get(step).cloned().unwrap_or(json!({"text": "out of script"}));
        let (delta, finish) = match answer.get("calls") {
            Some(calls) => {
                let calls: Vec<Value> = calls
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(i, c)| json!({"index": i, "id": format!("c{step}-{i}"), "type": "function", "function": {"name": c[0], "arguments": c[1].to_string()}}))
                    .collect();
                (json!({"tool_calls": calls}), "tool_calls")
            }
            None => (json!({"content": answer["text"]}), "stop"),
        };
        let events = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": delta}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": {"prompt_tokens": 100, "completion_tokens": 5}})
        );
        let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}");
        socket.write_all(reply.as_bytes()).await.unwrap();
        #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
        let _ = socket.shutdown().await;
    }
}

fn tool_texts(body: &Value) -> Vec<String> {
    body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap().to_string()).collect()
}

/// A config with a policy hook, a hook after the answer and a command tool, as programs in `root`.
fn config_with_hooks(url: &str, root: &std::path::Path) -> String {
    format!(
        "endpoint: {{base_url: '{url}', idle_timeout_ms: 10000}}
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
    let root = std::env::temp_dir().join(format!("crewhand-native-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    // The policy hook denies writes. The answer hook asks for one more look, once.
    script(&root.join("policy"), "#!/bin/sh\ncase $(cat) in *'\"tool\":\"write\"'*) echo '{\"decision\": \"deny\", \"reason\": \"no writes in this test\"}' ;; esac\n");
    script(
        &root.join("again"),
        &format!("#!/bin/sh\ncat >/dev/null\n[ -e '{0}/asked' ] && exit 0\ntouch '{0}/asked'\necho '{{\"continue\": \"Check once more.\"}}'\n", root.display()),
    );
    script(&root.join("ask"), "#!/bin/sh\ncat >/dev/null\necho 'Because the lead says so.'\n");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let steps = vec![
        json!({"calls": [["write", {"file_path": "x.txt", "content": "x"}], ["ask_lead", {"question": "Why?"}], ["bash", {"command": "echo hi from bash"}]]}),
        json!({"text": "first answer"}),
        json!({"text": "done"}),
    ];
    tokio::spawn(model(listener, steps, bodies.clone()));
    std::fs::write(root.join("crewhand.yaml"), config_with_hooks(&url, &root)).unwrap();
    std::fs::write(root.join("task.md"), "Test the hooks.\n").unwrap();

    let out = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
            .args(["run", "-c"])
            .arg(root.join("crewhand.yaml"))
            .arg("--cwd")
            .arg(root.join("work"))
            .arg("--task")
            .arg(root.join("task.md"))
            .args(["--output", "json"])
            .env("HOME", &root)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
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
    drop(bodies);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn the_hooks_of_a_run_hear_its_start_and_its_end_and_their_failures_only_warn() {
    let root = std::env::temp_dir().join(format!("crewhand-native-run-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    script(&root.join("keep"), "#!/bin/sh\ncat > \"$1\"\n");
    script(&root.join("rubbish"), "#!/bin/sh\ncat >/dev/null\necho 'not json'\n");
    script(&root.join("fails"), "#!/bin/sh\ncat >/dev/null\nexit 3\n");
    script(&root.join("hangs"), "#!/bin/sh\nsleep 30\n");
    script(&root.join("asks"), "#!/bin/sh\ncat >/dev/null\necho '{\"continue\": \"no\"}'\n");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(model(listener, vec![json!({"text": "all done"})], Arc::new(Mutex::new(Vec::new()))));
    let config = format!(
        "endpoint: {{base_url: '{url}', idle_timeout_ms: 10000}}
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
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), "Say done.\n").unwrap();
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
            .args(["run", "-c"])
            .arg(root.join("crewhand.yaml"))
            .arg("--cwd")
            .arg(root.join("work"))
            .arg("--task")
            .arg(root.join("task.md"))
            .args(["--output", "json"])
            .env("HOME", &root)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["report"], "all done", "a hook of the end cannot send a message");
    let session = outcome["session_id"].as_str().unwrap();
    let read = |name: &str| serde_json::from_str::<Value>(&std::fs::read_to_string(root.join(name)).unwrap()).unwrap();
    let work = root.join("work");
    assert_eq!(read("start.json"), json!({"event": "run_start", "session_id": session, "cwd": work}));
    assert_eq!(read("end.json"), json!({"event": "run_end", "session_id": session, "cwd": work, "status": "completed", "text": "all done"}));
    for (hook, why) in [("rubbish", "not valid"), ("hangs", "did not end within 1 s"), ("fails", "status 3"), ("asks", "unknown field")] {
        assert!(stderr.lines().any(|l| l.contains(&format!("{}/{hook}", root.display())) && l.contains(why)), "{hook}: {stderr}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_wrong_config_exits_with_the_usage_status() {
    let root = std::env::temp_dir().join(format!("crewhand-native-bad-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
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
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((outcome["status"].clone(), outcome["session_id"].clone()), (json!("failed"), Value::Null));
    assert!(outcome["error"].as_str().unwrap().contains("no session session-none"));
    let help = std::process::Command::new(env!("CARGO_BIN_EXE_crewhand")).arg("help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("crewhand run"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_model_server_that_is_gone_ends_the_turn_with_4_and_keeps_its_session() {
    let root = std::env::temp_dir().join(format!("crewhand-native-gone-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    let config = format!(
        "endpoint: {{base_url: '{url}', retry: {{max: 1, first_delay_ms: 10, max_delay_ms: 10}}}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\n",
        root = root.display()
    );
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), "Wait.\n").unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
        .args(["run", "-c"])
        .arg(root.join("crewhand.yaml"))
        .arg("--cwd")
        .arg(root.join("work"))
        .arg("--task")
        .arg(root.join("task.md"))
        .args(["--output", "json"])
        .env("HOME", &root)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", String::from_utf8_lossy(&out.stderr));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["status"], "no_service");
    assert!(outcome["session_id"].as_str().is_some_and(|id| id.starts_with("session-")), "{outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("(after 2 tries)"), "{outcome}");
    assert_eq!((&outcome["server"]["endpoint"], &outcome["server"]["http_status"]), (&json!("default"), &Value::Null), "{outcome}");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_refusal_for_reasons_of_the_account_ends_the_turn_with_5_and_names_what_the_server_said() {
    let root = std::env::temp_dir().join(format!("crewhand-native-refused-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(0));
    let seen = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            read_request(&mut socket).await;
            *seen.lock().unwrap() += 1;
            let body = r#"{"error":{"message":"Insufficient credits","code":402}}"#;
            let reply = format!("HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.shutdown().await;
        }
    });
    let config = format!(
        "endpoint: {{name: paid, base_url: '{url}', retry: {{max: 3, first_delay_ms: 10, max_delay_ms: 10}}}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\n",
        root = root.display()
    );
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), "Work.\n").unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
        .args(["run", "-c"])
        .arg(root.join("crewhand.yaml"))
        .arg("--cwd")
        .arg(root.join("work"))
        .arg("--task")
        .arg(root.join("task.md"))
        .args(["--output", "json"])
        .env("HOME", &root)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(5), "{}", String::from_utf8_lossy(&out.stderr));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["status"], "refused");
    assert_eq!(outcome["server"], json!({"endpoint": "paid", "http_status": 402, "message": "Insufficient credits", "retry_after_secs": null}));
    assert!(outcome["session_id"].as_str().is_some_and(|id| id.starts_with("session-")), "{outcome}");
    assert_eq!(*requests.lock().unwrap(), 1, "a refusal gets no other try");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_turn_past_its_time_limit_stops_with_124_and_keeps_its_session() {
    let root = std::env::temp_dir().join(format!("crewhand-native-limit-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    // A model server that takes the request and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let config = format!("endpoint: {{base_url: '{url}'}}\nagent: {{model: m}}\nsessions: {{dir: '{root}/sessions'}}\nlimits: {{turn_timeout_secs: 1}}\n", root = root.display());
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), "Wait.\n").unwrap();
    let started = std::time::Instant::now();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
        .args(["run", "-c"])
        .arg(root.join("crewhand.yaml"))
        .arg("--cwd")
        .arg(root.join("work"))
        .arg("--task")
        .arg(root.join("task.md"))
        .args(["--output", "json"])
        .env("HOME", &root)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(20));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["status"], "timed_out");
    assert!(outcome["error"].as_str().unwrap().contains("time limit of 1 s"));
    let session = outcome["session_id"].as_str().unwrap();
    assert!(root.join("sessions").join(session).join("session.v4.jsonl.zstd").is_file(), "the session stays for a resume");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_stop_by_a_signal_still_gives_a_json_outcome_with_the_session() {
    let root = std::env::temp_dir().join(format!("crewhand-native-stop-{}", std::process::id()));
    std::fs::create_dir_all(root.join("work")).unwrap();
    let root = root.canonicalize().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    // The first request gets a tool call, the second no answer.
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = Vec::new();
        let mut first = true;
        while let Ok((mut socket, _)) = listener.accept().await {
            read_request(&mut socket).await;
            if std::mem::take(&mut first) {
                let call = json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "todo_write", "arguments": "{\"todos\": []}"}}]}}]});
                let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 70, "completion_tokens": 5}});
                let events = format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n");
                #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}").as_bytes()).await;
                continue;
            }
            held.push(socket);
            #[expect(clippy::let_underscore_must_use, reason = "the test may have stopped waiting for the request")]
            let _ = asked_tx.send(());
        }
    });
    let config = format!("endpoint: {{base_url: '{url}'}}\nagent: {{model: m}}\nsessions: {{dir: '{}/sessions'}}\n", root.display());
    std::fs::write(root.join("crewhand.yaml"), config).unwrap();
    std::fs::write(root.join("task.md"), "Wait.\n").unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_crewhand"))
        .args(["run", "-c"])
        .arg(root.join("crewhand.yaml"))
        .arg("--cwd")
        .arg(root.join("work"))
        .arg("--task")
        .arg(root.join("task.md"))
        .args(["--output", "json"])
        .env("HOME", &root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Once the request is out, the session exists.
    tokio::time::timeout(Duration::from_secs(20), asked.recv()).await.unwrap();
    let sent = std::process::Command::new("kill").args(["-TERM", &child.id().unwrap().to_string()]).status().unwrap();
    assert!(sent.success(), "kill -TERM failed");
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output()).await.unwrap().unwrap();
    assert_eq!(out.status.code(), Some(143), "{}", String::from_utf8_lossy(&out.stderr));
    let outcome: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["status"], "stopped");
    assert_eq!((outcome["usage"]["requests"].clone(), outcome["usage"]["input_tokens"].clone()), (json!(1), json!(70)), "the tokens so far");
    let session = outcome["session_id"].as_str().expect("the session of the stopped turn");
    assert!(root.join("sessions").join(session).is_dir());
    std::fs::remove_dir_all(root).unwrap();
}
