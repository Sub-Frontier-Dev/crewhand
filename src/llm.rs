//! The connection to an OpenAI-compatible model server: one streamed chat completion, with
//! retries for errors that can pass, such as a server that starts again.

use serde::Serialize;

use std::time::Duration;

use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::config::{Choice, Endpoint, Model, ReasoningHistory};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    /// Prompt tokens that were not read from the cache.
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    /// The part of `output` that the server counts as reasoning. None when the server does not say.
    pub reasoning: Option<u64>,
}

impl Usage {
    /// All tokens of the prompt, the part of the context window that the request used.
    pub fn prompt(&self) -> u64 {
        self.input + self.cached
    }
}

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub reasoning: String,
    /// The field that the server used for the reasoning. It goes back in the same field.
    pub reasoning_field: String,
    pub text: String,
    pub calls: Vec<Call>,
    pub finish: String,
    pub usage: Usage,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl Totals {
    pub fn add(&mut self, usage: &Usage) {
        self.requests += 1;
        self.input_tokens += usage.input;
        self.cached_tokens += usage.cached;
        self.output_tokens += usage.output;
    }
}

impl Reply {
    pub fn cut_at_limit(&self) -> bool {
        self.finish == "length"
    }
}

pub fn body(endpoint: &Endpoint, model: &Model, choice: &Choice, messages: &[Value], tools: &[Value], max_tokens: Option<u64>) -> Value {
    let messages: Vec<Value> = match (model.reasoning_history, &model.reasoning_field) {
        (ReasoningHistory::Keep, None) => messages.to_vec(),
        (ReasoningHistory::Keep, Some(field)) => messages.iter().map(|m| reasoning_in(m, field)).collect(),
        (ReasoningHistory::Drop, _) => messages.iter().map(without_reasoning).collect(),
    };
    let mut body = json!({
        "model": choice.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if endpoint.send_store {
        body["store"] = json!(false);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    let most = max_tokens.or(model.max_tokens);
    // The name of the current API. Servers that know only max_tokens read it as that.
    if let Some(most) = most {
        body["max_completion_tokens"] = json!(most);
    }
    if let Some(level) = &choice.effort {
        // The table of the model gives the word that the server knows. null sends none.
        let word = match &model.efforts {
            Some(table) => table.get(level).cloned().flatten(),
            None => Some(level.clone()),
        };
        if let Some(word) = word {
            body["reasoning_effort"] = json!(word);
        }
        if let Some(thinking) = &endpoint.thinking_budget
            && let Some(budget) = thinking.by_effort.get(level).copied()
        {
            let budget = most.map_or(budget, |m| budget.min(m.saturating_sub(1024).max(1)));
            body[thinking.field.as_str()] = json!(budget);
        }
    }
    for (key, value) in &endpoint.extra_body {
        body[key.as_str()] = value.clone();
    }
    body
}

/// The fields of a message of the model API that carry reasoning, in the order that a stream
/// prefers them.
pub const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// The name, in place of a field, for a server that sends the reasoning as parts of type `thinking`
/// in the content of a message, and that wants it back in the same place.
pub const THINKING_PARTS: &str = "thinking";

/// The reasoning of an assistant message, from its field or from the thinking parts of its content.
fn reasoning_of(message: &Value) -> Option<String> {
    if let Some(text) = REASONING_FIELDS.iter().find_map(|f| message[*f].as_str()) {
        return Some(text.to_string());
    }
    let parts = message["content"].as_array()?;
    let thinking: String =
        parts.iter().filter(|p| p["type"] == "thinking").flat_map(|p| p["thinking"].as_array().into_iter().flatten()).filter_map(|t| t["text"].as_str()).collect();
    (!thinking.is_empty()).then_some(thinking)
}

/// An assistant message with `reasoning` in the place that `field` names, and nowhere else.
pub fn with_reasoning(message: &Value, reasoning: Option<&str>, field: &str) -> Value {
    let mut out = message.clone();
    let Some(fields) = out.as_object_mut().filter(|_| message["role"] == "assistant") else { return out };
    for name in REASONING_FIELDS {
        fields.remove(name);
    }
    let text: Option<String> = match &message["content"] {
        Value::Array(parts) => Some(parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect()),
        Value::String(text) => Some(text.clone()),
        _ => None,
    };
    let has_calls = message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty());
    let reasoning = reasoning.filter(|r| !r.is_empty());
    match (reasoning, field == THINKING_PARTS) {
        (Some(reasoning), true) => {
            let mut parts = vec![json!({"type": "thinking", "thinking": [{"type": "text", "text": reasoning}]})];
            if let Some(text) = text.filter(|t| !t.is_empty()) {
                parts.push(json!({"type": "text", "text": text}));
            }
            fields.insert("content".into(), Value::Array(parts));
        }
        (reasoning, _) => {
            // Next to tool calls, an empty text is null, as most chat templates expect it.
            let content = match text {
                Some(text) if !(text.is_empty() && has_calls) => Value::String(text),
                _ if has_calls => Value::Null,
                _ => Value::String(String::new()),
            };
            fields.insert("content".into(), content);
            if let Some(reasoning) = reasoning {
                fields.insert(field.to_string(), Value::String(reasoning.to_string()));
            }
        }
    }
    out
}

fn without_reasoning(message: &Value) -> Value {
    if message["role"] != "assistant" || reasoning_of(message).is_none() {
        return message.clone();
    }
    with_reasoning(message, None, "")
}

fn reasoning_in(message: &Value, field: &str) -> Value {
    match reasoning_of(message).filter(|_| message["role"] == "assistant") {
        Some(reasoning) => with_reasoning(message, Some(&reasoning), field),
        None => message.clone(),
    }
}

fn usage_of(raw: &Value) -> Usage {
    let prompt = raw["prompt_tokens"].as_u64().unwrap_or(0);
    let cached = raw["prompt_tokens_details"]["cached_tokens"].as_u64().or(raw["prompt_cache_hit_tokens"].as_u64()).or(raw["cached_tokens"].as_u64()).unwrap_or(0);
    let output = raw["completion_tokens"].as_u64().unwrap_or(0);
    // Some servers count the reasoning on top of completion_tokens. The part is never more than the whole.
    let reasoning = raw["completion_tokens_details"]["reasoning_tokens"].as_u64().map(|n| n.min(output));
    Usage { input: prompt.saturating_sub(cached), output, cached, reasoning }
}

#[derive(Default)]
pub struct Collector {
    reply: Reply,
}

impl Collector {
    pub fn add(&mut self, chunk: &Value) {
        if chunk["usage"].is_object() {
            self.reply.usage = usage_of(&chunk["usage"]);
        }
        let Some(choice) = chunk["choices"].get(0) else { return };
        let delta = if choice["delta"].is_object() { &choice["delta"] } else { &choice["message"] };
        for field in REASONING_FIELDS {
            if let Some(text) = delta[field].as_str() {
                self.reply.reasoning.push_str(text);
                if self.reply.reasoning_field.is_empty() {
                    self.reply.reasoning_field = field.to_string();
                }
                break;
            }
        }
        if let Some(text) = delta["content"].as_str() {
            self.reply.text.push_str(text);
        }
        // Some servers send the content as a list of parts, and the first words of the answer in one
        // chunk with the last part of the thinking.
        for part in delta["content"].as_array().into_iter().flatten() {
            if part["type"] == "text" {
                self.reply.text.push_str(part["text"].as_str().unwrap_or_default());
            } else if part["type"] == "thinking" {
                for text in part["thinking"].as_array().into_iter().flatten().filter_map(|t| t["text"].as_str()) {
                    self.reply.reasoning.push_str(text);
                }
                if self.reply.reasoning_field.is_empty() {
                    self.reply.reasoning_field = THINKING_PARTS.to_string();
                }
            }
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().map_or(self.reply.calls.len(), |i| i as usize);
            while self.reply.calls.len() <= index {
                self.reply.calls.push(Call::default());
            }
            let slot = &mut self.reply.calls[index];
            if let Some(id) = call["id"].as_str() {
                slot.id = id.to_string();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                slot.name.push_str(name);
            }
            if let Some(args) = call["function"]["arguments"].as_str() {
                slot.arguments.push_str(args);
            }
        }
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.reply.finish = finish.to_string();
        }
    }

    pub fn finish(mut self) -> Reply {
        self.reply.calls.retain(|c| !c.name.is_empty());
        for (n, call) in self.reply.calls.iter_mut().enumerate() {
            if call.id.is_empty() {
                call.id = format!("call_{}_{n}", uuid::Uuid::new_v4().simple());
            }
        }
        self.reply
    }
}

/// The model server gave no answer in all tries: no connection, a stream that broke, 429 or 5xx.
/// The request itself was not refused, so the same turn can work later. `worker` gives this kind
/// its own status.
#[derive(Debug)]
pub struct NoService(String);

impl std::fmt::Display for NoService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoService {}

enum Failure {
    /// Worth another try: no connection, a stopped stream, 429 or 5xx.
    Passing(anyhow::Error),
    Final(anyhow::Error),
}

async fn once(client: &reqwest::Client, endpoint: &Endpoint, body: &Value) -> Result<Reply, Failure> {
    let mut request = client.post(format!("{}/chat/completions", endpoint.base_url.trim_end_matches('/'))).json(body);
    if let Some(key) = endpoint.bearer() {
        request = request.bearer_auth(key);
    }
    for (name, value) in &endpoint.headers {
        request = request.header(name, value);
    }
    let idle = Duration::from_millis(endpoint.idle_timeout_ms.max(1000));
    let response = match tokio::time::timeout(idle, request.send()).await {
        Err(_) => return Err(Failure::Passing(anyhow!("the model server sent no answer for {} s", idle.as_secs()))),
        Ok(Err(e)) => return Err(Failure::Passing(anyhow!("cannot reach the model server: {e}"))),
        Ok(Ok(r)) => r,
    };
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let error = anyhow!("the model server answered {status}: {}", text.chars().take(500).collect::<String>());
        return Err(if status.as_u16() == 429 || status.is_server_error() { Failure::Passing(error) } else { Failure::Final(error) });
    }
    let streamed = response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("event-stream"));
    let mut collector = Collector::default();
    if !streamed {
        let whole: Value = response.json().await.map_err(|e| Failure::Passing(anyhow!("a broken answer of the model server: {e}")))?;
        collector.add(&whole);
        return Ok(collector.finish());
    }
    read_stream(response, collector, idle).await
}

