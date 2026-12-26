//! The tests of the config: its defaults, its checks and its merges.

use super::*;
use serde_json::json;

fn set_env(name: &str, value: &str) {
    // SAFETY: only the calling test reads this variable. Another test thread that reads the
    // environment at the same moment can still race with the write, which these tests accept.
    unsafe { std::env::set_var(name, value) };
}

fn parse(yaml: &str) -> Result<Config> {
    let value: Value = serde_norway::from_str(yaml)?;
    let config: Config = serde_json::from_value(value)?;
    check(&config)?;
    Ok(config)
}

#[test]
fn the_wait_of_a_command_has_a_default_and_a_range() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n";
    assert_eq!(parse(base).unwrap().limits.command_wait_ms, crate::tools::bash::MAX_TIMEOUT_MS, "a missing setting is the old limit");
    assert_eq!(parse(&format!("{base}limits: {{command_wait_ms: 180000}}\n")).unwrap().limits.command_wait_ms, 180_000);
    for wrong in ["0", "999", "600001"] {
        let error = format!("{:#}", parse(&format!("{base}limits: {{command_wait_ms: {wrong}}}\n")).unwrap_err());
        assert!(error.contains("limits.command_wait_ms is"), "{wrong}: {error}");
    }
    for no_number in ["-5", "soon"] {
        assert!(parse(&format!("{base}limits: {{command_wait_ms: {no_number}}}\n")).is_err(), "{no_number}");
    }
}

#[test]
fn a_tool_output_setting_that_cannot_work_is_refused() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n";
    let c = parse(&format!("{base}tool_output: {{inline_bytes: 8192}}\n")).unwrap();
    assert_eq!((c.tool_output.inline_bytes, c.tool_output.head_lines), (8192, 25));
    for (field, wrong) in [
        ("inline_bytes: 100", "inline_bytes"),
        ("inline_bytes: 100000", "inline_bytes"),
        ("{head_lines: 0, tail_lines: 0}", "head_lines"),
        ("line_chars: 5", "line_chars"),
        ("{inline_bytes: 8192, file_bytes: 4096}", "file_bytes"),
        ("match_patterns: ['(']", "match_patterns"),
    ] {
        let yaml = if field.starts_with('{') { format!("{base}tool_output: {field}\n") } else { format!("{base}tool_output: {{{field}}}\n") };
        let error = format!("{:#}", parse(&yaml).unwrap_err());
        assert!(error.contains(&format!("tool_output.{wrong}")), "{field}: {error}");
    }
}

#[test]
fn a_small_config_gets_the_defaults() {
    let c = parse("endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n").unwrap();
    assert_eq!(c.endpoint.idle_timeout_ms, 300_000);
    assert_eq!(c.endpoint.retry.max, 3);
    assert_eq!(c.helpers.max_active, 4);
    assert!(c.agent.write && c.agent.edit);
    assert_eq!(c.permission, Permission::WorkspaceWrite);
    assert_eq!(c.sandbox.runner, Runner::Named(RunnerName::Auto));
    assert_eq!(c.limits.malformed_in_row, 3);
    assert_eq!(c.model("other").context_window, DEFAULT_CONTEXT_WINDOW);
}

#[test]
fn the_key_of_the_model_server_follows_the_rule_of_an_mcp_token() {
    let config = |name: &str| format!("endpoint: {{base_url: 'http://x/v1', api_key_env: {name}}}\nagent: {{model: coder}}\n");
    set_env("CREWHAND_TEST_KEY", "k1");
    set_env("CREWHAND_TEST_KEY_EMPTY", "");
    assert_eq!(bearer(&parse(&config("CREWHAND_TEST_KEY")).unwrap().endpoint).as_deref(), Some("k1"));
    for name in ["CREWHAND_TEST_KEY_EMPTY", "CREWHAND_TEST_KEY_UNSET"] {
        assert_eq!(bearer(&parse(&config(name)).unwrap().endpoint), None, "{name} sends no header");
    }
    set_env("CREWHAND_TEST_KEY_NEWLINE", "a\nb");
    let err = parse(&config("CREWHAND_TEST_KEY_NEWLINE")).unwrap_err();
    assert!(format!("{err:#}").contains("CREWHAND_TEST_KEY_NEWLINE"), "the error names the variable: {err:#}");
    let both = "endpoint: {base_url: 'http://x/v1', api_key_env: CREWHAND_TEST_KEY, headers: {Authorization: x}}\nagent: {model: coder}\n";
    assert!(format!("{:#}", parse(both).unwrap_err()).contains("Authorization"));
}

