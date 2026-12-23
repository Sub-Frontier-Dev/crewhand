//! MCP clients over streamable HTTP and over stdio.
//! Their tools appear to the model as `mcp__<server>__<tool>`.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::config::{McpServer, Transport};
use crate::wire::Lenient;

enum Link {
    Http { client: reqwest::Client, url: String, headers: Vec<(String, String)>, session: Mutex<Option<String>> },
    Stdio { io: Mutex<(tokio::process::ChildStdin, BufReader<tokio::process::ChildStdout>)>, _child: Box<tokio::process::Child>, _group: crate::process::Group },
}

pub struct Client {
    pub name: String,
    pub instructions: Option<String>,
    pub resources: bool,
    pub tools: Vec<Value>,
    link: Link,
    timeout: Duration,
    next_id: std::sync::atomic::AtomicU64,
}

/// The server does not know the session that the client sent, as after a restart of the server.
/// The spec of streamable HTTP says that it answers 404 then, and that the client starts a new one.
#[derive(Debug)]
struct SessionGone;

impl std::fmt::Display for SessionGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server no longer knows the session")
    }
}

impl std::error::Error for SessionGone {}

/// One message of a server that answers a request.
#[derive(Deserialize, Default)]
struct Answer {
    #[serde(default)]
    id: Lenient<u64>,
    #[serde(default)]
    error: Lenient<Fault>,
    #[serde(default)]
    result: Value,
}

#[derive(Deserialize, Default)]
struct Fault {
    #[serde(default)]
    message: Lenient<String>,
}

/// The result of `initialize`.
#[derive(Deserialize, Default)]
struct Start {
    #[serde(default)]
    instructions: Lenient<String>,
    #[serde(default)]
    capabilities: Lenient<Offered>,
}

#[derive(Deserialize, Default)]
struct Offered {
    #[serde(default)]
    resources: Lenient<serde_json::Map<String, Value>>,
}

/// One page of `tools/list`.
#[derive(Deserialize, Default)]
struct ToolPage {
    #[serde(default)]
    tools: Lenient<Vec<Lenient<Listed>>>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Lenient<String>,
}

#[derive(Deserialize, Default)]
struct Listed {
    #[serde(default)]
    name: Lenient<String>,
    #[serde(default)]
    description: Lenient<String>,
    /// The schema as the server gives it. It goes to the model as it is.
    #[serde(default, rename = "inputSchema")]
    input_schema: Option<Value>,
}

/// The result of `tools/call`.
#[derive(Deserialize, Default)]
struct Called {
    #[serde(default)]
    content: Lenient<Vec<Lenient<Part>>>,
    #[serde(default, rename = "isError")]
    is_error: Lenient<bool>,
}

#[derive(Deserialize, Default)]
struct Part {
    #[serde(default, rename = "type")]
    kind: Lenient<String>,
    #[serde(default)]
    text: Lenient<String>,
    #[serde(default)]
    resource: Lenient<Embedded>,
}

#[derive(Deserialize, Default)]
struct Embedded {
    #[serde(default)]
    text: Lenient<String>,
}

/// A result in its form, or the default of the form if the server sent something else.
fn read<T: DeserializeOwned + Default>(result: Value) -> T {
    serde_json::from_value(result).unwrap_or_default()
}

fn hello() -> Value {
    json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "crewhand", "version": env!("CARGO_PKG_VERSION")}})
}

/// The answer to request `id` in the body of an HTTP response: the body itself, or the event of a stream that has the id.
fn answer_in(text: &str, id: u64) -> Option<Answer> {
    // A body that is JSON in another form than an answer still counts as the answer, with no result.
    if let Ok(whole) = serde_json::from_str::<Lenient<Answer>>(text) {
        return Some(whole.0.unwrap_or_default());
    }
    text.lines().filter_map(|l| l.strip_prefix("data:")).filter_map(|d| serde_json::from_str::<Lenient<Answer>>(d.trim()).ok()?.0).find(|answer| answer.id.0 == Some(id))
}