/// Reads the event stream of an answer into one reply. A stream that stays quiet for `idle`,
/// breaks, sends an error or ends without an answer is a failure that can pass.
async fn read_stream(response: reqwest::Response, mut collector: Collector, idle: Duration) -> Result<Reply, Failure> {
    let mut stream = response.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    let mut done = false;
    while !done {
        let chunk = match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => return Err(Failure::Passing(anyhow!("the stream of the model server was quiet for {} s", idle.as_secs()))),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(Failure::Passing(anyhow!("the stream of the model server broke: {e}"))),
            Ok(Some(Ok(bytes))) => bytes,
        };
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                done = true;
                break;
            }
            match serde_json::from_str::<Value>(data) {
                Ok(value) if value["error"].is_object() => {
                    let error = anyhow!("the model server sent an error: {}", value["error"]);
                    // A request that is too long fails the same way again: the caller compacts at once.
                    return Err(if crate::compact::is_overflow(&error.to_string()) { Failure::Final(error) } else { Failure::Passing(error) });
                }
                Ok(value) => collector.add(&value),
                Err(_) => continue,
            }
        }
    }
    let reply = collector.finish();
    if reply.finish.is_empty() && reply.text.is_empty() && reply.calls.is_empty() && reply.reasoning.is_empty() {
        return Err(Failure::Passing(anyhow!("the stream of the model server ended without an answer")));
    }
    Ok(reply)
}