#[test]
fn an_mcp_token_comes_from_its_variable_and_never_from_two_places() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n";
    let c = parse(&format!("{base}mcp: [{{name: web, url: 'http://m/mcp', headers: {{X-A: b}}, bearer_env: CREWHAND_TEST_MCP_TOKEN}}]\n")).unwrap();
    set_env("CREWHAND_TEST_MCP_TOKEN", "t1");
    let Transport::Http { headers, .. } = transport(&c.mcp[0]) else { panic!("not http") };
    assert_eq!(headers, [("X-A".to_string(), "b".to_string()), ("Authorization".into(), "Bearer t1".into())]);
    set_env("CREWHAND_TEST_MCP_EMPTY", "");
    for name in ["CREWHAND_TEST_MCP_UNSET", "CREWHAND_TEST_MCP_EMPTY"] {
        let c = parse(&format!("{base}mcp: [{{name: web, url: 'http://m/mcp', bearer_env: {name}}}]\n")).unwrap();
        let Transport::Http { headers, .. } = transport(&c.mcp[0]) else { panic!("not http") };
        assert!(headers.is_empty(), "{name} sends no header");
    }
    set_env("CREWHAND_TEST_MCP_NEWLINE", "a\nb");
    let err = parse(&format!("{base}mcp: [{{name: web, url: 'http://m/mcp', bearer_env: CREWHAND_TEST_MCP_NEWLINE}}]\n")).unwrap_err();
    assert!(format!("{err:#}").contains("CREWHAND_TEST_MCP_NEWLINE"), "the error names the variable: {err:#}");
    for wrong in ["{name: web, url: 'http://m/mcp', headers: {authorization: x}, bearer_env: T}", "{name: web, command: [srv], bearer_env: T}"] {
        assert!(parse(&format!("{base}mcp: [{wrong}]\n")).is_err(), "{wrong}");
    }
}

#[test]
fn a_whole_config_in_yaml_and_in_json() {
    let yaml = r#"
endpoint:
  base_url: http://127.0.0.1:8000/v1
  api_key_env: OPENAI_API_KEY
  headers: {X-Team: a}
  extra_body: {top_k: 20}
models:
  - id: coder
    context_window: 65536
    max_tokens: 8192
    efforts: {high: high, off: null}
    compaction: {headroom_tokens: 4096, summary_max_tokens: 1024}
agent: {model: coder, effort: high, persona: You are a coder.}
permission: read-only
helpers:
  roles:
    - {tool: start_researcher, persona: You are a researcher., hide_tools: [mcp__]}
mcp:
  - {name: web, url: 'http://x/mcp'}
  - {name: graph, command: [graph-server, --stdio]}
sandbox: {runner: [my-wrapper, --strict]}
notes: {time_after_secs: 1200, context: true, continue_after_limit: {}}
hooks:
  - {event: before_tool, command: [policy], tools: ['write', 'edit']}
tools:
  - {name: ask_lead, description: Ask the lead., command: [ask]}
"#;
    let c = parse(yaml).unwrap();
    assert_eq!(c.model("coder").efforts.unwrap().get("off"), Some(&None));
    assert_eq!(c.permission, Permission::ReadOnly);
    assert!(matches!(transport(&c.mcp[1]), Transport::Stdio { ref command, ref args } if command == "graph-server" && args == &["--stdio"]));
    assert_eq!(c.sandbox.runner, Runner::Command(vec!["my-wrapper".into(), "--strict".into()]));
    assert_eq!(c.notes.continue_after_limit, Some(ContinueAfterLimit { row: 2, times: 8 }));
    assert_eq!(c.hooks[0].timeout_secs, HookSpec::DEFAULT_TIMEOUT_SECS);
    assert!(c.hooks[0].helpers && c.tools[0].helpers);
    let json = serde_json::to_string(&c).unwrap();
    assert_eq!(serde_json::to_value(parse(&json).unwrap()).unwrap(), serde_json::to_value(&c).unwrap(), "JSON is YAML too");
}

