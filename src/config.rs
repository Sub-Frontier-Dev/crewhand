//! The native settings of a worker, read from YAML or JSON files. The types of the settings, with
//! each default, are in the crate `crewhand-protocol`. This module owns the reading of the files
//! and the rules that check a config before a worker starts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
pub use crewhand_protocol::config::*;
use serde_json::{Map, Value};

pub fn bearer(endpoint: &Endpoint) -> Option<String> {
    endpoint.api_key_env.as_deref().and_then(bearer_token)
}

/// The endpoint with the session id `id` in each header of `session_header` and each body field of
/// `session_body_fields`. `Config::check` keeps the body fields apart from the fields of crewhand
/// and of `extra_body`, so the id replaces nothing.
pub fn with_session<'a>(endpoint: &'a Endpoint, id: &str) -> std::borrow::Cow<'a, Endpoint> {
    let headers = endpoint.session_header.as_ref().map_or(&[][..], OneOrMany::as_slice);
    if headers.is_empty() && endpoint.session_body_fields.is_empty() {
        return std::borrow::Cow::Borrowed(endpoint);
    }
    let mut endpoint = endpoint.clone();
    for name in headers {
        endpoint.headers.insert(name.clone(), id.to_string());
    }
    for field in &endpoint.session_body_fields {
        endpoint.extra_body.insert(field.clone(), Value::String(id.to_string()));
    }
    std::borrow::Cow::Owned(endpoint)
}

/// The transport of the server. `Config::check` refuses a server without one.
pub fn transport(server: &McpServer) -> Transport {
    match (&server.url, server.command.split_first()) {
        (Some(url), _) => {
            let mut headers: Vec<(String, String)> = server.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            if let Some(token) = server.bearer_env.as_deref().and_then(bearer_token) {
                headers.push(("Authorization".into(), format!("Bearer {token}")));
            }
            Transport::Http { url: url.clone(), headers }
        }
        (None, Some((command, args))) => Transport::Stdio { command: command.clone(), args: args.to_vec() },
        (None, None) => Transport::Stdio { command: String::new(), args: Vec::new() },
    }
}

pub type ResolvedRunner = Option<Vec<String>>;

/// How long the test run of bwrap may take. A bwrap that does not end in this time does not work.
const BWRAP_PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

fn bwrap_works() -> bool {
    let mut probe = std::process::Command::new("bwrap");
    probe.args(["--ro-bind", "/", "/", "true"]);
    matches!(crate::process::run_blocking(probe, BWRAP_PROBE_LIMIT, 0), Ok(crate::process::Blocking::Ended { code: Some(0), .. }))
}

pub fn resolve_runner(runner: &Runner) -> Result<ResolvedRunner> {
    Ok(match runner {
        Runner::Named(RunnerName::Auto) => bwrap_works().then(|| vec!["bwrap".to_string()]),
        Runner::Named(RunnerName::Bwrap) => {
            if !bwrap_works() {
                bail!("the sandbox runner bwrap does not work on this computer. Install it, or set sandbox.runner to another runner");
            }
            Some(vec!["bwrap".to_string()])
        }
        Runner::Named(RunnerName::Unsandboxed) => Some(Vec::new()),
        Runner::Command(argv) => {
            check_runner(runner)?;
            Some(argv.clone())
        }
    })
}

/// Refuses an empty program: it would mean no sandbox, which only the name unsandboxed may
/// ask for.
pub fn check_runner(runner: &Runner) -> Result<()> {
    if *runner == Runner::Command(Vec::new()) {
        bail!("sandbox.runner is an empty list. Name a program, or the runner unsandboxed");
    }
    Ok(())
}

pub fn sessions_folder(sessions: &Sessions) -> PathBuf {
    if let Some(dir) = &sessions.dir {
        return expand_home(dir);
    }
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".local/state"));
    state.join("crewhand/sessions")
}

fn check_limits(limits: &Limits) -> Result<()> {
    let most = crate::tools::bash::MAX_TIMEOUT_MS;
    if !(FEWEST_COMMAND_WAIT_MS..=most).contains(&limits.command_wait_ms) {
        bail!("limits.command_wait_ms is {}, but it must be from {FEWEST_COMMAND_WAIT_MS} to {most}", limits.command_wait_ms);
    }
    Ok(())
}

