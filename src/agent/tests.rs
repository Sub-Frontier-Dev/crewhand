//! The tests of the agent loop: requests, tool calls, compaction, helpers and notes, against a
//! scripted model server.

use super::*;
use std::sync::Mutex;

use crate::testing::{Folder, Response, serve, stream, tool_calls, tool_texts};

fn coder(choice: Choice) -> Profile {
    Profile { helper: false, choice, persona: "You are a coder.".into(), hidden: Vec::new(), skill_dirs: Vec::new() }
}

type Step = (Value, &'static str, u64);
type Decide = fn(&Value, usize) -> Step;

/// A model server whose answer `decide` gives from the body and the number of the request:
/// the delta, the finish reason and the prompt tokens.
async fn scripted_model(bodies: Arc<Mutex<Vec<Value>>>, decide: impl Fn(&Value, usize) -> Step + Send + Sync + 'static) -> String {
    serve(move |request| {
        let mut bodies = bodies.lock().unwrap();
        let (delta, finish, prompt) = decide(&request.body, bodies.len());
        bodies.push(request.body);
        // Reasoning counts four characters to the token, as plain English does.
        let reasoning = delta["reasoning_content"].as_str().map_or(0, |r| r.len() as u64 / 4);
        let usage = json!({"prompt_tokens": prompt, "completion_tokens": reasoning + 1, "completion_tokens_details": {"reasoning_tokens": reasoning}});
        Response::Send(stream(&[json!({"choices": [{"index": 0, "delta": delta}]}), json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": usage})]))
    })
    .await
}

fn calls(list: &[(&str, &str)]) -> Value {
    json!({"tool_calls": tool_calls("c", list.iter().map(|(name, args)| (name.to_string(), args.to_string())))})
}

/// An agent on a scripted model, in a new folder with a file of `big` characters.
async fn scripted_agent(decide: Decide, window: Option<u64>, big: usize) -> (Agent, Arc<Mutex<Vec<Value>>>, Folder) {
    scripted_agent_with(decide, window, big, |_| {}).await
}

async fn scripted_agent_with(
    decide: impl Fn(&Value, usize) -> Step + Send + Sync + 'static,
    window: Option<u64>,
    big: usize,
    edit: fn(&mut Config),
) -> (Agent, Arc<Mutex<Vec<Value>>>, Folder) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let url = scripted_model(bodies.clone(), decide).await;
    let root = Folder::new();
    let line = format!("{}\n", "b".repeat(99));
    std::fs::write(root.join("big.txt"), line.repeat(big / 100)).unwrap();
    std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
    let mut config = Config::default();
    config.endpoint.base_url = format!("{url}/v1");
    config.endpoint.idle_timeout_ms = 10_000;
    if let Some(window) = window {
        let compaction = Some(crate::config::Compaction { headroom_tokens: 1250, summary_max_tokens: 500, end_above_tokens: None, start_above_tokens: None });
        config.models = vec![crate::config::Model { id: "m".into(), context_window: window, max_tokens: Some(1000), compaction, ..Default::default() }];
    }
    config.helpers.roles = vec![crate::config::Role { tool: "start_researcher".into(), model: Some("m".into()), ..Default::default() }];
    edit(&mut config);
    let config_output = config.tool_output.clone();
    let extensions: Vec<Arc<dyn crate::hooks::Extension>> = vec![Arc::new(crate::hooks::FromConfig::new(&config))];
    // A test that wants commands runs them without a sandbox.
    let unsandboxed = config.sandbox.runner == crate::config::Runner::Named(crate::config::RunnerName::Unsandboxed);
    let shared = Arc::new(Shared {
        gates: crate::agent::gate::Gates::of(&config),
        config,
        extensions,
        prompts: Prompts::default(),
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        mcp: Vec::new(),
        cwd: root.clone(),
        git_root: None,
        sessions: root.join("sessions"),
        writable: false,
        runner: unsandboxed.then(Vec::new),
        started: Instant::now(),
        output: Arc::new(crate::tools::output::Store::new(&config_output, &Default::default(), Prompts::default())),
        tmp: Default::default(),
        view: Default::default(),
    });
    let session = Session::create(&shared.sessions, &root, false).unwrap();
    let mut agent = Agent::new(shared, coder(Choice { model: "m".into(), effort: None }), session, Vec::new());
    agent.open("The task.".into());
    (agent, bodies, root)
}

#[tokio::test]
async fn a_model_that_repeats_one_call_gets_notes_then_a_refusal() {
    // The model calls todo_write with the same arguments until a result says "Not run".
    let (mut agent, bodies, _root) = scripted_agent(
        |body, _| {
            let refused = body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool" && m["content"].as_str().unwrap_or("").starts_with("Not run"));
            if refused { (json!({"content": "done"}), "stop", 10) } else { (calls(&[("todo_write", r#"{"todos": []}"#)]), "tool_calls", 10) }
        },
        None,
        10,
    )
    .await;
    let report = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    assert_eq!(report.text, "done");
    let bodies = bodies.lock().unwrap();
    // Calls 1 to 8 run, call 9 is refused, and the 10th request gets the report.
    assert_eq!(bodies.len(), 10);
    let users: Vec<String> = bodies[9]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").map(|m| m["content"].as_str().unwrap().to_string()).collect();
    assert_eq!(users.iter().filter(|u| u.as_str() == Text::RepeatGentle.default_text()).count(), 1);
    assert_eq!(users.iter().filter(|u| u.starts_with("Repeated tool call detected")).count(), 2);
    // The gentle note comes right after the result of the 3rd call.
    let messages = bodies[3]["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], Text::RepeatGentle.default_text());
}

#[tokio::test]
async fn a_malformed_call_is_a_tool_error_and_the_model_calls_again() {
    let (mut agent, bodies, root) =
        scripted_agent(|_, n| if n == 0 { (calls(&[("read", r#"{"file_path": "a.t"#)]), "tool_calls", 10) } else { (json!({"content": "done"}), "stop", 10) }, None, 10).await;
    assert_eq!(agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed")).text, "done");
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(tool_texts(&bodies[1])[0].starts_with("Error: the arguments of this call are not valid JSON"));
    let sent = &bodies[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap()["tool_calls"][0];
    assert_eq!(sent["function"]["arguments"], "{}", "the broken arguments do not go back to the server");
    // A continued session, as a caller makes it after a malformed call, sends the same.
    let (_, replay) = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    let again = replay.history.iter().map(|h| h.message.json()).find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(again["tool_calls"][0]["function"]["arguments"], "{}", "{again}");
}

#[tokio::test]
async fn malformed_calls_in_a_row_end_the_turn() {
    let (mut agent, bodies, _root) = scripted_agent(|_, _| (calls(&[("bash", r#"{"command": "ls"#)]), "tool_calls", 10), None, 10).await;
    match agent.run_turn(None).await {
        Err(Stop::Malformed(text)) => assert!(text.starts_with("MALFORMED_RESPONSE: Tool call \"bash\": ") && text.contains("Received arguments:\n{\"command\": \"ls"), "{text}"),
        _ => panic!("the turn did not end at the malformed calls"),
    }
    assert_eq!(bodies.lock().unwrap().len(), (Config::default().limits.malformed_in_row + 1) as usize);
}

#[tokio::test]
async fn reads_of_one_answer_run_together_and_keep_their_order() {
    let (mut agent, bodies, _root) = scripted_agent(
        |_, n| {
            if n == 0 {
                (calls(&[("read", r#"{"file_path": "a.txt"}"#), ("glob", r#"{"pattern": "*.txt"}"#), ("read", r#"{"paths": ["a.txt", "nope.txt"]}"#)]), "tool_calls", 10)
            } else {
                (json!({"content": "done"}), "stop", 10)
            }
        },
        None,
        10,
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let texts = tool_texts(&bodies.lock().unwrap()[1]);
    // The calls go back as the model wrote them, spaces and key order included, and an empty
    // text as null.
    let answer = bodies.lock().unwrap()[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap().clone();
    assert_eq!(answer["tool_calls"][1]["function"]["arguments"], r#"{"pattern": "*.txt"}"#);
    assert!(answer["content"].is_null(), "{answer}");
    assert!(texts[0].contains("1: alpha"), "{texts:?}");
    assert!(texts[1].contains("a.txt") && texts[1].contains("big.txt"));
    assert!(texts[2].contains("1: alpha") && texts[2].contains("<error>cannot read"));
    let reads = |n: &str| Tool::parse(n).unwrap().access() == Access::Read;
    assert!(reads("mcp__web__code_search") && !reads("bash") && !reads("edit"));
}

/// The steps of a lead that fills its window with one read and then ends its turn.
fn long_read(n: usize) -> (Value, &'static str, u64) {
    if n == 0 { (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 9000) } else { (json!({"content": "done"}), "stop", 100) }
}

#[tokio::test]
async fn compaction_prunes_long_results_then_summarizes() {
    let (mut agent, bodies, root) =
        scripted_agent(|body, n| if compact::is_summary_request(body) { (json!({"content": "SUMMARY-1"}), "stop", 10) } else { long_read(n) }, Some(10_000), 20_000).await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let bodies = bodies.lock().unwrap();
    let summary = bodies.iter().find(|b| compact::is_summary_request(b)).expect("a summary request");
    let last_user = summary["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap();
    assert_eq!(last_user["content"], Text::CompactionRequest.default_text());
    let after = bodies.last().unwrap();
    assert!(tool_texts(after)[0].contains(compact::PRUNE_MARKER), "the long result was pruned first, and it stays in the kept part");
    assert!(summary["messages"].to_string().contains("The task."), "the summary covers the task");
    assert_eq!(agent.usage.requests, bodies.len() as u64, "the summary request counts too");
    let first = &after["messages"][1]["content"];
    assert!(
        first.as_str().unwrap().starts_with(Text::CompactionPreamble.default_text()) && first.as_str().unwrap().contains("<compacted-summary>\nSUMMARY-1\n</compacted-summary>"),
        "{first}"
    );
    let (_, replay) = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    assert!(replay.history[0].message.json()["content"].as_str().unwrap().starts_with(Text::CompactionPreamble.default_text()));
}

#[tokio::test]
async fn a_compaction_whose_summary_fails_still_has_its_end_in_the_session() {
    // The server stops the summary, sends none, or stops the second request, which follows a call of a tool.
    let servers: [Decide; 3] = [
        |body, n| if compact::is_summary_request(body) { (json!({"content": "SUMM"}), "content_filter", 10) } else { long_read(n) },
        |body, n| if compact::is_summary_request(body) { (json!({}), "", 10) } else { long_read(n) },
        |body, n| match (compact::is_summary_request(body), body["tool_choice"] == "none") {
            (true, false) => (calls(&[("read", r#"{"file_path": "a.txt"}"#)]), "tool_calls", 10),
            (true, true) => (json!({"content": "SUMM"}), "content_filter", 10),
            (false, _) => long_read(n),
        },
    ];
    for (case, decide) in servers.into_iter().enumerate() {
        let (mut agent, bodies, root) = scripted_agent_with(decide, Some(10_000), 20_000, |c| c.endpoint.retry.max = 0).await;
        assert!(matches!(agent.run_turn(None).await, Err(Stop::Failed(_))), "case {case}: the turn fails with the summary");
        assert_eq!(bodies.lock().unwrap().iter().filter(|b| compact::is_summary_request(b)).count(), if case == 2 { 2 } else { 1 }, "case {case}");
        let file = root.join("sessions").join(&agent.session.id).join(crate::session::FILE);
        let records: Vec<Value> = crate::session::read_text(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let of = |kind: &str| records.iter().filter(|r| r["type"] == kind).map(|r| r["data"].clone()).collect::<Vec<_>>();
        let (starts, ends) = (of("compaction/start"), of("compaction/end"));
        assert_eq!((starts.len(), ends.len()), (1, 1), "case {case}");
        assert_eq!((&ends[0]["compactionId"], &ends[0]["failed"]), (&starts[0]["compactionId"], &json!(true)), "case {case}");
    }
}

fn hook(event: crate::config::HookEvent, script: &str, timeout_secs: u64) -> crate::config::HookSpec {
    crate::config::HookSpec { event, command: vec!["sh".into(), "-c".into(), script.into()], tools: vec![], timeout_secs, helpers: true }
}

#[tokio::test]
async fn the_compaction_hooks_add_instructions_for_the_summary_and_a_message_after_it() {
    use crate::config::HookEvent::{AfterCompact, BeforeCompact};
    let (mut agent, bodies, root) = scripted_agent_with(
        |body, n| if compact::is_summary_request(body) { (json!({"content": "SUMMARY-1"}), "stop", 10) } else { long_read(n) },
        Some(10_000),
        20_000,
        |c| {
            // The hooks that fail, hang or print rubbish add nothing, and the compaction goes on.
            c.hooks = vec![
                hook(BeforeCompact, "echo nope", 5),
                hook(BeforeCompact, "cat > before.json; echo '{\"instructions\": \"Keep each file path.\"}'", 5),
                hook(BeforeCompact, "sleep 30", 1),
                hook(AfterCompact, "cat > after.json; echo '{\"message\": \"Your task: the task.\"}'", 5),
                hook(AfterCompact, "exit 2", 5),
                hook(AfterCompact, "echo '{\"continue\": \"x\"}'", 5),
            ];
        },
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let bodies = bodies.lock().unwrap();
    let summary = bodies.iter().find(|b| compact::is_summary_request(b)).expect("a summary request");
    let request = summary["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
    assert_eq!(request, format!("{}\n\nKeep each file path.", Text::CompactionRequest.default_text()));
    let after = bodies.last().unwrap()["messages"].as_array().unwrap().clone();
    assert!(after[1]["content"].as_str().unwrap().contains("<compacted-summary>\nSUMMARY-1\n</compacted-summary>"));
    let users: Vec<&str> = after.iter().filter(|m| m["role"] == "user").filter_map(|m| m["content"].as_str()).collect();
    assert_eq!(users.last(), Some(&"Your task: the task."), "the message comes after the summary and the facts: {users:?}");
    let facts = users.iter().position(|u| u.contains(Text::SessionFactsLeadAgain.default_text().trim())).expect("the facts again");
    assert!(facts < users.len() - 1);
    let seen = |name: &str| serde_json::from_str::<Value>(&std::fs::read_to_string(root.join(name)).unwrap()).unwrap();
    let session = agent.session.id.clone();
    assert_eq!(seen("before.json"), json!({"event": "before_compact", "session_id": session, "cwd": *root}));
    assert_eq!(seen("after.json"), json!({"event": "after_compact", "session_id": session, "cwd": *root, "summary": "SUMMARY-1"}));
}

#[tokio::test]
async fn a_call_that_a_hook_corrects_runs_and_is_recorded_as_it_ran() {
    use crate::config::HookEvent::{AfterTool, BeforeTool};
    let (mut agent, bodies, root) = scripted_agent_with(
        |_, n| match n {
            0 => (calls(&[("read", r#"{"file_path": "missing.txt"}"#), ("grep", r#"{"pattern": "alpha"}"#), ("glob", r#"{"pattern": "*.txt"}"#)]), "tool_calls", 10),
            _ => (json!({"content": "done"}), "stop", 10),
        },
        None,
        10,
        |c| {
            let only = |mut spec: crate::config::HookSpec, tool: &str| {
                spec.tools = vec![tool.into()];
                spec
            };
            c.hooks = vec![
                only(hook(BeforeTool, "cat > /dev/null; echo '{\"decision\": \"allow\", \"arguments\": {\"file_path\": \"a.txt\"}}'", 5), "read"),
                only(hook(BeforeTool, "cat > /dev/null; echo '{\"decision\": \"allow\", \"arguments\": {\"pattern\": 5}}'", 5), "grep"),
                only(hook(BeforeTool, "cat > /dev/null; echo '{\"decision\": \"allow\", \"arguments\": {\"pattern\": \"*.txt\"}}'", 5), "glob"),
                only(hook(AfterTool, "cat >> after.jsonl; echo >> after.jsonl", 5), "read"),
            ];
        },
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let results = tool_texts(&bodies.lock().unwrap()[1]);
    assert!(results[0].contains("alpha"), "the read ran with the corrected path: {}", results[0]);
    assert!(results[1].starts_with("Error: a hook changed this call into one that is not valid"), "{}", results[1]);
    assert!(results[2].contains("a.txt"), "{}", results[2]);
    let after: Value = serde_json::from_str(std::fs::read_to_string(root.join("after.jsonl")).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(after["arguments"], json!({"file_path": "a.txt"}), "the hooks after the call see what ran");
    let file = root.join("sessions").join(&agent.session.id).join("session.v4.jsonl.zstd");
    let records: Vec<Value> = crate::session::read_text(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ran: Vec<Value> = records.iter().filter(|r| r["type"] == "tool/result").map(|r| r["data"]["arguments"].clone()).collect();
    assert_eq!(ran, [json!({"file_path": "a.txt"}), Value::Null, Value::Null], "only a call that ran otherwise records its arguments");
    let call = records.iter().find(|r| r["type"] == "tool/call").unwrap();
    assert_eq!(call["data"]["arguments"], r#"{"file_path": "missing.txt"}"#, "the call stays as the model wrote it");
}

#[tokio::test]
async fn a_wrong_argument_name_with_one_reading_runs_and_the_guard_sees_the_right_name() {
    let (mut agent, bodies, root) = scripted_agent_with(
        |_, n| match n {
            0 => (calls(&[("read", r#"{"path": "a.txt"}"#), ("read", r#"{"path": "a.txt", "file_path": "a.txt"}"#)]), "tool_calls", 10),
            _ => (json!({"content": "done"}), "stop", 10),
        },
        None,
        10,
        |c| c.hooks = vec![hook(crate::config::HookEvent::BeforeTool, "cat >> guard.jsonl; echo >> guard.jsonl", 5)],
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let results = tool_texts(&bodies.lock().unwrap()[1]);
    assert!(results[0].contains("alpha"), "{}", results[0]);
    assert!(results[1].starts_with("Error: invalid arguments") && results[1].contains("path"), "a second reading stays an error: {}", results[1]);
    let guard: Vec<Value> = std::fs::read_to_string(root.join("guard.jsonl")).unwrap().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(guard.len(), 1, "the refused call reaches no hook");
    assert_eq!(guard[0]["arguments"], json!({"file_path": "a.txt"}));
    let file = root.join("sessions").join(&agent.session.id).join("session.v4.jsonl.zstd");
    let records: Vec<Value> = crate::session::read_text(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ran: Vec<Value> = records.iter().filter(|r| r["type"] == "tool/result").map(|r| r["data"]["arguments"].clone()).collect();
    assert_eq!(ran, [json!({"file_path": "a.txt"}), Value::Null]);
}

#[tokio::test]
async fn a_long_history_is_compacted_at_the_end_of_a_turn_for_the_next_one() {
    for (end_above, summarized) in [(5_000, true), (50_000, false)] {
        let (mut agent, bodies, root) = scripted_agent(
            |body, n| {
                if compact::is_summary_request(body) {
                    return (json!({"content": "SUMMARY-END"}), "stop", 10);
                }
                match n {
                    0..=2 => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 6000),
                    _ => (json!({"content": "done"}), "stop", 7000),
                }
            },
            Some(200_000),
            6000,
        )
        .await;
        let entry = &mut Arc::get_mut(&mut agent.shared).unwrap().config.models[0];
        entry.compaction = Some(crate::config::Compaction { headroom_tokens: 1250, summary_max_tokens: 500, end_above_tokens: Some(end_above), start_above_tokens: None });
        assert_eq!(agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed")).text, "done", "the report stays the answer");
        let bodies = bodies.lock().unwrap();
        let summary = bodies.iter().position(compact::is_summary_request);
        assert_eq!(summary.is_some(), summarized, "end_above_tokens {end_above}");
        if summarized {
            assert_eq!(summary, Some(bodies.len() - 1), "the summary comes after the answer, while the cache is warm");
            let (_, replay) = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
            assert!(replay.history[0].message.json()["content"].as_str().unwrap().contains("SUMMARY-END"), "the next turn starts from the summary");
        }
    }
}

#[tokio::test]
async fn a_long_history_is_compacted_at_the_start_of_the_next_turn_before_its_message() {
    for (start_above, goes_on, summarized) in [(Some(5_000), true, true), (Some(50_000), true, false), (None, true, false), (Some(5_000), false, false)] {
        let (mut agent, bodies, _root) = scripted_agent(
            |body, n| {
                if compact::is_summary_request(body) {
                    return (json!({"content": "SUMMARY-START"}), "stop", 10);
                }
                match n {
                    0..=2 => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 6000),
                    _ => (json!({"content": "done"}), "stop", 7000),
                }
            },
            Some(200_000),
            6000,
        )
        .await;
        let entry = &mut Arc::get_mut(&mut agent.shared).unwrap().config.models[0];
        entry.compaction.as_mut().unwrap().start_above_tokens = start_above;
        agent.run_turn(None).await.unwrap_or_else(|_| panic!("the first turn failed"));
        let first_turn = bodies.lock().unwrap().len();
        assert!(!bodies.lock().unwrap().iter().any(compact::is_summary_request), "{start_above:?}: the first turn has no history to compact at its start");
        // A helper gets its next message in the same run, so its turn says nothing.
        if goes_on {
            agent.goes_on();
        }
        agent.run_turn(Some("the next job".into())).await.unwrap_or_else(|_| panic!("the second turn failed"));
        let bodies = bodies.lock().unwrap();
        let summary = bodies.iter().position(compact::is_summary_request);
        assert_eq!(summary, summarized.then_some(first_turn), "{start_above:?} {goes_on}: the summary is the first request of the second turn");
        let last = bodies.last().unwrap()["messages"].to_string();
        assert!(last.contains("the next job"), "{start_above:?}: the new message reaches the model");
        if summarized {
            assert!(!bodies[first_turn]["messages"].to_string().contains("the next job"), "the summary is made before the new message");
            let (at, job) = (last.find("SUMMARY-START").expect("the turn starts from the summary"), last.find("the next job").unwrap());
            assert!(at < job, "the new message follows the summary");
        }
    }
}

#[tokio::test]
async fn a_session_that_goes_on_counts_its_last_answer_for_the_compaction_at_the_start() {
    // The last request had 7000 tokens, and its answer of 12000 characters adds 3000. Only the two
    // together pass the limit of 8000.
    let (mut agent, bodies, root) = scripted_agent(
        |body, n| match (compact::is_summary_request(body), n) {
            (true, _) => (json!({"content": "SUMMARY-START"}), "stop", 10),
            (false, 0) => (calls(&[("read", r#"{"file_path": "a.txt"}"#)]), "tool_calls", 100),
            (false, 1) => (json!({"content": "r".repeat(12_000)}), "stop", 7000),
            _ => (json!({"content": "done"}), "stop", 100),
        },
        Some(200_000),
        100,
    )
    .await;
    let entry = &mut Arc::get_mut(&mut agent.shared).unwrap().config.models[0];
    entry.compaction.as_mut().unwrap().start_above_tokens = Some(8000);
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the first turn failed"));
    let sessions = root.join("sessions");
    let opened = Session::open(&sessions, &agent.session.id).unwrap();
    let begin = crate::worker::Begin::Resume(Box::new(opened), "the next job".into());
    let (mut resumed, input) = crate::worker::agent_for(&agent.shared, begin, &sessions, &root).unwrap();
    resumed.choice = agent.choice.clone();
    assert_eq!(resumed.run_turn(input).await.unwrap_or_else(|_| panic!("the second turn failed")).text, "done");
    let bodies = bodies.lock().unwrap();
    assert!(compact::is_summary_request(&bodies[2]), "the session that goes on measures its history as the running agent does");
    assert!(bodies[3]["messages"].to_string().contains("the next job"));
}

/// The scripted model fills its context with reads of one file, so each read must give the text.
fn efforts_and_each_read_whole(config: &mut Config) {
    efforts(config);
    config.tool_output.note_repeated_reads = false;
}

fn efforts(config: &mut Config) {
    let table = [("low", "low"), ("high", "think-hard")].map(|(k, v)| (k.to_string(), Some(v.to_string())));
    config.models[0].efforts = Some(table.into_iter().collect());
}

/// The bodies of the summary requests, and the last request of the agent before the first one.
fn summary_and_before(bodies: &[Value]) -> (Vec<&Value>, &Value) {
    let first = bodies.iter().position(compact::is_summary_request).expect("a summary request");
    let summaries = bodies.iter().filter(|b| compact::is_summary_request(b)).collect();
    (summaries, &bodies[first - 1])
}

#[tokio::test]
async fn the_summary_request_repeats_the_request_of_the_agent() {
    // Within a turn at the threshold of the window, after two long results that pruning alone
    // does not bring below it. The older one goes into the summary.
    let within: Decide = |body, n| match (compact::is_summary_request(body), n) {
        (true, _) => (json!({"content": "SUMMARY"}), "stop", 10),
        (false, 0) => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 100),
        (false, 1) => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 10_500),
        _ => (json!({"content": "done"}), "stop", 100),
    };
    // At the end of a turn, after three long results.
    let at_end: Decide = |body, n| match (compact::is_summary_request(body), n) {
        (true, _) => (json!({"content": "SUMMARY"}), "stop", 10),
        (false, 0..=2) => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 6000),
        _ => (json!({"content": "done"}), "stop", 30_000),
    };
    for (decide, window, end_above) in [(within, 10_000, None), (at_end, 200_000, Some(5_000))] {
        let (mut agent, bodies, _root) = scripted_agent_with(decide, Some(window), 20_000, efforts_and_each_read_whole).await;
        agent.choice.effort = Some("high".into());
        let entry = &mut Arc::get_mut(&mut agent.shared).unwrap().config.models[0];
        entry.compaction.as_mut().unwrap().end_above_tokens = end_above;
        agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
        let bodies = bodies.lock().unwrap();
        let (summaries, before) = summary_and_before(&bodies);
        let summary = summaries[0];
        let case = format!("end_above {end_above:?}");
        assert!(!before["tools"].as_array().unwrap().is_empty() && summary["tools"] == before["tools"], "{case}: the same tools");
        assert_eq!(summary["reasoning_effort"], "think-hard", "{case}: the effort of the agent");
        assert!(summary.get("tool_choice").is_none(), "{case}: no tool_choice, which drops the tools on some servers");
        let (asked, sent) = (summary["messages"].as_array().unwrap(), before["messages"].as_array().unwrap());
        let common = (asked.len() - 1).min(sent.len());
        assert_eq!(asked[..common], sent[..common], "{case}: the same start of the history");
        let text = summary["messages"].to_string();
        assert!(text.contains(&"b".repeat(99)) && !text.contains(compact::PRUNE_MARKER), "{case}: long results go whole into the summary");
    }
}

#[tokio::test]
async fn a_summary_that_calls_a_tool_is_asked_again_without_tools() {
    let (mut agent, bodies, _root) = scripted_agent(
        |body, n| match (compact::is_summary_request(body), body["tool_choice"] == "none", n) {
            (true, true, _) => (json!({"content": "SUMMARY-2"}), "stop", 10),
            (true, false, _) => (calls(&[("read", r#"{"file_path": "a.txt"}"#)]), "tool_calls", 10),
            (false, _, 0) => (calls(&[("read", r#"{"file_path": "big.txt"}"#)]), "tool_calls", 9000),
            _ => (json!({"content": "done"}), "stop", 100),
        },
        Some(10_000),
        20_000,
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let bodies = bodies.lock().unwrap();
    let (summaries, _) = summary_and_before(&bodies);
    assert_eq!(summaries.len(), 2, "one more request after the tool call");
    assert!(summaries[0].get("tool_choice").is_none() && summaries[1]["tool_choice"] == "none");
    assert!(bodies.last().unwrap()["messages"].to_string().contains("SUMMARY-2"), "the second answer is the summary");
    assert_eq!(agent.usage.requests, bodies.len() as u64, "both summary requests count");
}

#[tokio::test]
async fn a_notice_names_the_folders_of_the_worker_as_its_commands_see_them() {
    let (mut agent, _bodies, root) = scripted_agent(|_, _| (json!({"content": "done"}), "stop", 10), None, 10).await;
    let own = root.join("own-tmp");
    Arc::get_mut(&mut agent.shared).unwrap().tmp = crate::tools::tmp::TmpView { own: Some(own.clone()), ..Default::default() };
    // A background job that ends, a helper that ends, and a helper that names its folder.
    for (sent, shown) in [
        (format!("background job bash-1 finished. [the whole output is kept in {}/crewhand-out/out-0003.txt]", own.display()), "kept in /tmp/crewhand-out/out-0003.txt]"),
        (format!("Helper res-a finished: see {}/notes.md", own.display()), "see /tmp/notes.md"),
        (format!("Helper res-b finished: wrote {}/a and {}/b", own.display(), own.display()), "wrote /tmp/a and /tmp/b"),
    ] {
        agent.notices_tx.send(sent).unwrap();
        agent.deliver();
        let text = agent.history.last().unwrap().message.json()["content"].as_str().unwrap().to_string();
        assert!(text.ends_with(shown) && !text.contains(&own.display().to_string()), "{text}");
    }
}

#[tokio::test]
async fn a_helper_works_in_its_folder_and_comes_back_with_a_continued_session() {
    let (mut agent, _bodies, root) = scripted_agent(|_, _| (json!({"content": "done"}), "stop", 10), None, 10).await;
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let started = agent.start_helper("start_researcher", &json!({"description": "find", "prompt": "Find it.", "name": "res-a", "cwd": "sub"})).unwrap();
    assert_eq!(started, "started helper res-a");
    assert_eq!(agent.helpers[0].name, "res-a");
    let sessions_before = std::fs::read_dir(root.join("sessions")).unwrap().count();
    assert!(agent.start_helper("start_researcher", &json!({"description": "x", "prompt": "y", "cwd": "/etc"})).is_err(), "a folder outside the work folder");
    assert!(agent.start_helper("start_researcher", &json!({"description": "x", "prompt": "y", "name": "Bad Name"})).is_err(), "a name against the schema");
    assert_eq!(std::fs::read_dir(root.join("sessions")).unwrap().count(), sessions_before, "a refused start leaves no session");
    let notice = tokio::time::timeout(Duration::from_secs(10), agent.notices.recv()).await.unwrap().unwrap();
    assert!(notice.contains("Helper res-a finished") && notice.contains("done"), "{notice}");
    let (session, replay) = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    assert_eq!(replay.helpers.len(), 1);
    let mut again = Agent::new(agent.shared.clone(), coder(agent.choice.clone()), session, replay.history);
    again.restore_helpers(&replay.helpers);
    assert_eq!(again.helpers.len(), 1);
    assert!(!again.helpers[0].running.load(Ordering::SeqCst), "a restored helper waits for a message");
}

/// Whether a request body comes from the helper that the lead starts with "Find it.".
fn is_helper(body: &Value) -> bool {
    body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "user").is_some_and(|m| m["content"].to_string().contains("Find it."))
}

#[tokio::test]
async fn on_a_server_of_one_request_at_once_the_lead_waits_for_the_whole_turn_of_its_helper() {
    let (mut agent, bodies, _root) = scripted_agent_with(
        |body, _| {
            let helper = is_helper(body);
            let after_tool = body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool");
            match (helper, after_tool) {
                (false, false) => (calls(&[("start_researcher", r#"{"description": "find", "prompt": "Find it.", "name": "res-a"}"#)]), "tool_calls", 10),
                (true, false) => (calls(&[("bash", r#"{"command": "sleep 0.5"}"#)]), "tool_calls", 10),
                (true, true) => (json!({"content": "FOUND-IT"}), "stop", 10),
                (false, true) => (json!({"content": "done"}), "stop", 10),
            }
        },
        None,
        10,
        |c| c.endpoint.parallel = Some(1),
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let order: Vec<bool> = bodies.lock().unwrap().iter().map(is_helper).collect();
    assert_eq!(order, [false, true, true, false], "the lead, the two steps of its helper, then the lead");
    assert!(bodies.lock().unwrap()[3].to_string().contains("FOUND-IT"), "the lead gets the report of its helper in the step that waited");
}

#[tokio::test]
async fn the_agents_of_each_endpoint_take_turns_among_themselves() {
    /// The helpers `res-a` and `res-b` run on an endpoint of their own.
    fn with_second(c: &mut Config, main: Option<usize>, second: Option<usize>) {
        c.sandbox.runner = crate::config::Runner::Named(crate::config::RunnerName::Unsandboxed);
        c.endpoint.parallel = main;
        c.endpoints = vec![crate::config::Endpoint { name: "second".into(), parallel: second, ..c.endpoint.clone() }];
        c.models = vec![crate::config::Model { id: "h".into(), endpoint: "second".into(), ..Default::default() }];
        c.helpers.roles[0].model = Some("h".into());
    }
    let decide: Decide = |body, _| {
        let after_tool = body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool");
        match (is_helper(body), after_tool) {
            (false, false) => (
                calls(&[("start_researcher", r#"{"prompt": "Find it. A", "description": "a"}"#), ("start_researcher", r#"{"prompt": "Find it. B", "description": "b"}"#)]),
                "tool_calls",
                10,
            ),
            (true, false) => (calls(&[("bash", r#"{"command": "sleep 0.3"}"#)]), "tool_calls", 10),
            (true, true) => (json!({"content": "FOUND-IT"}), "stop", 10),
            (false, true) => (json!({"content": "done"}), "stop", 10),
        }
    };
    type Edit = fn(&mut Config);
    let cases: [(Edit, &str); 2] = [
        // No limit for the helpers, and a limit of one for the lead alone.
        (|c| with_second(c, Some(1), None), "together"),
        (|c| with_second(c, None, Some(1)), "in turn"),
    ];
    for (edit, helpers) in cases {
        let (mut agent, bodies, _root) = scripted_agent_with(decide, None, 10, edit).await;
        let turn = tokio::time::timeout(Duration::from_secs(60), agent.run_turn(None)).await;
        turn.expect("no agent waits for good").unwrap_or_else(|_| panic!("the turn failed"));
        let bodies = bodies.lock().unwrap();
        let second_of_lead = bodies.iter().filter(|b| !is_helper(b)).nth(1).unwrap().to_string();
        assert!(!second_of_lead.contains("FOUND-IT"), "the lead waits for no helper of another endpoint: {helpers}");
        let order: String = bodies.iter().filter(|b| is_helper(b)).map(|b| if b.to_string().contains("Find it. A") { 'a' } else { 'b' }).collect();
        assert_eq!(order.len(), 4, "{order}");
        assert_eq!(order == "aabb", helpers == "in turn", "{helpers}: {order}");
    }
}

#[tokio::test]
async fn the_answer_hooks_judge_only_the_answer_that_ends_the_turn() {
    let (mut agent, _bodies, root) = scripted_agent_with(
        |body, _| {
            let text = body.to_string();
            match (is_helper(body), body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool")) {
                (false, false) => (calls(&[("start_researcher", r#"{"description": "find", "prompt": "Find it.", "name": "res-a"}"#)]), "tool_calls", 10),
                // The lead answers while its helper still works: this answer does not end the turn.
                (false, true) if !text.contains("FOUND-IT") => (json!({"content": "WAITING"}), "stop", 10),
                (false, true) => (json!({"content": "DONE"}), "stop", 10),
                (true, false) => (calls(&[("bash", r#"{"command": "sleep 1"}"#)]), "tool_calls", 10),
                (true, true) => (json!({"content": "FOUND-IT"}), "stop", 10),
            }
        },
        None,
        10,
        |c| {
            c.endpoint.parallel = Some(2);
            c.sandbox.runner = crate::config::Runner::Named(crate::config::RunnerName::Unsandboxed);
            // The hook keeps each answer that it sees, in the work folder, and accepts it.
            let keep = "cat >> seen.jsonl; echo >> seen.jsonl".to_string();
            c.hooks.push(crate::config::HookSpec {
                event: crate::config::HookEvent::AfterAnswer,
                command: vec!["sh".into(), "-c".into(), keep],
                tools: vec![],
                timeout_secs: 10,
                helpers: false,
            });
        },
    )
    .await;
    let answer = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    assert_eq!((answer.text.as_str(), answer.cut), ("DONE", false));
    let seen = std::fs::read_to_string(root.join("seen.jsonl")).unwrap_or_default();
    let texts: Vec<String> = seen.lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str::<Value>(l).unwrap()["text"].as_str().unwrap().to_string()).collect();
    assert_eq!(texts, ["DONE"], "the hook judged an answer while the helper still worked");
}

#[tokio::test]
async fn the_reasoning_of_an_answer_goes_back_with_it() {
    let (mut agent, bodies, root) = scripted_agent(
        |_, n| {
            if n == 0 {
                let mut delta = calls(&[("read", r#"{"file_path": "a.txt"}"#)]);
                delta["reasoning_content"] = json!("PLAN-1");
                (delta, "tool_calls", 10)
            } else {
                (json!({"content": "done"}), "stop", 10)
            }
        },
        None,
        10,
    )
    .await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let bodies = bodies.lock().unwrap();
    let answer = bodies[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap().clone();
    assert_eq!(answer["reasoning_content"], "PLAN-1", "{answer}");
    assert!(bodies[1].get("max_tokens").is_none() && bodies[1]["store"] == false);
    let (_, replay) = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    let again = replay.history.iter().map(|h| h.message.json()).find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(again["reasoning_content"], "PLAN-1", "a continued session keeps it");
}

#[tokio::test]
async fn a_hook_before_a_tool_judges_the_path_that_the_tool_opens() {
    use crate::config::HookEvent::BeforeTool;
    let (mut agent, _bodies, root) =
        scripted_agent_with(|_, _| (json!({"content": "done"}), "stop", 10), None, 10, |c| c.hooks = vec![hook(BeforeTool, "cat > seen.json; echo '{\"decision\": \"deny\"}'", 5)])
            .await;
    let own = root.join("own-tmp");
    std::fs::create_dir(&own).unwrap();
    Arc::get_mut(&mut agent.shared).unwrap().tmp = crate::tools::tmp::TmpView { own: Some(own.clone()), sandboxed: true, ..Default::default() };
    let args = json!({"file_path": "/tmp/x.txt", "content": "x", "old_string": "x", "new_string": "y"});
    for name in ["read", "write", "edit"] {
        let tool = Tool::parse(name).unwrap();
        let refused = if tool.access() == Access::Read { agent.run_reading(&tool, &args).await } else { agent.run_changing(&tool, &args).await };
        assert!(refused.is_error && !refused.ran, "{name}: {refused:?}");
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(root.join("seen.json")).unwrap()).unwrap();
        assert_eq!((&seen["tool"], &seen["arguments"]["file_path"]), (&json!(name), &json!(own.join("x.txt"))));
        std::fs::remove_file(root.join("seen.json")).unwrap();
    }
}

#[tokio::test]
async fn a_command_without_a_sandbox_did_not_run() {
    let (mut agent, _bodies, _root) = scripted_agent(|_, _| (json!({"content": "done"}), "stop", 10), None, 10).await;
    let refused = agent.run_changing(&Tool::parse("bash").unwrap(), &json!({"command": "ls"})).await;
    assert!(!refused.ran && refused.is_error && refused.text.contains("no sandbox"), "{refused:?}");
    let ran = agent.run_changing(&Tool::parse("todo_write").unwrap(), &json!({"todos": []})).await;
    assert!(ran.ran && !ran.is_error, "{ran:?}");
    let failed = agent.run_changing(&Tool::parse("edit").unwrap(), &json!({"file_path": "a.txt", "old_string": "none", "new_string": "x"})).await;
    assert!(failed.ran && failed.is_error, "a tool that ran and failed: {failed:?}");
}

#[tokio::test]
async fn file_tools_of_one_answer_overlap_and_leave_the_runtime_free() {
    // Two tools and a timer of the runtime: each tool goes on only when all three arrived.
    let arrived = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tool = |arrived: Arc<std::sync::atomic::AtomicUsize>| {
        move |_: Value| {
            arrived.fetch_add(1, Ordering::SeqCst);
            for _ in 0..1000 {
                if arrived.load(Ordering::SeqCst) == 3 {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(anyhow::anyhow!("the other tool or the timer waited for this tool"))
        }
    };
    let timer = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        arrived.fetch_add(1, Ordering::SeqCst);
    };
    let none = json!({});
    let (a, b, ()) = tokio::join!(super::dispatch::blocking(tool(arrived.clone()), &none), super::dispatch::blocking(tool(arrived.clone()), &none), timer);
    a.unwrap();
    b.unwrap();
}

/// Six steps with 4000 characters of reasoning each, then the end. The prompt tokens are the bytes
/// of the body without reasoning by four, so the server counts no reasoning that goes back.
fn thinking_steps(body: &Value, n: usize) -> (Value, &'static str, u64) {
    let mut plain = body.clone();
    for message in plain["messages"].as_array_mut().unwrap() {
        message.as_object_mut().unwrap().remove("reasoning_content");
    }
    let prompt = plain.to_string().len() as u64 / 4;
    if n < 6 {
        let mut delta = calls(&[("read", r#"{"file_path": "a.txt"}"#)]);
        delta["reasoning_content"] = json!(format!("{n} ").repeat(2000));
        (delta, "tool_calls", prompt)
    } else {
        (json!({"content": "done"}), "stop", prompt)
    }
}

/// The same server, but it counts the reasoning that goes back.
fn thinking_steps_counted(body: &Value, n: usize) -> (Value, &'static str, u64) {
    let (delta, finish, prompt) = thinking_steps(body, n);
    let reasoning: u64 = body["messages"].as_array().unwrap().iter().filter_map(|m| m["reasoning_content"].as_str()).map(|r| r.len() as u64 / 4).sum();
    (delta, finish, prompt + reasoning)
}

fn replay_checks(agent: &Agent, root: &std::path::Path) -> Vec<Value> {
    let file = root.join("sessions").join(&agent.session.id).join("session.v4.jsonl.zstd");
    let records: Vec<Value> = crate::session::read_text(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    records.iter().filter(|r| r["type"] == "assistant/message").filter_map(|r| r["data"].get("reasoningReplay").cloned()).collect()
}

#[tokio::test]
async fn a_server_that_drops_the_reasoning_turns_the_session_to_not_counted_after_three_steps() {
    let (mut agent, _, root) = scripted_agent(thinking_steps, None, 10).await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let checks = replay_checks(&agent, &root);
    let seen: Vec<(u64, &str, &str, bool)> =
        checks.iter().map(|c| (c["step"].as_u64().unwrap(), c["verdict"].as_str().unwrap(), c["session"].as_str().unwrap(), c.get("turned").is_some())).collect();
    assert_eq!(
        seen,
        [
            (1, "not-counted", "cannot-tell", false),
            (2, "not-counted", "cannot-tell", false),
            (3, "not-counted", "not-counted", true),
            (4, "not-counted", "not-counted", false),
            (5, "not-counted", "not-counted", false),
            (6, "not-counted", "not-counted", false),
        ]
    );
    let summary = agent.reasoning_replay().unwrap();
    assert_eq!((summary.verdict, summary.counted_steps, summary.not_counted_steps, summary.turns_to_not_counted), (crate::session::record::ReplayVerdict::NotCounted, 0, 6, 1));
}

#[tokio::test]
async fn a_server_that_counts_the_reasoning_turns_the_session_to_counted() {
    let (mut agent, _, root) = scripted_agent(thinking_steps_counted, None, 10).await;
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let checks = replay_checks(&agent, &root);
    assert_eq!(checks.len(), 6);
    assert!(checks.iter().all(|c| c["verdict"] == "counted" && c["countedTokens"].as_i64().unwrap().abs_diff(1000) < 100), "{checks:?}");
    let summary = agent.reasoning_replay().unwrap();
    assert_eq!((summary.verdict, summary.counted_steps, summary.turns_to_not_counted), (crate::session::record::ReplayVerdict::Counted, 6, 0));
}

fn affinity(config: &mut Config) {
    config.endpoint.session_header = Some(crate::config::OneOrMany::Several(vec!["x-session-affinity".into(), "x-session-id".into()]));
    config.endpoint.session_body_fields = vec!["prompt_cache_key".into()];
}

fn affinity_of_the_root(config: &mut Config) {
    affinity(config);
    config.endpoint.session_scope = crate::config::SessionScope::Root;
}

/// The session ids of the lead and of its helper, and the cache keys of their requests.
async fn session_ids_sent(edit: fn(&mut Config)) -> (String, String, Vec<(bool, Value)>, Agent, Folder) {
    let (mut agent, bodies, root) = scripted_agent_with(|_, _| (json!({"content": "done"}), "stop", 10), None, 10, edit).await;
    agent.start_helper("start_researcher", &json!({"description": "find", "prompt": "Find it.", "name": "res-a"})).unwrap();
    tokio::time::timeout(Duration::from_secs(10), agent.notices.recv()).await.unwrap().unwrap();
    agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let names = std::fs::read_dir(root.join("sessions")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
    let helper = names.filter(|name| *name != agent.session.id).collect::<Vec<_>>().pop().unwrap();
    let keys = bodies.lock().unwrap().iter().map(|b| (is_helper(b), b["prompt_cache_key"].clone())).collect();
    (agent.session.id.clone(), helper, keys, agent, root)
}

#[tokio::test]
async fn a_helper_sends_the_session_id_of_the_lead_with_the_scope_root_and_its_own_without() {
    let (lead, helper, keys, agent, _root) = session_ids_sent(affinity_of_the_root).await;
    assert_ne!(lead, helper);
    assert_eq!(keys, [(true, json!(lead)), (false, json!(lead))], "the helper and the lead send the id of the lead");
    let endpoint = agent.with_session(&agent.shared.config.endpoint);
    assert_eq!((endpoint.headers["x-session-affinity"].as_str(), endpoint.headers["x-session-id"].as_str()), (lead.as_str(), lead.as_str()), "each header of the list");
    let (lead, helper, keys, _, _root) = session_ids_sent(affinity).await;
    assert_eq!(keys, [(true, json!(helper)), (false, json!(lead))], "own: each agent sends its own id");
}

/// An answer with its finish reason.
type Given = (Value, &'static str);

fn goes_on_after_the_limit(config: &mut Config) {
    config.notes.continue_after_limit = Some(crate::config::ContinueAfterLimit::default());
}

/// The report of a turn whose model gives `answers` in their order.
async fn report_of(answers: Vec<Given>, edit: fn(&mut Config)) -> (Report, Folder) {
    let steps = answers.len();
    let decide = move |_: &Value, n: usize| (answers[n].0.clone(), answers[n].1, 10);
    let (mut agent, bodies, root) = scripted_agent_with(decide, None, 10, edit).await;
    let report = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    assert_eq!(bodies.lock().unwrap().len(), steps, "each answer was asked for");
    (report, root)
}

/// The name of a case, its answers, each with whether the length limit cut it, the report, and
/// whether the report is cut.
type ReportCase<'a> = (&'a str, &'a [(&'a str, bool)], &'a str, bool);

async fn check_reports(cases: &[ReportCase<'_>]) {
    for (name, answers, expected, cut) in cases {
        let answers = answers.iter().map(|(text, cut)| (json!({"content": text}), if *cut { "length" } else { "stop" })).collect();
        let (report, _root) = report_of(answers, goes_on_after_the_limit).await;
        assert_eq!((report.text.as_str(), report.cut), (*expected, *cut), "{name}");
    }
}

#[tokio::test]
async fn the_report_holds_the_whole_lines_of_the_cut_answers_and_the_answer_after_them() {
    check_reports(&[
        (
            "a plan that is cut inside a code block",
            &[("Status: done\n\n## Task 1\n\n```sh\nmake\ngrep -q \"FA", true), ("grep -q \"FAKE\" log\n```\n\n## Task 2\n", false)],
            "Status: done\n\n## Task 1\n\n```sh\nmake\ngrep -q \"FAKE\" log\n```\n\n## Task 2",
            false,
        ),
        (
            "a review that is cut twice",
            &[("1. must fix: a\n2. must", true), ("2. must fix: b\n3. ni", true), ("3. nit: c\n\nVerdict: fix first", false)],
            "1. must fix: a\n2. must fix: b\n3. nit: c\n\nVerdict: fix first",
            false,
        ),
        ("a cut at the end of a line, in text that is not ASCII", &[("Größe: 3 µm\n", true), ("Länge: 4 µm", false)], "Größe: 3 µm\nLänge: 4 µm", false),
        ("line ends of Windows", &[("One.\r\nTwo.\r\nThr", true), ("Three.\r\n", false)], "One.\r\nTwo.\r\nThree.", false),
        ("a cut in the first line", &[("I will read", true), ("Status: done", false)], "Status: done", false),
    ])
    .await;
}

/// The join does not guess what the model meant. A guess could drop lines that belong to the
/// report, and a line that stands there twice is a fault that the caller can see.
#[tokio::test]
async fn a_line_that_the_model_writes_again_stands_in_the_report_twice() {
    check_reports(&[
        ("the last line again", &[("One.\nTwo.\nThr", true), ("Two.\nThree.", false)], "One.\nTwo.\nTwo.\nThree.", false),
        ("the whole report again", &[("Status: done\n\nOne.\nTw", true), ("Status: done\n\nOne.\nTwo.", false)], "Status: done\n\nOne.\nStatus: done\n\nOne.\nTwo.", false),
        (
            "the header of a table again",
            &[("| # | Finding |\n| 1 | a |\n| 2", true), ("| # | Finding |\n| 2 | b |", false)],
            "| # | Finding |\n| 1 | a |\n| # | Finding |\n| 2 | b |",
            false,
        ),
        ("the start of a code block again", &[("```json\n[1,\n2", true), ("```json\n2]\n```", false)], "```json\n[1,\n```json\n2]\n```", false),
    ])
    .await;
}

#[tokio::test]
async fn a_report_whose_rest_did_not_arrive_is_marked_as_cut() {
    check_reports(&[
        ("nothing follows", &[("Status: done\n\n## Task 1\nGo", true), ("", false)], "Status: done\n\n## Task 1", true),
        ("spaces follow", &[("Status: done\n\n## Task 1\nGo", true), (" \n", false)], "Status: done\n\n## Task 1", true),
        ("nothing follows a cut in the first line", &[("Status: do", true), ("", false)], "", true),
        ("the limit cuts more answers in a row than the setting allows", &[("a\nb", true), ("b\nc", true), ("c\nd", true)], "a\nb\nc\nd", true),
        ("the model only thinks until the limit", &[("", true), ("", true), ("", true)], "", true),
    ])
    .await;
    let (report, _root) = report_of(vec![(json!({"content": "One.\nTw"}), "length")], |_| {}).await;
    assert_eq!((report.text.as_str(), report.cut), ("One.\nTw", true), "without the setting");
}

#[tokio::test]
async fn a_cut_answer_before_a_tool_call_is_no_part_of_the_report() {
    let text = |t: &str| json!({"content": t});
    let read = calls(&[("read", r#"{"file_path": "a.txt"}"#)]);
    let answers = vec![(text("I look at it:\n- th"), "length"), (read, "tool_calls"), (text("Status: done"), "stop")];
    let (report, _root) = report_of(answers, goes_on_after_the_limit).await;
    assert_eq!((report.text.as_str(), report.cut), ("Status: done", false));
}

#[tokio::test]
async fn an_answer_hook_judges_the_whole_report_and_its_message_starts_a_new_one() {
    let text = |t: &str| json!({"content": t});
    let answers = vec![(text("One.\nTw"), "length"), (text("Two."), "stop"), (text("Three."), "stop")];
    let (report, root) = report_of(answers, |c| {
        goes_on_after_the_limit(c);
        // The hook sends a message for the first report that it sees.
        let again = r#"cat >> seen.jsonl; echo >> seen.jsonl; [ $(grep -c . seen.jsonl) -gt 1 ] || echo '{"continue": "Again."}'"#;
        c.hooks = vec![hook(crate::config::HookEvent::AfterAnswer, again, 10)];
    })
    .await;
    let seen = std::fs::read_to_string(root.join("seen.jsonl")).unwrap();
    let texts: Vec<String> = seen.lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str::<Value>(l).unwrap()["text"].as_str().unwrap().to_string()).collect();
    assert_eq!(texts, ["One.\nTwo.", "Three."], "the hook judges no answer that the model goes on with");
    assert_eq!(report.text, "Three.");
}

/// A lead whose helper ends while the lead writes a report that the limit cut. `helper` is the
/// last answer of the helper. Gives the report of the lead and its last request.
async fn report_beside_a_helper(helper: Given) -> (Report, String) {
    let decide = move |body: &Value, _: usize| {
        let messages = body["messages"].as_array().unwrap();
        let (tool_ran, text) = (messages.iter().any(|m| m["role"] == "tool"), body.to_string());
        let (delta, finish) = match (is_helper(body), tool_ran) {
            (true, false) => (calls(&[("bash", r#"{"command": "sleep 1"}"#)]), "tool_calls"),
            (true, true) => helper.clone(),
            (false, false) => (calls(&[("start_researcher", r#"{"description": "find", "prompt": "Find it.", "name": "res-a"}"#)]), "tool_calls"),
            (false, true) if text.contains("Helper res-a") => (json!({"content": "The report stands."}), "stop"),
            (false, true) if text.contains("<kept-end>") => (json!({"content": "Two."}), "stop"),
            (false, true) => (json!({"content": "One.\nTw"}), "length"),
        };
        (delta, finish, 10)
    };
    let (mut agent, bodies, _root) = scripted_agent_with(decide, None, 10, |c| {
        goes_on_after_the_limit(c);
        c.endpoint.parallel = Some(2);
        c.sandbox.runner = crate::config::Runner::Named(crate::config::RunnerName::Unsandboxed);
    })
    .await;
    let report = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let last = bodies.lock().unwrap().iter().rfind(|b| !is_helper(b)).unwrap().to_string();
    (report, last)
}

#[tokio::test]
async fn a_message_of_a_helper_during_a_cut_report_loses_no_line_of_it() {
    let (report, last) = report_beside_a_helper((json!({"content": "FOUND-IT"}), "stop")).await;
    assert_eq!((report.text.as_str(), report.cut), ("One.\nTwo.\nThe report stands.", false));
    assert!(last.contains("Helper res-a finished."), "{last}");
}

#[tokio::test]
async fn a_lead_hears_that_the_report_of_its_helper_is_cut() {
    // The limit cuts each answer of the helper.
    let (_, last) = report_beside_a_helper((json!({"content": "FOUND-HALF"}), "length")).await;
    assert!(last.contains("the length limit of its model cut its report") && last.contains("FOUND-HALF"), "{last}");
}