#[test]
fn wrong_configs_are_refused_with_the_field() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n";
    let wrong = |more: &str| format!("{:#}", parse(&format!("{base}{more}")).unwrap_err());
    assert!(wrong("agent: {modle: x}\n").contains("unknown field `modle`"));
    let no_slot = parse("endpoint: {base_url: 'http://x/v1', parallel: 0}\nagent: {model: coder}\n").unwrap_err();
    assert!(format!("{no_slot:#}").contains("endpoint.parallel is 0"), "{no_slot:#}");
    assert!(wrong("sandbox: {runner: docker}\n").contains("sandbox.runner is \"docker\", but it must be auto, bwrap, unsandboxed or a list"));
    assert!(wrong("sandbox: {runner: 7}\n").contains("runner"), "a number is no runner either");
    assert!(wrong("sandbox: {runner: []}\n").contains("empty list"), "an empty runner never means no sandbox");
    assert!(wrong("sandbox: {own_places: [task.md]}\n").contains("full path"));
    assert!(wrong("sandbox: {hidden: [home], runner: [wrap]}\n").contains("sandbox.hidden"));
    assert!(wrong("sandbox: {hidden: [/home], shown: [work], runner: [wrap]}\n").contains("sandbox.shown"));
    for runner in ["auto", "bwrap", "unsandboxed"] {
        assert!(wrong(&format!("sandbox: {{hidden: [/home], runner: {runner}}}\n")).contains("a program in sandbox.runner"), "{runner}");
    }
    assert!(resolve_runner(&Runner::Command(Vec::new())).is_err());
    assert!(wrong("mcp: [{name: web}]\n").contains("either url or command"));
    assert!(wrong("mcp: [{name: a__b, url: 'http://x'}]\n").contains("without \"__\""));
    assert!(wrong("helpers: {roles: [{tool: research}]}\n").contains("start_"));
    assert!(wrong("tools: [{name: bash, description: x, command: [y]}]\n").contains("taken"));
    assert!(wrong("tools: [{name: start_x, description: x, command: [y]}]\n").contains("taken"));
    assert!(wrong("hooks: [{event: before_tool, command: []}]\n").contains("no command"));
    assert!(wrong("hooks: [{event: after_tool, command: [x], tools: ['a[']}]\n").contains("not valid"));
    assert!(wrong("prompts: {note-time: Time is up.}\n").contains("{minutes}"));
    assert!(format!("{:#}", parse("endpoint: {base_url: 'http://x', headers: {'X Team': a}}\nagent: {model: m}\n").unwrap_err()).contains("X Team"));
    assert!(wrong("mcp: [{name: web, url: 'http://x', headers: {A: \"a\\nb\"}}]\n").contains("MCP server web"));
    assert!(wrong("tools: [{name: a, description: x, command: [y]}, {name: a, description: z, command: [y]}]\n").contains("two tools"));
    // The model sees each tool name once: two servers of one name give each of their tools twice.
    assert!(wrong("mcp: [{name: web, url: 'http://x'}, {name: web, command: [y]}]\n").contains("two MCP servers have the name web"));
    assert!(wrong("mcp: [{name: a, url: 'http://x'}, {name: b, url: 'http://y'}, {name: a, url: 'http://z'}]\n").contains("name a"));
    assert!(wrong("helpers: {roles: [{tool: start_scout}, {tool: start_scout, model: m}]}\n").contains("two helper roles have the tool start_scout"));
    assert!(format!("{:#}", parse("agent: {model: coder}\n").unwrap_err()).contains("base_url"));
    assert!(format!("{:#}", parse("endpoint: {base_url: 'http://x'}\n").unwrap_err()).contains("agent.model"));
}