fn check_tool_output(output: &ToolOutput) -> Result<()> {
    let fewest = ToolOutput::FEWEST_INLINE_BYTES;
    if !(fewest..=MOST_INLINE_BYTES).contains(&output.inline_bytes) {
        bail!("tool_output.inline_bytes is {}, but it must be from {fewest} to {MOST_INLINE_BYTES}", output.inline_bytes);
    }
    if output.head_lines + output.tail_lines == 0 {
        bail!("tool_output.head_lines and tool_output.tail_lines are both 0, so a digest would show nothing");
    }
    if output.line_chars < ToolOutput::FEWEST_LINE_CHARS {
        bail!("tool_output.line_chars is {}, but a line of a digest needs at least {} characters", output.line_chars, ToolOutput::FEWEST_LINE_CHARS);
    }
    if output.file_bytes < output.inline_bytes {
        bail!("tool_output.file_bytes is smaller than tool_output.inline_bytes, so a kept file could not hold the output");
    }
    regex::RegexSetBuilder::new(&output.match_patterns)
        .case_insensitive(true)
        .build()
        .context("tool_output.match_patterns holds a pattern that is not a valid regular expression")?;
    Ok(())
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn expand_home(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// The token in the variable `name` of `bearer_env` or `api_key_env`. An empty value counts as
/// unset.
fn bearer_token(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|t| !t.is_empty())
}

fn check_headers(place: &str, headers: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in headers {
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() || reqwest::header::HeaderValue::from_str(value).is_err() {
            bail!("{place} has the header {name:?}, which HTTP does not allow in a name or a value");
        }
    }
    Ok(())
}

/// HTTP names are the same in any case, so two names that differ only in case would name one
/// header twice.
fn check_header_names(place: &str, names: &[String]) -> Result<()> {
    for (n, name) in names.iter().enumerate() {
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
            bail!("{place} names {name:?}, which HTTP does not allow as the name of a header");
        }
        if names.iter().take(n).any(|earlier| earlier.eq_ignore_ascii_case(name)) {
            bail!("{place} names the header {name:?} twice: name it once");
        }
    }
    Ok(())
}

pub fn load(files: &[PathBuf]) -> Result<Config> {
    let config = read(files)?;
    check(&config)?;
    Ok(config)
}

/// The config of several files, merged in their order, before the check: the command line can
/// still change it.
pub fn read(files: &[PathBuf]) -> Result<Config> {
    let mut merged = Value::Object(Map::new());
    for file in files {
        let text = std::fs::read_to_string(file).with_context(|| format!("cannot read the config {}", file.display()))?;
        let value: Value = serde_norway::from_str(&text).with_context(|| format!("cannot parse the config {}", file.display()))?;
        if !value.is_null() {
            merge(&mut merged, value);
        }
    }
    serde_json::from_value(merged).context("the config is not valid")
}

/// Makes each path of the config a full path: `~/` names the home folder, and a relative path
/// starts in `base`, the folder where crewhand started, so that it means the same after the change
/// into the work folder. A program path counts if it holds a `/`. `skills.project` stays
/// relative to the project, and `sandbox.own_places` are places as the commands see them.
pub fn resolve_paths(config: &mut Config, base: &Path) {
    // Without HOME, a path in the home folder stays relative, and then starts in base too.
    let full = |p: &Path| base.join(if p.starts_with("~") { expand_home(p) } else { p.to_path_buf() });
    let path = |p: &mut PathBuf| {
        if p.is_relative() {
            *p = full(p);
        }
    };
    let program = |argv: &mut Vec<String>| {
        if let Some(first) = argv.first_mut()
            && first.contains('/')
            && Path::new(first.as_str()).is_relative()
        {
            *first = full(Path::new(first.as_str())).display().to_string();
        }
    };
    config.sessions.dir.iter_mut().for_each(path);
    config.sandbox.tmp_dir.iter_mut().for_each(path);
    config.sandbox.var_tmp_dir.iter_mut().for_each(path);
    config.skills.global.iter_mut().for_each(path);
    config.instructions.global.iter_mut().for_each(path);
    config.agent.skill_dirs.iter_mut().for_each(path);
    config.helpers.roles.iter_mut().flat_map(|r| r.skill_dirs.iter_mut()).for_each(path);
    if let Runner::Command(argv) = &mut config.sandbox.runner {
        program(argv);
    }
    config.mcp.iter_mut().for_each(|s| program(&mut s.command));
    config.hooks.iter_mut().for_each(|h| program(&mut h.command));
    config.tools.iter_mut().for_each(|t| program(&mut t.command));
}