impl Client {
    pub async fn connect(server: &McpServer) -> Result<Client> {
        let timeout = Duration::from_millis(server.timeout_ms.max(1000));
        let link = match crate::config::transport(server) {
            Transport::Http { url, headers } => Link::Http {
                client: reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(10)).build()?,
                url: url.clone(),
                headers: headers.clone(),
                session: Mutex::new(None),
            },
            Transport::Stdio { command, args } => {
                let mut child = tokio::process::Command::new(&command)
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .kill_on_drop(true)
                    .spawn()
                    .with_context(|| format!("cannot start {command}"))?;
                let group = crate::process::Group::new(child.id().map_or(0, |id| id as i32));
                let stdin = child.stdin.take().context("no stdin")?;
                let stdout = BufReader::new(child.stdout.take().context("no stdout")?);
                Link::Stdio { io: Mutex::new((stdin, stdout)), _child: Box::new(child), _group: group }
            }
        };
        let mut client =
            Client { name: server.name.clone(), instructions: None, resources: false, tools: Vec::new(), link, timeout, next_id: std::sync::atomic::AtomicU64::new(1) };
        let init = tokio::time::timeout(Duration::from_secs(30), client.request("initialize", hello())).await.map_err(|_elapsed| anyhow!("no answer to initialize in 30 s"))??;
        let start: Start = read(init);
        client.instructions = start.instructions.0;
        client.resources = start.capabilities.0.is_some_and(|offered| offered.resources.0.is_some());
        client.notify("notifications/initialized").await?;
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
            let page: ToolPage = read(client.request("tools/list", params).await?);
            for tool in page.tools.0.unwrap_or_default() {
                let tool = tool.0.unwrap_or_default();
                let name = format!("mcp__{}__{}", server.name, tool.name.0.unwrap_or_default());
                let description = tool.description.0.unwrap_or_default();
                client.tools.push(json!({"name": name, "description": description, "parameters": tool.input_schema.unwrap_or(json!({"type": "object"}))}));
            }
            cursor = page.next_cursor.0;
            if cursor.is_none() {
                break;
            }
        }
        Ok(client)
    }

    async fn notify(&self, method: &str) -> Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        match &self.link {
            Link::Http { .. } => {
                self.post(&message).await?;
            }
            Link::Stdio { io, .. } => {
                let mut io = io.lock().await;
                io.0.write_all(format!("{message}\n").as_bytes()).await?;
            }
        }
        Ok(())
    }

    async fn post(&self, message: &Value) -> Result<(String, Option<String>)> {
        let Link::Http { client, url, headers, session } = &self.link else { bail!("not an HTTP link") };
        let mut request = client.post(url).header("Accept", "application/json, text/event-stream").json(message);
        for (k, v) in headers {
            request = request.header(k.as_str(), v.as_str());
        }
        let sent = session.lock().await.clone();
        if let Some(id) = &sent {
            request = request.header("Mcp-Session-Id", id);
        }
        let response = request.send().await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND && sent.is_some() {
            return Err(SessionGone.into());
        }
        let new_session = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
        let text = response.text().await?;
        if !status.is_success() {
            bail!("the server {} answered {status}: {}", self.name, text.chars().take(300).collect::<String>());
        }
        if let Some(id) = &new_session {
            *session.lock().await = Some(id.clone());
        }
        Ok((text, new_session))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let answer = match &self.link {
            Link::Http { .. } => {
                let text = match self.post(&message).await {
                    Err(e) if e.is::<SessionGone>() => {
                        self.start_session().await?;
                        self.post(&message).await?.0
                    }
                    other => other?.0,
                };
                answer_in(&text, id).ok_or_else(|| anyhow!("no answer of {} to {method}", self.name))?
            }
            Link::Stdio { io, .. } => {
                let mut io = io.lock().await;
                io.0.write_all(format!("{message}\n").as_bytes()).await?;
                loop {
                    let mut line = String::new();
                    if io.1.read_line(&mut line).await? == 0 {
                        bail!("the server {} ended", self.name);
                    }
                    if let Ok(Lenient(Some(answer))) = serde_json::from_str::<Lenient<Answer>>(&line)
                        && answer.id.0 == Some(id)
                    {
                        break answer;
                    }
                }
            }
        };
        if let Some(fault) = answer.error.0 {
            bail!("{}", fault.message.0.as_deref().unwrap_or("error"));
        }
        Ok(answer.result)
    }

    /// A new session over HTTP, in place of one that the server forgot: initialize and initialized,
    /// as at the start. The tools stay those of the first start.
    async fn start_session(&self) -> Result<()> {
        let Link::Http { session, .. } = &self.link else { bail!("not an HTTP link") };
        *session.lock().await = None;
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let init = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": hello()});
        self.post(&init).await.with_context(|| format!("cannot start a new session with {}", self.name))?;
        self.notify("notifications/initialized").await
    }

    pub async fn resource_request(&self, method: &str, params: Value) -> Result<String> {
        let answer = tokio::time::timeout(self.timeout, self.request(method, params)).await.map_err(|_elapsed| anyhow!("no answer in {} s", self.timeout.as_secs()))??;
        Ok(serde_json::to_string_pretty(&answer)?)
    }

    pub async fn call(&self, tool: &str, args: Value) -> (String, bool) {
        let call = self.request("tools/call", json!({"name": tool, "arguments": args}));
        match tokio::time::timeout(self.timeout, call).await {
            Err(_) => (format!("Error: the tool {tool} gave no answer in {} s", self.timeout.as_secs()), true),
            Ok(Err(e)) => (format!("Error: {e}"), true),
            Ok(Ok(result)) => {
                let called: Called = read(result);
                let text = called.content.0.unwrap_or_default().into_iter().map(|part| {
                    let part = part.0.unwrap_or_default();
                    match part.kind.0.as_deref() {
                        Some("text") => part.text.0.unwrap_or_default(),
                        Some("resource") => part.resource.0.and_then(|resource| resource.text.0).unwrap_or_default(),
                        Some(other) => format!("[{other} content]"),
                        None => String::new(),
                    }
                });
                (text.collect::<Vec<String>>().join("\n"), called.is_error.0.unwrap_or(false))
            }
        }
    }
}