#[test]
fn files_merge_in_their_order() {
    let dir = std::env::temp_dir().join(format!("crewhand-config-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.yml"), "endpoint: {base_url: 'http://a/v1', headers: {A: '1'}}\nagent: {model: coder, persona: First.}\nmcp: [{name: a, url: 'http://a'}]\n")
        .unwrap();
    std::fs::write(dir.join("b.json"), r#"{"endpoint": {"headers": {"B": "2"}}, "agent": {"persona": "Second."}, "mcp": []}"#).unwrap();
    let c = load(&[dir.join("a.yml"), dir.join("b.json")]).unwrap();
    assert_eq!(c.endpoint.base_url, "http://a/v1");
    assert_eq!(c.endpoint.headers.len(), 2, "maps merge");
    assert_eq!(c.agent.persona, "Second.");
    assert!(c.mcp.is_empty(), "lists replace");
    assert!(load(&[dir.join("missing.yml")]).is_err());
    std::fs::remove_dir_all(dir).unwrap();
    let mut a = json!({"x": [1], "y": {"z": 1}});
    merge(&mut a, json!({"x": [2], "y": {"w": 2}}));
    assert_eq!(a, json!({"x": [2], "y": {"z": 1, "w": 2}}));
}

#[test]
fn relative_paths_start_where_crewhand_started() {
    let yaml = "endpoint: {base_url: 'http://x'}\nagent: {model: m, skill_dirs: [my-skills, '~/more']}\nsessions: {dir: state/s}\nskills: {project: [.agents/skills], global: ['~/.agents/skills', shared/skills]}\nhooks: [{event: before_tool, command: [./policy.sh, ./arg]}, {event: after_tool, command: [notes]}, {event: after_answer, command: ['~/bin/check']}]\nsandbox: {runner: [bin/wrap], own_places: [/tmp/task.md]}\n";
    let mut c = parse(yaml).unwrap();
    resolve_paths(&mut c, Path::new("/start"));
    assert_eq!(c.sessions.dir, Some(PathBuf::from("/start/state/s")));
    assert_eq!(c.agent.skill_dirs, [PathBuf::from("/start/my-skills"), home().join("more")]);
    assert_eq!(c.skills.project, [PathBuf::from(".agents/skills")], "relative to the project");
    assert_eq!(c.skills.global, [home().join(".agents/skills"), PathBuf::from("/start/shared/skills")]);
    assert_eq!(c.hooks[2].command, [home().join("bin/check").display().to_string()]);
    assert_eq!(c.sandbox.own_places, [PathBuf::from("/tmp/task.md")]);
    assert_eq!(c.hooks[0].command, ["/start/./policy.sh", "./arg"], "the program, not its arguments");
    assert_eq!(c.hooks[1].command, ["notes"], "a program on the PATH");
    assert_eq!(c.sandbox.runner, Runner::Command(vec!["/start/bin/wrap".into()]));
}

#[test]
fn the_labels_of_a_session_are_any_names_with_a_text_each() {
    let config = parse("endpoint: {base_url: 'http://x'}\nagent: {model: m}\nsessions: {labels: {role: reviewer, 'run id': '7'}}").unwrap();
    let labels: Vec<(&str, &str)> = config.sessions.labels.iter().map(|(name, text)| (name.as_str(), text.as_str())).collect();
    assert_eq!(labels, [("role", "reviewer"), ("run id", "7")]);
    assert!(parse("endpoint: {base_url: 'http://x'}\nagent: {model: m}").unwrap().sessions.labels.is_empty(), "no label without the setting");
    let with = |labels: &str| parse(&format!("endpoint: {{base_url: 'http://x'}}\nagent: {{model: m}}\nsessions: {{labels: {labels}}}")).map(|_| ());
    for nameless in ["{' ': x}", "{'': x}"] {
        let error = with(nameless).unwrap_err();
        assert!(format!("{error:#}").contains("sessions.labels has a label without a name"), "{nameless}: {error:#}");
    }
    for no_text in ["{role: [a]}", "[role]", "{role: {a: b}}"] {
        assert!(with(no_text).is_err(), "{no_text}");
    }
}

#[test]
fn the_example_config_is_valid() {
    let c = parse(include_str!("../../examples/crewhand.yaml")).unwrap();
    assert_eq!((c.agent.model.as_str(), c.helpers.roles.len()), ("coder", 1));
}

#[test]
fn a_helper_without_a_model_takes_the_choice_of_its_lead() {
    let lead = Choice { model: "big".into(), effort: Some("high".into()) };
    assert_eq!(Role::default().choice(&lead), lead);
    let own = Role { model: Some("small".into()), effort: None, ..Role::default() };
    assert_eq!(own.choice(&lead), Choice { model: "small".into(), effort: None });
    // Without a model of its own, a role can still have a level of its own.
    for model in [None, Some(String::new())] {
        let low = Role { model, effort: Some("low".into()), ..Role::default() };
        assert_eq!(low.choice(&lead), Choice { model: "big".into(), effort: Some("low".into()) });
        assert_eq!(low.choice(&Choice { effort: None, ..lead.clone() }), Choice { model: "big".into(), effort: Some("low".into()) });
    }
    assert_eq!(expand_home(Path::new("~/x")), home().join("x"));
    assert_eq!(expand_home(Path::new("/a/~/x")), PathBuf::from("/a/~/x"));
}

#[test]
fn only_a_built_in_runner_binds_the_own_places_under_tmp() {
    let own_places = vec![PathBuf::from("/tmp/task.md"), PathBuf::from("/var/tmp/x"), PathBuf::from("/home/u")];
    for (runner, bound) in [
        (Runner::Named(RunnerName::Auto), vec![PathBuf::from("/tmp/task.md")]),
        (Runner::Named(RunnerName::Bwrap), vec![PathBuf::from("/tmp/task.md")]),
        (Runner::Named(RunnerName::Unsandboxed), vec![]),
        // A runner program shows the folders itself: crewhand must not show a folder that it hides.
        (Runner::Command(vec!["/s/wrap".into()]), vec![]),
    ] {
        let sandbox = Sandbox { runner: runner.clone(), own_places: own_places.clone(), ..Sandbox::default() };
        assert_eq!(sandbox.places_to_bind(), bound, "{runner:?}");
    }
}

#[test]
fn a_hook_or_tool_that_could_never_run_is_refused() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: m}\n";
    for (part, refused) in [
        ("hooks: [{event: before_tool, command: [g], timeout_secs: 0}]", Some("timeout_secs 0")),
        ("hooks: [{event: after_answer, command: [c], timeout_secs: 0}]", Some("timeout_secs 0")),
        ("tools: [{name: ask, description: d, command: [a], timeout_secs: 0}]", Some("timeout_secs 0")),
        ("hooks: [{event: after_answer, command: [c], tools: ['*']}]", Some("that event has no tool call")),
        ("hooks: [{event: run_start, command: [c], tools: [bash]}]", Some("that event has no tool call")),
        ("hooks: [{event: run_end, command: [c], tools: [bash]}]", Some("that event has no tool call")),
        ("hooks: [{event: before_compact, command: [c], tools: [read]}]", Some("that event has no tool call")),
        ("hooks: [{event: after_compact, command: [c], tools: [read]}]", Some("that event has no tool call")),
        ("hooks: [{event: run_ending, command: [c]}]", Some("unknown variant")),
        ("hooks: [{event: after_answer, command: [c]}]", None),
        ("hooks: [{event: run_start, command: [c]}, {event: run_end, command: [c], timeout_secs: 5}]", None),
        ("hooks: [{event: after_tool, command: [n], tools: ['*'], timeout_secs: 1}]", None),
        ("tools: [{name: ask, description: d, command: [a], timeout_secs: 1}]", None),
    ] {
        let result = parse(&format!("{base}{part}\n"));
        match refused {
            Some(why) => assert!(format!("{:#}", result.unwrap_err()).contains(why), "{part}"),
            None => assert!(result.is_ok(), "{part}: {:#}", result.unwrap_err()),
        }
    }
}