pub fn check(config: &Config) -> Result<()> {
    check_endpoint(config)?;
    check_sandbox(config)?;
    check_tool_output(&config.tool_output)?;
    check_limits(&config.limits)?;
    check_tool_names(config)?;
    if config.sessions.labels.keys().any(|name| name.trim().is_empty()) {
        bail!("sessions.labels has a label without a name. Give each label a name");
    }
    for hook in &config.hooks {
        if hook.command.is_empty() {
            bail!("a hook of {:?} has no command", hook.event);
        }
        if hook.timeout_secs == 0 {
            bail!("a hook of {:?} has timeout_secs 0, so it could never end in time. Give it at least 1", hook.event);
        }
        // An event without a tool would never match the list, so the hook would never run.
        if !hook.event.has_tool() && !hook.tools.is_empty() {
            bail!("a hook of {:?} has tools, but that event has no tool call. Remove the list", hook.event);
        }
        for pattern in &hook.tools {
            globset::Glob::new(pattern).with_context(|| format!("the tool pattern {pattern} of a hook is not valid"))?;
        }
    }
    crate::prompts::Prompts::check(&config.prompts)
}

fn check_endpoint(config: &Config) -> Result<()> {
    if config.agent.model.trim().is_empty() {
        bail!("agent.model is empty: name the model of the agent");
    }
    check_server("endpoint", &config.endpoint)?;
    for server in &config.endpoints {
        if server.name == config.endpoint.name {
            bail!("endpoints holds a server named {}, the name of the main endpoint. Give it another name", server.name);
        }
        check_server(&format!("endpoints.{}", server.name), server)?;
    }
    if let Some(name) = first_twice(config.endpoints.iter().map(|e| e.name.as_str())) {
        bail!("two servers of endpoints have the name {name}");
    }
    for model in config.models.iter().filter(|m| !m.endpoint.is_empty()) {
        if !config.endpoints.iter().any(|e| e.name == model.endpoint) {
            bail!("model {} names the endpoint {}, which endpoints does not hold", model.id, model.endpoint);
        }
    }
    if let Some(name) = first_twice(config.models.iter().map(Model::key)) {
        bail!("two entries of models have the name {name}. Give each entry of one model a name of its own");
    }
    for model in &config.models {
        let server = config.endpoint_for(model.key());
        crate::wire::check_reasoning_field(server.wire, model.reasoning_field.as_ref()).with_context(|| format!("model {} of the endpoint {}", model.key(), server.name))?;
    }
    Ok(())
}

fn check_sandbox(config: &Config) -> Result<()> {
    check_runner(&config.sandbox.runner)?;
    if let Some(place) = config.sandbox.own_places.iter().find(|p| p.is_relative()) {
        bail!("sandbox.own_places holds {}, but each own place is a full path, as the commands see it", place.display());
    }
    for (field, list) in [("hidden", &config.sandbox.hidden), ("shown", &config.sandbox.shown)] {
        if let Some(folder) = list.iter().find(|p| p.is_relative()) {
            bail!("sandbox.{field} holds {}, but each folder is a full path", folder.display());
        }
    }
    // The bwrap profile of crewhand shows the whole computer read only, so with a named runner the
    // commands could read what the file tools hide.
    if !config.sandbox.hidden.is_empty() && !matches!(config.sandbox.runner, Runner::Command(_)) {
        bail!("sandbox.hidden needs a runner that hides these folders from the commands too: a program in sandbox.runner");
    }
    Ok(())
}

