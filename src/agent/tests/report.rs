//! The tests of the report of a turn whose answers the length limit of the model cut.

use super::*;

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

/// The name of a case, the answers before and after a stop, each with whether the limit cut it, the
/// report, and whether the report is cut.
type ResumeCase<'a> = (&'a str, &'a [(&'a str, bool)], &'a [(&'a str, bool)], &'a str, bool);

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
        ("a report of one line", &[("{\"a\": [1, 2", true), ("3, 4], \"b\"", true), (": 5}", false)], "{\"a\": [1, 23, 4], \"b\": 5}", false),
        ("a cut before the first letter", &[("", true), ("Status: done", false)], "Status: done", false),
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
        ("nothing follows a cut in the first line", &[("Status: do", true), ("", false)], "Status: do", true),
        ("the limit cuts more answers in a row than the setting allows", &[("a\nb", true), ("b\nc", true), ("c\nd", true)], "a\nb\nc\nd", true),
        ("the model only thinks until the limit", &[("", true), ("", true), ("", true)], "", true),
    ])
    .await;
    let (report, _root) = report_of(vec![(json!({"content": "One.\nTw"}), "length")], |_| {}).await;
    assert_eq!((report.text.as_str(), report.cut), ("One.\nTw", true), "without the setting");
}

/// The text of a cut answer before a tool call is no part of the report, and the model hears it.
#[tokio::test]
async fn a_tool_call_after_a_cut_answer_drops_its_text_and_asks_for_a_whole_report() {
    let text = |t: &str| json!({"content": t});
    let read = calls(&[("read", r#"{"file_path": "a.txt"}"#)]);
    let open = calls(&[("read", r#"{"file_path": "a.t"#)]);
    let hears = Text::NoteReportAnew.default_text();
    let cases = [
        ("a call after the cut", vec![(text("I look at it:\n- th"), "length"), (read.clone(), "tool_calls")], true),
        ("a call that the limit cuts too", vec![(text("One.\nTw"), "length"), (open.clone(), "length")], true),
        ("a cut inside a call", vec![(open, "length")], false),
        ("a cut without a text", vec![(text(""), "length"), (read, "tool_calls")], false),
    ];
    for (name, mut answers, told) in cases {
        answers.push((text("Status: done"), "stop"));
        let (mut agent, bodies, _root) = scripted_agent_with(move |_: &Value, n| (answers[n].0.clone(), answers[n].1, 10), None, 10, goes_on_after_the_limit).await;
        let report = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
        assert_eq!((report.text.as_str(), report.cut), ("Status: done", false), "{name}");
        let last = bodies.lock().unwrap().last().unwrap()["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["content"] == hears, told, "{name}: {last}");
    }
}

/// The report of a second run of a session whose first run stopped after `answers`, with an error
/// of the server at the next request.
async fn resumed_report(answers: Vec<Given>, second: Vec<Given>) -> Report {
    let (first_steps, all) = (answers.len(), [answers, vec![(json!({}), "")], second].concat());
    let decide = move |_: &Value, n: usize| (all[n].0.clone(), all[n].1, 10);
    let (mut agent, _bodies, root) = scripted_agent_with(decide, None, 10, |c| {
        goes_on_after_the_limit(c);
        c.endpoint.retry.max = 0;
    })
    .await;
    assert!(matches!(agent.run_turn(None).await, Err(Stop::Failed(_))), "the request after {first_steps} answers fails");
    let opened = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    let begin = crate::worker::Begin::Resume(Box::new(opened), "Go on.".into());
    let (mut resumed, input) = crate::worker::agent_for(&agent.shared, begin, &root.join("sessions"), &root).unwrap();
    resumed.run_turn(input).await.unwrap_or_else(|_| panic!("the second turn failed"))
}

#[tokio::test]
async fn a_resumed_session_joins_the_rest_of_a_report_that_was_cut_before_the_stop() {
    let given = |list: &[(&str, bool)]| -> Vec<Given> { list.iter().map(|(text, cut)| (json!({"content": text}), if *cut { "length" } else { "stop" })).collect() };
    let cases: &[ResumeCase] = &[
        ("one cut", &[("One.\nTw", true)], &[("Two.", false)], "One.\nTwo.", false),
        ("two cuts", &[("One.\nTw", true), ("Two.\nTh", true)], &[("Three.", false)], "One.\nTwo.\nThree.", false),
        ("a cut again after the stop", &[("One.\nTw", true)], &[("Two.\nTh", true), ("Three.", false)], "One.\nTwo.\nThree.", false),
        ("a report of one line", &[("[1, 2", true)], &[(", 3]", false)], "[1, 2, 3]", false),
        ("nothing follows", &[("One.\nTw", true)], &[("", false)], "One.", true),
    ];
    for (name, first, second, expected, cut) in cases {
        let report = resumed_report(given(first), given(second)).await;
        assert_eq!((report.text.as_str(), report.cut), (*expected, *cut), "{name}");
    }
    let read = (calls(&[("read", r#"{"file_path": "a.txt"}"#)]), "tool_calls");
    let report = resumed_report([given(&[("One.\nTw", true)]), vec![read]].concat(), given(&[("Whole.", false)])).await;
    assert_eq!(report.text, "Whole.", "a tool call before the stop dropped the text");
}

#[tokio::test]
async fn a_turn_after_a_cut_report_that_ended_its_turn_starts_a_new_report() {
    let answers = [("One.\nTw", "length"), ("", "stop"), ("New.", "stop")];
    let (mut agent, _bodies, root) = scripted_agent_with(move |_: &Value, n| (json!({"content": answers[n].0}), answers[n].1, 10), None, 10, goes_on_after_the_limit).await;
    let first = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the first turn failed"));
    assert_eq!((first.text.as_str(), first.cut), ("One.", true));
    let opened = Session::open(&root.join("sessions"), &agent.session.id).unwrap();
    let begin = crate::worker::Begin::Resume(Box::new(opened), "Write it again.".into());
    let (mut resumed, input) = crate::worker::agent_for(&agent.shared, begin, &root.join("sessions"), &root).unwrap();
    let second = resumed.run_turn(input).await.unwrap_or_else(|_| panic!("the second turn failed"));
    assert_eq!((second.text.as_str(), second.cut), ("New.", false));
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

#[tokio::test]
async fn a_notice_that_waits_at_the_cut_comes_after_the_rest() {
    let notices: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>> = Arc::default();
    let sender = notices.clone();
    let decide = move |_: &Value, n: usize| match n {
        0 => {
            // A job ends while the model writes the answer that the limit cuts.
            sender.lock().unwrap().as_ref().unwrap().send("The job ended.".into()).unwrap();
            (json!({"content": "One.\nTw"}), "length", 10)
        }
        1 => (json!({"content": "Two."}), "stop", 10),
        _ => (json!({"content": "New."}), "stop", 10),
    };
    let (mut agent, bodies, _root) = scripted_agent_with(decide, None, 10, goes_on_after_the_limit).await;
    *notices.lock().unwrap() = Some(agent.notices_tx.clone());
    let report = agent.run_turn(None).await.unwrap_or_else(|_| panic!("the turn failed"));
    let asked: Vec<Vec<String>> = bodies.lock().unwrap().iter().map(texts_of).collect();
    assert_eq!(asked.len(), 3);
    assert!(asked[1].last().unwrap().contains("<kept-end>\nOne.\n</kept-end>") && !asked[1].contains(&"The job ended.".to_string()), "{:?}", asked[1]);
    assert_eq!(asked[2][asked[2].len() - 2..], ["Two.", "The job ended."]);
    assert_eq!((report.text.as_str(), report.cut), ("New.", false), "an answer to a message is a new report");
}

fn texts_of(body: &Value) -> Vec<String> {
    body["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap_or_default().to_string()).collect()
}

/// A lead that writes a report in the answers `lead` while its helper runs, and then answers the
/// notice of the helper, whose last answer is `helper`. Gives the report and the last request.
async fn report_beside_a_helper(lead: Vec<Given>, helper: Given) -> (Report, String) {
    let decide = move |body: &Value, _: usize| {
        let messages = body["messages"].as_array().unwrap();
        let answered = messages.iter().filter(|m| m["role"] == "assistant").count();
        let (delta, finish) = match (is_helper(body), answered) {
            (true, 0) => (calls(&[("bash", r#"{"command": "sleep 1"}"#)]), "tool_calls"),
            (true, _) => helper.clone(),
            (false, 0) => (calls(&[("start_researcher", r#"{"description": "find", "prompt": "Find it.", "name": "res-a"}"#)]), "tool_calls"),
            (false, n) => lead.get(n - 1).cloned().unwrap_or((json!({"content": "New one.\nNew two."}), "stop")),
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
    let last = bodies.lock().unwrap().iter().rfind(|b| !is_helper(b)).map(|b| texts_of(b).pop().unwrap()).unwrap();
    (report, last)
}

#[tokio::test]
async fn an_answer_after_the_message_of_a_helper_is_a_new_report_also_when_the_one_before_was_joined() {
    let text = |t: &str| json!({"content": t});
    for lead in [vec![(text("One.\nTwo."), "stop")], vec![(text("One.\nTw"), "length"), (text("Two."), "stop")]] {
        let (report, last) = report_beside_a_helper(lead, (text("FOUND-IT"), "stop")).await;
        assert_eq!((report.text.as_str(), report.cut), ("New one.\nNew two.", false));
        assert!(last.contains("Helper res-a finished."), "{last}");
    }
}

#[tokio::test]
async fn a_lead_hears_that_the_report_of_its_helper_is_cut() {
    // The limit cuts each answer of the helper.
    let (_, last) = report_beside_a_helper(vec![(json!({"content": "One."}), "stop")], (json!({"content": "FOUND-HALF"}), "length")).await;
    assert!(last.contains("the length limit of its model cut its report") && last.contains("FOUND-HALF"), "{last}");
}