#[test]
fn two_entries_of_one_model_have_their_own_names_and_limits() {
    let base = "endpoint: {name: main, base_url: 'http://main/v1'}\nagent: {model: lead}\nendpoints:\n  - {name: other, base_url: 'http://other/v1'}\n";
    let c = parse(&format!(
        "{base}models:\n  - {{name: lead, id: big, max_tokens: 128000}}\n  - {{name: helper, id: big, max_tokens: 16000, context_window: 1000, endpoint: other}}\n  - {{id: plain, max_tokens: 5}}\n"
    ))
    .unwrap();
    let found = |name: &str| (c.model(name).id, c.model(name).max_tokens, c.model(name).context_window, c.endpoint_for(name).name.clone());
    assert_eq!(found("lead"), ("big".to_string(), Some(128_000), crate::config::DEFAULT_CONTEXT_WINDOW, "main".to_string()));
    assert_eq!(found("helper"), ("big".to_string(), Some(16_000), 1000, "other".to_string()));
    assert_eq!(found("plain"), ("plain".to_string(), Some(5), crate::config::DEFAULT_CONTEXT_WINDOW, "main".to_string()), "an entry without a name is found by its id");
    assert_eq!(found("big"), ("big".to_string(), None, crate::config::DEFAULT_CONTEXT_WINDOW, "main".to_string()), "the id of a named entry is a name that no entry has");
    for (wrong, twice) in
        [("models: [{id: big}, {id: big, max_tokens: 5}]", "big"), ("models: [{name: a, id: big}, {name: a, id: small}]", "a"), ("models: [{id: a}, {name: a, id: big}]", "a")]
    {
        let error = parse(&format!("{base}{wrong}\n")).unwrap_err().to_string();
        assert!(error.contains(&format!("two entries of models have the name {twice}")), "{wrong}: {error}");
    }
}