pub async fn complete(client: &reqwest::Client, endpoint: &Endpoint, body: &Value) -> Result<Reply> {
    let retry = &endpoint.retry;
    let mut delay = retry.first_delay_ms.max(100);
    let mut tries = 0;
    loop {
        match once(client, endpoint, body).await {
            Ok(reply) => return Ok(reply),
            Err(Failure::Final(e)) => return Err(e),
            Err(Failure::Passing(e)) => {
                tries += 1;
                if tries > retry.max {
                    return Err(anyhow::Error::new(NoService(format!("{e} (after {tries} tries)"))));
                }
                eprintln!("crewhand: {e}. Try {} of {} in {} s.", tries + 1, retry.max + 1, delay / 1000);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(retry.max_delay_ms.max(delay));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThinkingBudget;

    #[test]
    fn a_stream_of_parts_gives_one_reply() {
        let mut c = Collector::default();
        c.add(&json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "think"}}]}));
        c.add(&json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "bash", "arguments": "{\"comm"}}]}}]}));
        c.add(&json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "and\": \"ls\"}"}}]}}]}));
        c.add(&json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                      "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 40}}}));
        let r = c.finish();
        assert_eq!(r.reasoning, "think");
        assert_eq!(r.reasoning_field, "reasoning_content");
        assert_eq!(r.calls, vec![Call { id: "a".into(), name: "bash".into(), arguments: "{\"command\": \"ls\"}".into() }]);
        assert_eq!((r.usage.input, r.usage.cached, r.usage.output, r.usage.prompt()), (60, 40, 7, 100));
        assert_eq!(r.usage.reasoning, None, "a server that does not report the count leaves it unknown");
    }

    #[test]
    fn the_reasoning_tokens_of_the_usage_are_read_when_the_server_reports_them() {
        let usage = |raw: Value| usage_of(&raw).reasoning;
        assert_eq!(usage(json!({"prompt_tokens": 9, "completion_tokens": 50, "completion_tokens_details": {"reasoning_tokens": 36}})), Some(36));
        assert_eq!(usage(json!({"completion_tokens": 50, "completion_tokens_details": {"reasoning_tokens": 0}})), Some(0), "a reported zero is a count");
        assert_eq!(usage(json!({"completion_tokens": 50, "completion_tokens_details": {"accepted_prediction_tokens": 3}})), None);
        assert_eq!(usage(json!({"completion_tokens": 50})), None);
        assert_eq!(usage(json!({"completion_tokens": 10, "completion_tokens_details": {"reasoning_tokens": 40}})), Some(10), "never more than the output");
    }

    /// A server that answers the requests in turn with the raw HTTP answers of `answers`, and
    /// counts them.
    async fn server(answers: Vec<String>) -> (Endpoint, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            idle_timeout_ms: 5000,
            retry: crate::config::Retry { max: 2, first_delay_ms: 10, max_delay_ms: 20 },
            ..Endpoint::default()
        };
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            for answer in answers {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buffer = [0u8; 65536];
                let _ = socket.read(&mut buffer).await;
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                socket.write_all(answer.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });
        (endpoint, count)
    }

    fn http(status: &str, kind: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn a_server_that_never_serves_in_all_tries_gives_the_kind_no_service() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let busy = || http("503 Busy", "text/plain", "later");
        let (endpoint, count) = server(vec![busy(), busy(), busy()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err();
        assert!(error.downcast_ref::<NoService>().is_some() && error.to_string().ends_with("(after 3 tries)"), "{error}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
        let (endpoint, _) = server(vec![http("429 Slow", "text/plain", "later"), busy(), "".into()]).await;
        assert!(complete(&client, &endpoint, &json!({})).await.unwrap_err().downcast_ref::<NoService>().is_some(), "429, 503 and a closed connection");
        // No server at all: the listener is gone when the request comes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gone = Endpoint {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            retry: crate::config::Retry { max: 1, first_delay_ms: 10, max_delay_ms: 10 },
            ..Endpoint::default()
        };
        drop(listener);
        let error = complete(&client, &gone, &json!({})).await.unwrap_err();
        assert!(error.downcast_ref::<NoService>().is_some() && error.to_string().contains("cannot reach the model server"), "{error}");
    }

    #[tokio::test]
    async fn passing_errors_are_tried_again_and_others_are_not() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ok = http("200 OK", "application/json", r#"{"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]}"#);
        // 503 and 429 pass, an answer without a stream is read whole.
        let (endpoint, count) = server(vec![http("503 Busy", "text/plain", "later"), http("429 Slow", "text/plain", "later"), ok.clone()]).await;
        let reply = complete(&client, &endpoint, &json!({})).await.unwrap();
        assert_eq!((reply.text.as_str(), reply.finish.as_str(), count.load(std::sync::atomic::Ordering::SeqCst)), ("hi", "stop", 3));
        // A 400 is final: no second try.
        let (endpoint, count) = server(vec![http("400 Bad", "text/plain", "bad request"), ok.clone()]).await;
        let error = complete(&client, &endpoint, &json!({})).await.unwrap_err().to_string();
        assert!(error.contains("400") && error.contains("bad request"), "{error}");
        let (endpoint, _) = server(vec![http("400 Bad", "text/plain", "bad request")]).await;
        assert!(complete(&client, &endpoint, &json!({})).await.unwrap_err().downcast_ref::<NoService>().is_none(), "a refused request is no lost service");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        // More passing errors than tries.
        let busy = http("500 Down", "text/plain", "down");
        let (endpoint, _) = server(vec![busy.clone(), busy.clone(), busy]).await;
        assert!(complete(&client, &endpoint, &json!({})).await.unwrap_err().to_string().contains("after 3 tries"));
        // An error inside a stream passes too, and the next try gives the answer.
        let stream_error = http("200 OK", "text/event-stream", "data: {\"error\": {\"message\": \"oops\"}}\n\n");
        let stream_ok = http("200 OK", "text/event-stream", "data: {\"choices\": [{\"delta\": {\"content\": \"yes\"}, \"finish_reason\": \"stop\"}]}\n\ndata: [DONE]\n\n");
        let (endpoint, _) = server(vec![stream_error, stream_ok.clone()]).await;
        assert_eq!(complete(&client, &endpoint, &json!({})).await.unwrap().text, "yes");
        // An error in a stream that says the request is too long is final, so the agent compacts.
        let too_long = http("200 OK", "text/event-stream", "data: {\"error\": {\"message\": \"maximum context length exceeded\"}}\n\n");
        let (endpoint, count) = server(vec![too_long, stream_ok]).await;
        assert!(crate::compact::is_overflow(&complete(&client, &endpoint, &json!({})).await.unwrap_err().to_string()));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1, "no second try of a request that is too long");
    }

    #[test]
    fn a_model_that_drops_its_reasoning_gets_a_history_without_it() {
        let history = [
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "reasoning_content": "think a", "tool_calls": [{"id": "c1"}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            json!({"role": "assistant", "content": "done", "reasoning": "think b"}),
            json!({"role": "assistant", "content": "x", "reasoning_text": "think c"}),
        ];
        let keep = body(&Endpoint::default(), &Model::default(), &Choice::default(), &history, &[], None);
        assert_eq!(keep["messages"].as_array().unwrap(), &history.to_vec(), "the default keeps each reasoning field");
        let drop = Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() };
        let b = body(&Endpoint::default(), &drop, &Choice::default(), &history, &[], None);
        let sent = b["messages"].as_array().unwrap();
        assert_eq!(sent[1], json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1"}]}));
        assert_eq!(sent[3], json!({"role": "assistant", "content": "done"}));
        assert_eq!(sent[4], json!({"role": "assistant", "content": "x"}));
        assert_eq!((&sent[0], &sent[2]), (&history[0], &history[2]), "other messages stay as they are");
    }

    #[test]
    fn a_model_can_name_the_field_that_its_reasoning_goes_back_in() {
        let history = [
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "reasoning": "think a", "tool_calls": [{"id": "c1"}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
            json!({"role": "assistant", "content": "done", "reasoning_content": "think b"}),
            json!({"role": "assistant", "content": "plain"}),
        ];
        let model = Model { reasoning_field: Some("reasoning_content".into()), ..Model::default() };
        let b = body(&Endpoint::default(), &model, &Choice::default(), &history, &[], None);
        let sent = b["messages"].as_array().unwrap();
        assert_eq!(sent[1], json!({"role": "assistant", "content": null, "reasoning_content": "think a", "tool_calls": [{"id": "c1"}]}));
        assert_eq!(sent[3], history[3], "a reasoning in the named field stays");
        assert_eq!(sent[4], history[4], "an answer without reasoning gets no field");
        let dropped = Model { reasoning_history: ReasoningHistory::Drop, ..model };
        let b = body(&Endpoint::default(), &dropped, &Choice::default(), &history, &[], None);
        assert!(b["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none() && m.get("reasoning").is_none()), "drop wins");
    }

    #[test]
    fn the_effort_word_comes_from_the_table_of_the_model() {
        let table = [("high".to_string(), Some("high".to_string())), ("off".to_string(), None)].into_iter().collect();
        let model = Model { id: "m".into(), context_window: 1000, max_tokens: Some(8000), efforts: Some(table), ..Model::default() };
        let endpoint = Endpoint {
            thinking_budget: Some(ThinkingBudget { field: "thinking_token_budget".into(), by_effort: [("high".to_string(), 20000)].into_iter().collect() }),
            ..Endpoint::default()
        };
        let b = body(&endpoint, &model, &Choice { model: "m".into(), effort: Some("high".into()) }, &[], &[], None);
        assert_eq!(b["reasoning_effort"], "high");
        assert_eq!(b["max_completion_tokens"], 8000);
        assert_eq!(b["store"], false);
        assert_eq!(b["thinking_token_budget"], 8000 - 1024, "a budget stays below max_tokens");
        let off = body(&endpoint, &model, &Choice { model: "m".into(), effort: Some("off".into()) }, &[], &[], None);
        assert!(off.get("reasoning_effort").is_none());
        let free = body(&Endpoint::default(), &Model::default(), &Choice { model: "x".into(), effort: Some("max".into()) }, &[], &[], None);
        assert_eq!(free["reasoning_effort"], "max", "a model without a table gets the level as it is");
        let extra = Endpoint { extra_body: json!({"top_k": 20, "store": true}).as_object().unwrap().clone(), ..Endpoint::default() };
        let b = body(&extra, &Model::default(), &Choice::default(), &[], &[], None);
        assert_eq!((b["top_k"].clone(), b["store"].clone()), (json!(20), json!(true)), "the extra fields go last and win");
    }

    #[test]
    fn the_text_parts_of_a_content_list_belong_to_the_answer() {
        let thinking = |text: &str| json!({"type": "thinking", "thinking": [{"type": "text", "text": text}]});
        let chunk = |content: Value| json!({"choices": [{"index": 0, "delta": {"content": content}}]});
        let mut c = Collector::default();
        c.add(&chunk(json!("")));
        c.add(&chunk(json!([thinking("I check the product.")])));
        c.add(&chunk(json!([thinking(" Done."), {"type": "text", "text": "Status:"}])));
        c.add(&chunk(json!(" done\n")));
        c.add(&chunk(json!([{"type": "text", "text": "Not done: "}, {"type": "text", "text": "none"}])));
        assert_eq!(c.finish().text, "Status: done\nNot done: none", "no thinking in the answer, and no word of the answer lost");
        let mut whole = Collector::default();
        whole.add(&json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": [thinking("x"), {"type": "text", "text": "answer"}]}}]}));
        assert_eq!(whole.finish().text, "answer", "an answer that is not streamed has the same parts");
        let mut odd = Collector::default();
        odd.add(&chunk(json!([{"type": "text"}, {"type": "image_url", "image_url": {"url": "u"}}, "bare"])));
        assert_eq!(odd.finish().text, "", "a part without text or of another type adds nothing");
    }

    #[test]
    fn thinking_parts_are_the_reasoning_and_go_back_as_parts() {
        let thinking = |text: &str| json!({"type": "thinking", "thinking": [{"type": "text", "text": text}]});
        let chunk = |content: Value| json!({"choices": [{"index": 0, "delta": {"content": content}}]});
        let mut c = Collector::default();
        c.add(&chunk(json!([thinking("I check")])));
        c.add(&chunk(json!([thinking(" the product."), {"type": "text", "text": "It is"}])));
        c.add(&chunk(json!(" 391.")));
        let reply = c.finish();
        assert_eq!((reply.reasoning.as_str(), reply.text.as_str(), reply.reasoning_field.as_str()), ("I check the product.", "It is 391.", THINKING_PARTS));

        let parts = json!({"role": "assistant", "content": [thinking("why"), {"type": "text", "text": "answer"}]});
        let field = json!({"role": "assistant", "content": "answer", "reasoning_content": "why"});
        let calls = json!({"role": "assistant", "content": null, "reasoning": "why", "tool_calls": [{"id": "c1"}]});
        let user = json!({"role": "user", "content": [{"type": "text", "text": "hi"}]});
        assert_eq!(with_reasoning(&field, Some("why"), THINKING_PARTS), parts, "a field moves into the content");
        assert_eq!(with_reasoning(&parts, Some("why"), "reasoning_content"), field, "and parts move into a field");
        assert_eq!(
            with_reasoning(&calls, Some("why"), THINKING_PARTS),
            json!({"role": "assistant", "content": [thinking("why")], "tool_calls": [{"id": "c1"}]}),
            "thoughts beside a call have no text part"
        );
        assert_eq!(with_reasoning(&user, Some("why"), THINKING_PARTS), user, "only an assistant message has reasoning");

        let history = [user.clone(), parts.clone(), calls.clone()];
        let sent = |model: &Model| body(&Endpoint::default(), model, &Choice::default(), &history, &[], None)["messages"].as_array().unwrap().clone();
        assert_eq!(sent(&Model::default()), history.to_vec(), "the default sends each message as the server gave it");
        let dropped = sent(&Model { reasoning_history: ReasoningHistory::Drop, ..Model::default() });
        assert_eq!(dropped[1], json!({"role": "assistant", "content": "answer"}));
        assert_eq!(dropped[2], json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c1"}]}));
        let as_parts = sent(&Model { reasoning_field: Some(THINKING_PARTS.into()), ..Model::default() });
        assert_eq!((&as_parts[1], &as_parts[2]["content"]), (&parts, &json!([thinking("why")])), "a set field puts all reasoning into one form");
    }

    #[test]
    fn a_server_that_refuses_the_store_field_gets_none() {
        let strict = Endpoint { send_store: false, ..Endpoint::default() };
        let b = body(
            &strict,
            &Model::default(),
            &Choice { model: "m".into(), effort: Some("high".into()) },
            &[json!({"role": "user", "content": "hi"})],
            &[json!({"type": "function"})],
            Some(100),
        );
        assert!(b.get("store").is_none());
        assert_eq!(
            (b["model"].clone(), b["stream"].clone(), b["max_completion_tokens"].clone(), b["reasoning_effort"].clone()),
            (json!("m"), json!(true), json!(100), json!("high")),
            "the other fields stay"
        );
        let named = Endpoint { send_store: false, extra_body: json!({"store": true}).as_object().unwrap().clone(), ..Endpoint::default() };
        assert_eq!(body(&named, &Model::default(), &Choice::default(), &[], &[], None)["store"], true, "a field of extra_body goes as it is");
        let from_yaml: Endpoint = serde_norway::from_str("base_url: http://x/v1\nsend_store: false\n").unwrap();
        assert!(!from_yaml.send_store && Endpoint::default().send_store);
    }
}
