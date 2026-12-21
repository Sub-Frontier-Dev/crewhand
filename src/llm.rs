//! The connection to an OpenAI-compatible model server: one streamed chat completion, with
//! retries for errors that can pass, such as a server that starts again. The body and the chunks
//! of the answer are in the format of the server, which `wire` owns.

use serde::Serialize;

use std::time::Duration;

use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use serde_json::Value;

use crate::config::Endpoint;
use crate::wire::{Chunk, Collector, Lenient, Reply, Usage};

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
        let whole: Lenient<Chunk> = response.json().await.map_err(|e| Failure::Passing(anyhow!("a broken answer of the model server: {e}")))?;
        collector.add(whole.0.unwrap_or_default());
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
            let Ok(Lenient(Some(chunk))) = serde_json::from_str::<Lenient<Chunk>>(data) else { continue };
            if let Some(sent) = chunk.error() {
                let error = anyhow!("the model server sent an error: {sent}");
                // A request that is too long fails the same way again: the caller compacts at once.
                return Err(if crate::compact::is_overflow(&error.to_string()) { Failure::Final(error) } else { Failure::Passing(error) });
            }
            collector.add(chunk);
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
    use serde_json::json;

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
}