#[test]
fn a_model_can_name_its_own_endpoint() {
    let base = "endpoint: {name: main, base_url: 'http://main/v1'}\nagent: {model: lead}\n";
    let c = parse(&format!(
        "{base}endpoints:\n  - {{name: other, base_url: 'http://other/v1', headers: {{x-session: s1}}, extra_body: {{provider: {{order: [a]}}}}}}\n\
         models:\n  - {{id: lead, endpoint: other}}\n  - {{id: helper}}\n"
    ))
    .unwrap();
    let other = c.endpoint_for("lead");
    assert_eq!((other.name.as_str(), other.base_url.as_str()), ("other", "http://other/v1"));
    assert_eq!(other.headers["x-session"], "s1");
    assert_eq!(other.extra_body["provider"], json!({"order": ["a"]}));
    assert_eq!(c.endpoint_for("helper").name, "main", "a model without an endpoint uses the main one");
    assert_eq!(c.endpoint_for("unlisted").name, "main", "so does a model that the list does not name");
    for (wrong, field) in [
        ("models: [{id: lead, endpoint: nowhere}]", "nowhere"),
        ("endpoints: [{name: other}]\nmodels: [{id: lead, endpoint: other}]", "endpoints.other.base_url"),
        ("endpoints: [{name: main, base_url: 'http://x/v1'}]", "main"),
        ("endpoints: [{name: a, base_url: 'http://x/v1'}, {name: a, base_url: 'http://y/v1'}]", "a"),
        ("endpoints: [{name: a, base_url: 'http://x/v1', parallel: 0}]", "endpoints.a.parallel"),
    ] {
        let error = format!("{:#}", parse(&format!("{base}{wrong}\n")).unwrap_err());
        assert!(error.contains(field), "{wrong}: {error}");
    }
}

#[test]
fn a_server_can_get_the_session_of_each_request_in_a_header() {
    let c = parse("endpoint: {base_url: 'http://x/v1', session_header: x-session, headers: {x-team: a}}\nagent: {model: coder}\n").unwrap();
    let sent = with_session(&c.endpoint, "session-1");
    assert_eq!((sent.headers["x-session"].as_str(), sent.headers["x-team"].as_str()), ("session-1", "a"));
    let plain = parse("endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n").unwrap();
    assert_eq!(with_session(&plain.endpoint, "session-1").headers.len(), 0, "without the field, no header");
    let error = format!("{:#}", parse("endpoint: {base_url: 'http://x/v1', session_header: 'a b'}\nagent: {model: coder}\n").unwrap_err());
    assert!(error.contains("endpoint.session_header"), "{error}");
}

#[test]
fn the_session_id_can_go_into_several_headers_and_body_fields() {
    let c =
        parse("endpoint: {base_url: 'http://x/v1', session_header: [x-session-affinity, X-Session-Id], session_body_fields: [prompt_cache_key, user]}\nagent: {model: coder}\n")
            .unwrap();
    assert_eq!(c.endpoint.session_scope, SessionScope::Own, "the default");
    let sent = with_session(&c.endpoint, "session-1");
    assert_eq!((sent.headers["x-session-affinity"].as_str(), sent.headers["X-Session-Id"].as_str()), ("session-1", "session-1"));
    assert_eq!((&sent.extra_body["prompt_cache_key"], &sent.extra_body["user"]), (&json!("session-1"), &json!("session-1")));
    let root = parse("endpoint: {base_url: 'http://x/v1', session_header: x-s, session_scope: root}\nagent: {model: coder}\n").unwrap();
    assert_eq!((root.endpoint.session_scope, root.endpoint.session_header.as_ref().map(|h| h.as_slice().to_vec())), (SessionScope::Root, Some(vec!["x-s".to_string()])));
    let base = "agent: {model: coder}\nendpoint: {base_url: 'http://x/v1', ";
    for (wrong, says) in [
        ("session_header: []", "endpoint.session_header is an empty list"),
        ("session_header: [x-a, X-A]", "names the header \"X-A\" twice"),
        ("session_header: ['a b']", "does not allow"),
        ("session_header: x-team, headers: {x-team: a}", "endpoint.session_header names the header \"x-team\", which endpoint.headers sets"),
        ("session_header: [x-a, X-Team], headers: {x-team: a}", "names the header \"X-Team\", which endpoint.headers sets"),
        ("session_header: Authorization, api_key_env: SOME_KEY", "names the header \"Authorization\", which carries the key of endpoint.api_key_env"),
        ("session_header: content-type", "names the header \"content-type\", which crewhand sets"),
        ("session_body_fields: [messages]", "messages is a field that the request body already uses"),
        ("session_body_fields: [max_completion_tokens]", "already uses"),
        ("session_body_fields: [tool_choice]", "already uses"),
        ("session_body_fields: [store]", "already uses"),
        ("session_body_fields: [top_k], extra_body: {top_k: 20}", "top_k is a field that the request body already uses"),
        ("session_body_fields: [budget], thinking_budget: {field: budget, by_effort: {high: 9}}", "already uses"),
        ("session_body_fields: [user, user]", "user stands twice"),
        ("session_body_fields: ['']", "an empty name"),
        ("session_body_fields: [prompt_cache_key], wire: mistral, send_store: false", "refuses a field that it does not know"),
        ("session_scope: lead", "unknown variant `lead`"),
    ] {
        let error = format!("{:#}", parse(&format!("{base}{wrong}}}\n")).unwrap_err());
        assert!(error.contains(says), "{wrong}: {error}");
    }
    assert!(parse(&format!("{base}session_body_fields: [prompt_cache_key], wire: deepseek}}\n")).is_ok(), "a field that the body does not use");
}