fn check_tool_names(config: &Config) -> Result<()> {
    if let Some(name) = first_twice(config.mcp.iter().map(|s| s.name.as_str())) {
        bail!("two MCP servers have the name {name}");
    }
    if let Some(tool) = first_twice(config.helpers.roles.iter().map(|r| r.tool.as_str())) {
        bail!("two helper roles have the tool {tool}");
    }
    if let Some(name) = first_twice(config.tools.iter().map(|t| t.name.as_str())) {
        bail!("two tools have the name {name}");
    }
    for server in &config.mcp {
        if server.name.is_empty() || server.name.contains("__") {
            bail!("the MCP server \"{}\" needs a name without \"__\"", server.name);
        }
        if server.url.is_some() == !server.command.is_empty() {
            bail!("the MCP server {} needs either url or command", server.name);
        }
        check_headers(&format!("the headers of the MCP server {}", server.name), &server.headers)?;
        if let Some(name) = &server.bearer_env {
            if server.url.is_none() {
                bail!("the MCP server {} has bearer_env, so it needs a url", server.name);
            }
            check_bearer(&format!("the MCP server {}", server.name), name, &server.headers)?;
        }
    }
    for role in &config.helpers.roles {
        if !role.tool.starts_with("start_") || role.tool.len() == "start_".len() {
            bail!("the helper role {} needs a tool name that starts with start_", role.tool);
        }
    }
    for tool in &config.tools {
        if !crate::tools::kind::Tool::is_custom(&tool.name) {
            bail!("the tool name {} is taken by a built-in, MCP or helper tool", tool.name);
        }
        if tool.command.is_empty() {
            bail!("the tool {} has no command", tool.name);
        }
        if tool.timeout_secs == 0 {
            bail!("the tool {} has timeout_secs 0, so it could never end in time. Give it at least 1", tool.name);
        }
    }
    Ok(())
}

fn first_twice<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut seen = std::collections::HashSet::new();
    names.into_iter().find(|name| !seen.insert(*name))
}

fn check_server(field: &str, server: &Endpoint) -> Result<()> {
    if server.base_url.trim().is_empty() {
        bail!("{field}.base_url is empty: name the URL of the model server, such as http://127.0.0.1:8000/v1");
    }
    if server.parallel == Some(0) {
        bail!("{field}.parallel is 0: give the number of requests that the model server serves at once, at least 1");
    }
    check_headers(&format!("{field}.headers"), &server.headers)?;
    crate::wire::check_send_store(server.wire, server.send_store).with_context(|| format!("{field}.send_store"))?;
    if let Some(names) = &server.session_header {
        if names.as_slice().is_empty() {
            bail!("{field}.session_header is an empty list. Name one header or more, or remove it");
        }
        check_header_names(&format!("{field}.session_header"), names.as_slice())?;
        check_session_headers(field, server, names.as_slice())?;
    }
    crate::wire::check_session_fields(server).with_context(|| format!("{field}.session_body_fields"))?;
    check_header_names(&format!("{field}.record_headers"), &server.record_headers)?;
    match &server.api_key_env {
        Some(name) => check_bearer(&format!("the server {field}"), name, &server.headers),
        None => Ok(()),
    }
}

/// The session id goes into a header of its own. A header that also gets another value would go out
/// twice, or with the wrong one of the two.
fn check_session_headers(field: &str, server: &Endpoint, names: &[String]) -> Result<()> {
    for name in names {
        let is = |other: &str| name.eq_ignore_ascii_case(other);
        if server.headers.keys().any(|set| is(set)) {
            bail!("{field}.session_header names the header {name:?}, which {field}.headers sets: remove it from one of them");
        }
        if server.api_key_env.is_some() && is(reqwest::header::AUTHORIZATION.as_str()) {
            bail!("{field}.session_header names the header {name:?}, which carries the key of {field}.api_key_env: name another header");
        }
        if is(reqwest::header::CONTENT_TYPE.as_str()) {
            bail!("{field}.session_header names the header {name:?}, which crewhand sets: name another header");
        }
    }
    Ok(())
}

/// The one rule of a token from the variable `name`, for the key of the endpoint and the token of
/// an MCP server: it is named in one place, not also in an Authorization header, and HTTP can send
/// it.
fn check_bearer(owner: &str, name: &str, headers: &BTreeMap<String, String>) -> Result<()> {
    if headers.keys().any(|k| k.eq_ignore_ascii_case("authorization")) {
        bail!("{owner} has its token in {name} and an Authorization header: name it in one place");
    }
    match bearer_token(name) {
        Some(token) => check_headers(&format!("the token in {name} of {owner}"), &BTreeMap::from([("Authorization".into(), format!("Bearer {token}"))])),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