/// Connects to all servers. A server that does not answer gives a warning and no tools.
pub async fn connect_all(servers: &[McpServer]) -> Vec<Arc<Client>> {
    // One limit for the whole start of a server: initialize, initialized and every page of tools/list.
    let tries = servers.iter().map(|s| async move {
        let connected = tokio::time::timeout(Duration::from_secs(60), Client::connect(s)).await.unwrap_or_else(|_| Err(anyhow!("no complete start in 60 s")));
        (s.name.clone(), connected)
    });
    let mut out = Vec::new();
    for (name, result) in futures_util::future::join_all(tries).await {
        match result {
            Ok(c) => out.push(Arc::new(c)),
            Err(e) => eprintln!("crewhand: the MCP server {name} is not available, so its tools are missing: {e:#}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An MCP server over stdio: a script that answers by the method of each line. Its tools come
    /// in two pages, `fails` gives an error result, and `slow` never answers.
    const SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case $line in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"tools\":{}},\"instructions\":\"Use lookup first.\"}}" ;;
    *'"method":"notifications/initialized"'*) ;;
    *'"cursor":"p2"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"fails\"},{\"name\":\"slow\"}]}}" ;;
    *'"method":"tools/list"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"lookup\",\"description\":\"Look up.\",\"inputSchema\":{\"type\":\"object\"}}],\"nextCursor\":\"p2\"}}" ;;
    *'"name":"slow"'*) ;;
    *'"name":"fails"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"no such name\"}],\"isError\":true}}" ;;
    *'"method":"tools/call"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"found it\"},{\"type\":\"image\"}]}}" ;;
  esac
done
"#;

    #[test]
    fn an_answer_with_an_odd_field_keeps_its_other_fields() {
        let page: ToolPage =
            read(json!({"tools": [{"name": "a", "description": 7, "inputSchema": {"type": "object", "required": ["x"]}}, "no tool", {"name": ["b"]}], "nextCursor": 3}));
        let listed = page.tools.0.unwrap().into_iter().map(|tool| tool.0.unwrap_or_default());
        let tools: Vec<(Option<String>, Option<String>, Option<Value>)> = listed.map(|t| (t.name.0, t.description.0, t.input_schema)).collect();
        let schema = json!({"type": "object", "required": ["x"]});
        assert_eq!(tools, [(Some("a".to_string()), None, Some(schema)), (None, None, None), (None, None, None)], "a tool in another form is a tool without a name");
        assert_eq!(page.next_cursor.0, None, "a cursor that is no text ends the list");
        assert!(read::<ToolPage>(json!({"tools": "none"})).tools.0.is_none());
        assert!(read::<ToolPage>(Value::Null).tools.0.is_none());

        let start: Start = read(json!({"instructions": ["x"], "capabilities": {"resources": {}}}));
        assert_eq!((start.instructions.0, start.capabilities.0.unwrap().resources.0.is_some()), (None, true));
        assert!(read::<Start>(json!({"capabilities": {"resources": true}})).capabilities.0.unwrap().resources.0.is_none());

        let parts =
            json!([{"type": "text", "text": "one"}, 5, {"type": "resource", "resource": {"text": "two"}}, {"type": "image"}, {"type": "text", "text": 9}, {"text": "no type"}]);
        let called: Called = read(json!({"content": parts, "isError": "yes"}));
        let kinds: Vec<Option<String>> = called.content.0.unwrap().into_iter().map(|part| part.0.unwrap_or_default().kind.0).collect();
        assert_eq!(kinds, [Some("text".into()), None, Some("resource".into()), Some("image".into()), Some("text".into()), None]);
        assert_eq!(called.is_error.0, None, "only true is an error");
        assert_eq!(read::<Called>(json!({"content": {}, "isError": true})).is_error.0, Some(true));
    }

    #[test]
    fn the_answer_to_a_request_is_the_body_or_the_event_with_its_id() {
        let whole = answer_in(r#"{"jsonrpc":"2.0","id":4,"result":{"ok":true}}"#, 4).unwrap();
        assert_eq!(whole.result, json!({"ok": true}));
        let events = "event: message\ndata: {\"id\":\"4\",\"result\":1}\ndata: not json\ndata: {\"id\":3,\"result\":2}\n\ndata: {\"id\":4,\"result\":3}\n";
        assert_eq!(answer_in(events, 4).unwrap().result, json!(3), "an id as text and another id are not the answer");
        assert!(answer_in(events, 9).is_none());
        let fault = answer_in(r#"{"id":4,"error":{"code":-1,"message":7}}"#, 4).unwrap();
        assert!(fault.error.0.is_some_and(|f| f.message.0.is_none()), "an error without a text is still an error");
        assert!(answer_in(r#"{"id":4,"error":"broken","result":5}"#, 4).unwrap().error.0.is_none());
        assert_eq!(answer_in("[1, 2]", 4).unwrap().result, Value::Null, "a body in another form answers with nothing");
    }

    #[tokio::test]
    async fn a_stdio_server_gives_its_tools_page_by_page_and_its_results() {
        let dir = std::env::temp_dir().join(format!("crewhand-mcp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("server");
        crate::testing::script(&script, SERVER);
        let server = McpServer { name: "docs".into(), command: vec![script.display().to_string()], timeout_ms: 1000, ..McpServer::default() };
        let client = Client::connect(&server).await.unwrap();
        assert_eq!(client.instructions.as_deref(), Some("Use lookup first."));
        assert!(!client.resources);
        let names: Vec<&str> = client.tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["mcp__docs__lookup", "mcp__docs__fails", "mcp__docs__slow"], "both pages");
        assert_eq!(client.tools[1]["parameters"], json!({"type": "object"}), "a tool without a schema takes an object");
        assert_eq!(client.call("lookup", json!({"name": "X"})).await, ("found it\n[image content]".to_string(), false));
        assert_eq!(client.call("fails", json!({})).await, ("no such name".to_string(), true));
        let (text, is_error) = client.call("slow", json!({})).await;
        assert!(is_error && text.contains("no answer in 1 s"), "{text}");
        drop(client);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An MCP server over HTTP with sessions, as the spec has them: `initialize` gives a new session
    /// id, and a request with an id that the server does not know gets 404. A restart forgets them.
    struct HttpServer {
        url: String,
        sessions: Arc<std::sync::Mutex<Vec<String>>>,
        starts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl HttpServer {
        async fn start() -> HttpServer {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let (sessions, starts) = (Arc::new(std::sync::Mutex::new(Vec::new())), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
            let (known, count) = (sessions.clone(), starts.clone());
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let (known, count) = (known.clone(), count.clone());
                    tokio::spawn(async move { Self::answer(socket, &known, &count).await });
                }
            });
            HttpServer { url, sessions, starts }
        }

        async fn answer(mut socket: tokio::net::TcpStream, known: &std::sync::Mutex<Vec<String>>, starts: &std::sync::atomic::AtomicUsize) {
            use tokio::io::AsyncReadExt;
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, body) = loop {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    if body.len() >= length || n == 0 {
                        break (head.to_lowercase(), body.to_string());
                    }
                }
                if n == 0 {
                    return;
                }
            };
            let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let sent = head.lines().find_map(|l| l.strip_prefix("mcp-session-id:").map(|v| v.trim().to_string()));
            let (status, extra, result) = match message["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let id = format!("s{}", starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
                    known.lock().unwrap().push(id.clone());
                    ("200 OK", format!("Mcp-Session-Id: {id}\r\n"), json!({"capabilities": {"tools": {}}}))
                }
                _ if !sent.is_some_and(|s| known.lock().unwrap().contains(&s)) => ("404 Not Found", String::new(), Value::Null),
                "tools/list" => ("200 OK", String::new(), json!({"tools": [{"name": "lookup"}]})),
                _ => ("200 OK", String::new(), json!({"content": [{"type": "text", "text": "found it"}]})),
            };
            let text = if message["id"].is_null() || status != "200 OK" { String::new() } else { json!({"jsonrpc": "2.0", "id": message["id"], "result": result}).to_string() };
            let reply = format!("HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
            #[expect(clippy::let_underscore_must_use, reason = "a client that closed the connection first is no error")]
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    }

    #[tokio::test]
    async fn a_client_starts_a_new_session_when_the_server_forgot_its_own() {
        let server = HttpServer::start().await;
        let config = McpServer { name: "web".into(), url: Some(server.url.clone()), timeout_ms: 5000, ..McpServer::default() };
        let client = Client::connect(&config).await.unwrap();
        assert_eq!(client.call("lookup", json!({})).await, ("found it".to_string(), false));
        // The server restarts: it knows no session any more, and answers each old one with 404.
        for round in 1..=2 {
            server.sessions.lock().unwrap().clear();
            assert_eq!(client.call("lookup", json!({})).await, ("found it".to_string(), false), "after restart {round}");
            assert_eq!(server.starts.load(std::sync::atomic::Ordering::SeqCst), round + 1, "one new session for restart {round}");
        }
        assert_eq!(
            client.resource_request("resources/list", json!({})).await.unwrap(),
            "{\n  \"content\": [\n    {\n      \"text\": \"found it\",\n      \"type\": \"text\"\n    }\n  ]\n}"
        );
    }

    #[tokio::test]
    async fn a_server_that_cannot_start_leaves_out_its_tools() {
        let server = McpServer { name: "gone".into(), command: vec!["/no/such/server".into()], ..McpServer::default() };
        assert!(connect_all(&[server]).await.is_empty());
    }
}