#[test]
fn the_recorded_headers_are_names_of_http_each_named_once() {
    let base = "agent: {model: coder}\nendpoint: {base_url: 'http://x/v1', record_headers: ";
    let c = parse(&format!("{base}[x-request-id, X-Upstream]}}\n")).unwrap();
    assert_eq!(c.endpoint.record_headers, ["x-request-id", "X-Upstream"]);
    assert!(parse("endpoint: {base_url: 'http://x/v1'}\nagent: {model: coder}\n").unwrap().endpoint.record_headers.is_empty(), "the default records none");
    for (wrong, says) in [("['a b']", "does not allow"), ("['']", "does not allow"), ("[x-id, X-ID]", "twice")] {
        let error = format!("{:#}", parse(&format!("{base}{wrong}}}\n")).unwrap_err());
        assert!(error.contains("endpoint.record_headers") && error.contains(says), "{wrong}: {error}");
    }
}

#[test]
fn the_field_of_the_reasoning_is_one_that_a_server_reads() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: m}\n";
    let c = parse(&format!("{base}models: [{{id: m, reasoning_field: reasoning_content}}]\n")).unwrap();
    assert_eq!(c.model("m").reasoning_field, Some(ReasoningForm::ReasoningContent.into()));
    let c = parse(&format!("{base}models: [{{id: m, reasoning_field: thinking}}]\n")).unwrap();
    assert_eq!(c.model("m").reasoning_field, Some(ReasoningForm::Thinking.into()));
    let error = format!("{:#}", parse(&format!("{base}models: [{{id: m, reasoning_field: thoughts}}]\n")).unwrap_err());
    assert!(error.contains("unknown variant `thoughts`") && error.contains("`reasoning_content`, `reasoning`, `reasoning_text`, `thinking`"), "{error}");
}

#[test]
fn the_reasoning_can_go_back_in_a_list_of_fields_each_named_once_and_never_beside_thinking() {
    let base = "endpoint: {base_url: 'http://x/v1'}\nagent: {model: m}\n";
    let model = |field: &str| parse(&format!("{base}models: [{{id: m, reasoning_field: {field}}}]\n"));
    let both = model("[reasoning_content, reasoning]").unwrap();
    assert_eq!(both.model("m").reasoning_field, Some(ReasoningFields::Several(vec![ReasoningForm::ReasoningContent, ReasoningForm::Reasoning])));
    assert_eq!(model("[thinking]").unwrap().model("m").reasoning_field.map(|f| f.as_slice().to_vec()), Some(vec![ReasoningForm::Thinking]));
    for (wrong, says) in [
        ("[]", "an empty list"),
        ("[reasoning, reasoning_content, reasoning]", "names reasoning twice"),
        ("[thinking, reasoning_content]", "lists thinking with a field"),
        ("[reasoning_content, thoughts]", "unknown variant `thoughts`"),
        ("{reasoning: true}", "one value or a list of values"),
    ] {
        let error = format!("{:#}", model(wrong).unwrap_err());
        assert!(error.contains(says), "{wrong}: {error}");
    }
    let written = |fields: ReasoningFields| serde_json::to_value(fields).unwrap();
    assert_eq!(written(ReasoningForm::Reasoning.into()), serde_json::json!("reasoning"), "one form is written as one word");
    assert_eq!(written(ReasoningFields::Several(vec![ReasoningForm::Reasoning])), serde_json::json!(["reasoning"]), "a list stays a list");
    let mistral = "endpoint: {base_url: 'http://x/v1', wire: mistral}\nagent: {model: m}\nmodels: [{id: m, reasoning_field: [reasoning_content, reasoning]}]\n";
    let error = format!("{:#}", parse(mistral).unwrap_err());
    assert!(error.contains("takes reasoning only as thinking"), "{error}");
}

