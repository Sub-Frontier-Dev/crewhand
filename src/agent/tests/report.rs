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