#[test]
fn a_model_can_name_the_field_of_its_output_limit() {
    let base = "endpoint: {base_url: 'http://x/v1', wire: deepseek}\nagent: {model: m}\n";
    let c = parse(&format!("{base}models: [{{id: m, max_tokens: 900, max_tokens_field: max_completion_tokens}}]\n")).unwrap();
    assert_eq!(c.model("m").max_tokens_field, Some(MaxTokensField::MaxCompletionTokens));
    assert_eq!(parse(&format!("{base}models: [{{id: m}}]\n")).unwrap().model("m").max_tokens_field, None, "the wire format decides");
    let error = format!("{:#}", parse(&format!("{base}models: [{{id: m, max_tokens_field: max_output_tokens}}]\n")).unwrap_err());
    assert!(error.contains("unknown variant `max_output_tokens`") && error.contains("`max_tokens` or `max_completion_tokens`"), "{error}");
}

#[test]
fn an_endpoint_names_its_wire_format() {
    let c = parse("endpoint: {base_url: 'http://x/v1'}\nagent: {model: m}\n").unwrap();
    assert_eq!(c.endpoint.wire, Wire::OpenAi, "the default");
    let yaml = "endpoint: {base_url: 'http://x/v1'}\nendpoints: [{name: le, base_url: 'http://y/v1', wire: mistral}]\nagent: {model: m}\n";
    let c = parse(&format!("{yaml}models: [{{id: m, endpoint: le, reasoning_field: thinking}}]\n")).unwrap();
    assert_eq!(c.endpoint_for("m").wire, Wire::Mistral);
    let error = format!("{:#}", parse(&format!("{yaml}models: [{{id: m, endpoint: le, reasoning_field: reasoning_content}}]\n")).unwrap_err());
    assert!(error.contains("model m of the endpoint le") && error.contains("takes reasoning only as thinking"), "{error}");
    let c = parse("endpoint: {base_url: 'http://x/v1', wire: openai}\nagent: {model: m}\nmodels: [{id: m, reasoning_field: reasoning}]\n").unwrap();
    assert_eq!(c.endpoint.wire, Wire::OpenAi);
    let error = format!("{:#}", parse(&format!("{yaml}models: [{{id: m, endpoint: le}}]\n").replace("wire: mistral", "wire: mistral, send_store: true")).unwrap_err());
    assert!(error.contains("endpoints.le.send_store") && error.contains("refuses the field store"), "{error}");
    let error = format!("{:#}", parse("endpoint: {base_url: 'http://x/v1', wire: anthropic}\nagent: {model: m}\n").unwrap_err());
    assert!(error.contains("unknown variant `anthropic`"), "{error}");
}

#[test]
fn each_wire_format_has_its_word() {
    for (word, wire) in [("openai", Wire::OpenAi), ("mistral", Wire::Mistral), ("deepseek", Wire::DeepSeek), ("qwen", Wire::Qwen), ("glm", Wire::Glm)] {
        let c = parse(&format!("endpoint: {{base_url: 'http://x/v1', wire: {word}}}\nagent: {{model: m}}\n")).unwrap();
        assert_eq!(c.endpoint.wire, wire, "{word}");
    }
    for wrong in ["OpenAI", "deep-seek", "glm4", ""] {
        let error = format!("{:#}", parse(&format!("endpoint: {{base_url: 'http://x/v1', wire: '{wrong}'}}\nagent: {{model: m}}\n")).unwrap_err());
        assert!(error.contains("unknown variant"), "{wrong}: {error}");
    }
}
